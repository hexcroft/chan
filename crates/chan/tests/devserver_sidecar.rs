//! Cross-platform end-to-end proofs for per-PTY detached sidecars
//! (`chan __pty-shim`) across Windows 11 (ConPTY + `chan-winpipe`) and Unix
//! (PTY + Unix domain sockets):
//!
//! 1. Warm `--service=chan` restart preserves shell PID, downtime output, and
//!    OSC title continuity (`TitleOnly` on Windows), and `stop` reaps both shim
//!    and shell cleanly.
//! 2. Running `chan devserver restart --service=chan` from inside a windowed
//!    sidecar terminal keeps the caller's own shell alive with exit code 0.
//! 3. Abrupt devserver kill (`SIGKILL` / `TerminateProcess`) recovers the live
//!    shell + downtime output on restart, supports warm restart-after-crash,
//!    and `stop` with the server absent sweeps orphaned shims cleanly.
//! 4. `--kill-sessions` restart and explicit `drain` reap a flooding PTY
//!    (exercising off-thread `MasterPty` / `ClosePseudoConsole` drain) with
//!    zero lingering processes.

use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use chan_workspace::daemon_lock::{process_creation_time, process_exit_confirmed};
use futures::{SinkExt, StreamExt};
use tempfile::TempDir;
use tokio_tungstenite::tungstenite::Message;

const CHAN: &str = env!("CARGO_BIN_EXE_chan");
const PORT_IN_USE: &str = "the port is already in use";
const PORT_ATTEMPTS: usize = 5;

fn is_chan_var_case_insensitive(key: &std::ffi::OsStr) -> bool {
    let upper = key.to_string_lossy().to_ascii_uppercase();
    upper == "CHAN" || upper.starts_with("CHAN_")
}

#[cfg(unix)]
fn hard_kill_pid(pid: u32) {
    use rustix::process::{kill_process, Pid, Signal};
    if let Some(p) = i32::try_from(pid).ok().and_then(Pid::from_raw) {
        let _ = kill_process(p, Signal::KILL);
    }
}

#[cfg(windows)]
fn hard_kill_pid(pid: u32) {
    let _ = chan_workspace::daemon_lock::signal_terminate(pid);
}

#[cfg(windows)]
fn ps_single_quote(s: &str) -> String {
    s.replace('\'', "''")
}

#[cfg(not(windows))]
fn sh_single_quote(s: &str) -> String {
    s.replace('\'', "'\\''")
}

struct SidecarSandbox {
    chan_home: TempDir,
    home: TempDir,
    runtime: TempDir,
    scratch: TempDir,
}

impl SidecarSandbox {
    fn new() -> Self {
        let runtime = tempfile::tempdir().expect("runtime tempdir");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(runtime.path(), std::fs::Permissions::from_mode(0o700))
                .expect("private runtime dir");
        }
        Self {
            chan_home: tempfile::tempdir().expect("chan home tempdir"),
            home: tempfile::tempdir().expect("home tempdir"),
            runtime,
            scratch: tempfile::tempdir().expect("scratch tempdir"),
        }
    }

    fn scratch_file(&self, name: &str) -> PathBuf {
        self.scratch.path().join(name)
    }

    fn command(&self) -> Command {
        let mut cmd = Command::new(CHAN);
        cmd.env_clear();
        for (key, value) in std::env::vars_os() {
            if !is_chan_var_case_insensitive(&key) {
                cmd.env(key, value);
            }
        }
        cmd.env("CHAN_HOME", self.chan_home.path())
            .env("CHAN_NO_DESKTOP_HANDOFF", "1")
            .env("CHAN_NO_DEVSERVER_HANDOFF", "1")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(unix)]
        {
            cmd.env("HOME", self.home.path())
                .env("SHELL", "/bin/sh")
                .env("XDG_RUNTIME_DIR", self.runtime.path())
                .env("TMPDIR", self.runtime.path());
        }
        #[cfg(windows)]
        {
            let _ = &self.home;
            let _ = &self.runtime;
        }
        cmd
    }

    fn daemon_record_path(&self) -> PathBuf {
        self.chan_home.path().join("devserver").join("daemon.json")
    }

    fn daemon_lock_path(&self) -> PathBuf {
        self.chan_home.path().join("devserver").join("daemon.lock")
    }

    fn devserver_config_path(&self) -> PathBuf {
        self.chan_home.path().join("devserver").join("config.json")
    }

    fn devserver_log_path(&self) -> PathBuf {
        self.chan_home
            .path()
            .join("devserver")
            .join("devserver.log")
    }

    fn sidecar_manifest_path(&self) -> PathBuf {
        self.chan_home
            .path()
            .join("devserver")
            .join("sidecar-restart.json")
    }

    fn read_daemon_pid(&self) -> Option<u32> {
        let raw = std::fs::read_to_string(self.daemon_record_path()).ok()?;
        let value: serde_json::Value = serde_json::from_str(&raw).ok()?;
        value
            .get("pid")?
            .as_u64()
            .and_then(|p| u32::try_from(p).ok())
    }

    fn read_devserver_token(&self) -> String {
        let raw = std::fs::read_to_string(self.devserver_config_path())
            .expect("read devserver config.json");
        let value: serde_json::Value =
            serde_json::from_str(&raw).expect("parse devserver config.json");
        value["devserver_token"]
            .as_str()
            .expect("devserver_token field")
            .to_string()
    }

    fn read_manifest(&self) -> Option<serde_json::Value> {
        let raw = std::fs::read_to_string(self.sidecar_manifest_path()).ok()?;
        serde_json::from_str(&raw).ok()
    }

    fn read_log(&self) -> String {
        std::fs::read_to_string(self.devserver_log_path()).unwrap_or_default()
    }
}

impl Drop for SidecarSandbox {
    fn drop(&mut self) {
        let _ = self
            .command()
            .args(["devserver", "stop", "--service=chan"])
            .output();
        if std::thread::panicking()
            || self.daemon_record_path().exists()
            || self.sidecar_manifest_path().exists()
        {
            std::thread::sleep(Duration::from_millis(500));
            let _ = self
                .command()
                .args(["devserver", "stop", "--service=chan"])
                .output();
        }
        // Final hard-kill safety net if a panicking test left a wedged daemon
        // or sidecar shim behind under this temporary CHAN_HOME. Verify
        // `daemon_lock_held` before signalling the daemon PID so a recycled
        // Unix PID is never signalled after the daemon exited.
        if chan_workspace::daemon_lock::daemon_lock_held(&self.daemon_lock_path()) {
            if let Ok(raw) = std::fs::read_to_string(self.daemon_record_path()) {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) {
                    if let Some(pid) = val
                        .get("pid")
                        .and_then(|v| v.as_u64())
                        .and_then(|p| u32::try_from(p).ok())
                    {
                        let ct = val
                            .get("creation_time")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        if !process_exit_confirmed(pid, ct) {
                            hard_kill_pid(pid);
                        }
                    }
                }
            }
        }
        if let Some(manifest) = self.read_manifest() {
            if let Some(sessions) = manifest.get("sessions").and_then(|v| v.as_array()) {
                for row in sessions {
                    if let Some(pid) = row
                        .get("shim_pid")
                        .and_then(|v| v.as_u64())
                        .and_then(|p| u32::try_from(p).ok())
                    {
                        let ct = row
                            .get("shim_creation_time")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        if pid != 0 && !process_exit_confirmed(pid, ct) {
                            hard_kill_pid(pid);
                        }
                    }
                    if let Some(pid) = row
                        .get("meta")
                        .and_then(|m| m.get("child_pid"))
                        .and_then(|v| v.as_u64())
                        .and_then(|p| u32::try_from(p).ok())
                    {
                        let ct = row
                            .get("child_creation_time")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        if pid != 0 && !process_exit_confirmed(pid, ct) {
                            hard_kill_pid(pid);
                        }
                    }
                }
            }
        }
    }
}

fn free_loopback_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().expect("ephemeral local_addr").port()
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(15))
        .build()
        .expect("build loopback reqwest client")
}

async fn health_ok(client: &reqwest::Client, addr: SocketAddr) -> bool {
    client
        .get(format!("http://{addr}/api/health"))
        .send()
        .await
        .is_ok_and(|resp| resp.status().is_success())
}

async fn run_chan(cmd: Command) -> std::process::Output {
    tokio::time::timeout(
        Duration::from_secs(60),
        tokio::process::Command::from(cmd)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .expect("chan subprocess timed out")
    .expect("run chan subprocess")
}

async fn start_daemon_on_free_port(sandbox: &SidecarSandbox) -> (u16, SocketAddr) {
    let mut lost = Vec::new();
    for _ in 0..PORT_ATTEMPTS {
        let port = free_loopback_port();
        let mut start_cmd = sandbox.command();
        start_cmd.args([
            "devserver",
            "start",
            "--service=chan",
            "--no-tunnel",
            "--bind=127.0.0.1",
            &format!("--port={port}"),
        ]);
        let start_out = run_chan(start_cmd).await;
        if start_out.status.success() {
            let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
            return (port, addr);
        }
        let stderr = String::from_utf8_lossy(&start_out.stderr);
        if stderr.contains(PORT_IN_USE) {
            lost.push(port);
            continue;
        }
        panic!(
            "start failed ({}):\nstdout: {}\nstderr: {}\nlog:\n{}",
            start_out.status,
            String::from_utf8_lossy(&start_out.stdout),
            stderr,
            sandbox.read_log()
        );
    }
    panic!("lost the bind race on {PORT_ATTEMPTS} ports ({lost:?})");
}

struct WindowedTerminal {
    window_id: String,
    prefix: String,
    token: String,
    session_id: String,
}

async fn open_windowed_terminal(
    client: &reqwest::Client,
    addr: SocketAddr,
    devserver_token: &str,
    name: &str,
    command: Option<&str>,
) -> WindowedTerminal {
    let win_resp = client
        .post(format!("http://{addr}/api/library/windows"))
        .bearer_auth(devserver_token)
        .json(&serde_json::json!({ "kind": "terminal" }))
        .send()
        .await
        .expect("POST /api/library/windows");
    let win_status = win_resp.status();
    let win_body = win_resp.text().await.unwrap_or_default();
    assert!(
        win_status.is_success(),
        "POST /api/library/windows -> {win_status}: {win_body}"
    );
    let win_json: serde_json::Value = serde_json::from_str(&win_body).expect("window json");
    let window_id = win_json["window_id"]
        .as_str()
        .expect("window_id")
        .to_string();
    let prefix = win_json["prefix"].as_str().expect("prefix").to_string();
    let token = win_json["token"].as_str().expect("token").to_string();

    let session_id = if let Some(cmd) = command {
        let payload = serde_json::json!({
            "name": name,
            "window_id": window_id,
            "command": cmd,
        });
        let term_resp = client
            .post(format!("http://{addr}{prefix}/api/terminals"))
            .bearer_auth(&token)
            .json(&payload)
            .send()
            .await
            .expect("POST /api/terminals");
        let term_status = term_resp.status();
        let term_body = term_resp.text().await.unwrap_or_default();
        assert!(
            term_status.is_success(),
            "POST {prefix}/api/terminals -> {term_status}: {term_body}"
        );
        let term_json: serde_json::Value = serde_json::from_str(&term_body).expect("term json");
        term_json["session"]
            .as_str()
            .expect("session id")
            .to_string()
    } else {
        // Default interactive shell tabs spawn through the browser WS route
        // with no explicit `command` or `session`, exercising empty-argv
        // `CommandBuilder::new_default_prog()` inside `__pty-shim`.
        let ws_url = format!(
            "ws://{addr}{prefix}/api/terminal/ws?window_id={window_id}&tab_name={name}&cols=80&rows=24&t={token}"
        );
        let (mut ws, _) = tokio::time::timeout(
            Duration::from_secs(10),
            tokio_tungstenite::connect_async(&ws_url),
        )
        .await
        .expect("ws spawn connect timeout")
        .expect("ws spawn connect");
        let deadline = Instant::now() + Duration::from_secs(15);
        let mut discovered = None;
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match tokio::time::timeout(remaining, ws.next()).await {
                Ok(Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text)))) => {
                    if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) {
                        if val.get("type").and_then(|v| v.as_str()) == Some("session") {
                            if let Some(id) = val.get("id").and_then(|v| v.as_str()) {
                                discovered = Some(id.to_string());
                                break;
                            }
                        }
                    }
                }
                Ok(Some(Ok(_))) => {}
                Ok(Some(Err(err))) => panic!("ws error spawning default shell: {err}"),
                Ok(None) => panic!("ws closed before session frame"),
                Err(_) => break,
            }
        }
        let _ = ws.close(None).await;
        discovered.expect("session frame with id from default-shell ws spawn")
    };

    WindowedTerminal {
        window_id,
        prefix,
        token,
        session_id,
    }
}

async fn wait_for_file_text(path: &Path, timeout: Duration, label: &str) -> String {
    let deadline = Instant::now() + timeout;
    loop {
        if let Ok(bytes) = std::fs::read(path) {
            let text = if bytes.starts_with(&[0xFF, 0xFE]) && bytes.len() >= 2 {
                let units: Vec<u16> = bytes[2..]
                    .chunks_exact(2)
                    .map(|c| u16::from_le_bytes([c[0], c[1]]))
                    .collect();
                String::from_utf16_lossy(&units)
            } else {
                String::from_utf8_lossy(&bytes).into_owned()
            };
            let trimmed = text.trim().to_string();
            if !trimmed.is_empty() {
                return trimmed;
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {label} at {}",
            path.display()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_for_manifest_session(
    sandbox: &SidecarSandbox,
    session_id: &str,
    timeout: Duration,
) -> (u32, u64) {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(manifest) = sandbox.read_manifest() {
            if let Some(sessions) = manifest["sessions"].as_array() {
                if let Some(entry) = sessions
                    .iter()
                    .find(|s| s["meta"]["session_id"].as_str() == Some(session_id))
                {
                    let shim_pid = entry["shim_pid"]
                        .as_u64()
                        .and_then(|p| u32::try_from(p).ok())
                        .unwrap_or(0);
                    let shim_ct = entry["shim_creation_time"].as_u64().unwrap_or(0);
                    if shim_pid != 0 {
                        return (shim_pid, shim_ct);
                    }
                }
            }
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for session {session_id} in sidecar-restart.json; log:\n{}",
            sandbox.read_log()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn wait_process_exited(pid: u32, creation_time: u64, timeout: Duration, label: &str) {
    let deadline = Instant::now() + timeout;
    loop {
        if process_exit_confirmed(pid, creation_time) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{label} (pid {pid}) did not exit within {timeout:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

struct WsCapture {
    binary_output: String,
    program_title: Option<String>,
}

/// Connect to `/api/terminal/ws` from `since=0` and collect binary PTY bytes
/// (plus parsed `session` / `program` title metadata) until `needle` appears
/// in binary PTY output or `timeout` expires, optionally sending an input
/// frame right after attach.
async fn collect_ws_capture_until(
    addr: SocketAddr,
    term: &WindowedTerminal,
    send_input: Option<&str>,
    needle: &str,
    timeout: Duration,
) -> WsCapture {
    let ws_url = format!(
        "ws://{addr}{}/api/terminal/ws?cols=80&rows=24&window_id={}&session={}&since=0&t={}",
        term.prefix, term.window_id, term.session_id, term.token
    );
    let (mut ws, _) = tokio::time::timeout(
        Duration::from_secs(10),
        tokio_tungstenite::connect_async(&ws_url),
    )
    .await
    .expect("WS connect timed out")
    .expect("WS connect failed");

    if let Some(input) = send_input {
        let payload = serde_json::json!({ "type": "input", "data": input }).to_string();
        ws.send(Message::Text(payload.into()))
            .await
            .expect("send WS input");
    }

    let deadline = Instant::now() + timeout;
    let mut binary_output = String::new();
    let mut program_title: Option<String> = None;
    while Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match tokio::time::timeout(remaining.min(Duration::from_millis(500)), ws.next()).await {
            Ok(Some(Ok(Message::Binary(bytes)))) => {
                binary_output.push_str(&String::from_utf8_lossy(&bytes));
                if binary_output.contains(needle) {
                    let _ = ws.close(None).await;
                    return WsCapture {
                        binary_output,
                        program_title,
                    };
                }
            }
            Ok(Some(Ok(Message::Text(text)))) => {
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(&text) {
                    let kind = val.get("type").and_then(|v| v.as_str());
                    if matches!(kind, Some("session" | "program")) {
                        if let Some(title) = val
                            .get("program")
                            .and_then(|p| p.get("title"))
                            .and_then(|t| t.as_str())
                        {
                            program_title = Some(title.to_string());
                        }
                    }
                }
            }
            Ok(Some(Ok(_))) => {}
            Ok(Some(Err(_))) | Ok(None) => break,
            Err(_) => {}
        }
    }
    let _ = ws.close(None).await;
    panic!(
        "WS binary output never contained {needle:?} (program_title={program_title:?}); collected:\n{binary_output}"
    );
}

async fn collect_ws_output_until(
    addr: SocketAddr,
    term: &WindowedTerminal,
    send_input: Option<&str>,
    needle: &str,
    timeout: Duration,
) -> String {
    collect_ws_capture_until(addr, term, send_input, needle, timeout)
        .await
        .binary_output
}

#[tokio::test]
async fn warm_restart_preserves_windowed_shell_downtime_output_and_title() {
    let sandbox = SidecarSandbox::new();
    let (port, addr) = start_daemon_on_free_port(&sandbox).await;
    let client = http_client();
    let pid1 = sandbox.read_daemon_pid().expect("pid1");
    let devserver_token = sandbox.read_devserver_token();

    let pid_file = sandbox.scratch_file("warm-shell.pid");
    let done_file = sandbox.scratch_file("warm-shell.done");
    let tick_file = sandbox.scratch_file("warm-shell.ticks");
    let between_trigger = sandbox.scratch_file("warm-shell.between-go");
    let between_ack = sandbox.scratch_file("warm-shell.between-ack");

    // Build title and output markers dynamically in the shell so none of the
    // expected strings appear literally in the command text or command echo.
    // Pre-restart emits an initial OSC 2 title + PRE_MARKER_OK; after pid1
    // shuts down and before WS reattaches to pid2, `between_trigger` emits a
    // second OSC 2 title + BETWEEN_SHUTDOWN_AND_ATTACH so reconnect proves
    // both replay continuity and parsed TitleOnly/foreground title publication.
    #[cfg(windows)]
    let cmd = format!(
        "[System.IO.File]::WriteAllText('{}', \"$PID\"); \
         $t_pre = 'Sidecar' + 'Title' + 'Before'; \
         $t_post = 'Sidecar' + 'Title' + 'Alive'; \
         $pre = 'PRE_' + 'MARKER_OK'; \
         $mid = 'BETWEEN_' + 'SHUTDOWN_AND_ATTACH'; \
         [Console]::Write(\"$([char]27)]2;$t_pre$([char]7)$pre`r`n\"); \
         $i = 0; $emitted_mid = $false; \
         while (-not (Test-Path '{}') -and $i -lt 500) {{ \
           $i++; \
           [Console]::Write(\"TICK_${{i}}_OK`r`n\"); \
           [System.IO.File]::WriteAllText('{}', \"$i\"); \
           if (-not $emitted_mid -and (Test-Path '{}')) {{ \
             [Console]::Write(\"$([char]27)]2;$t_post$([char]7)$mid`r`n\"); \
             [System.IO.File]::WriteAllText('{}', 'done'); \
             $emitted_mid = $true \
           }}; \
           Start-Sleep -Milliseconds 120 \
         }}",
        ps_single_quote(&pid_file.to_string_lossy()),
        ps_single_quote(&done_file.to_string_lossy()),
        ps_single_quote(&tick_file.to_string_lossy()),
        ps_single_quote(&between_trigger.to_string_lossy()),
        ps_single_quote(&between_ack.to_string_lossy()),
    );
    #[cfg(not(windows))]
    let cmd = format!(
        "printf '%s' \"$$\" > '{}'; \
         t_pre='Sidecar''Title''Before'; \
         t_post='Sidecar''Title''Alive'; \
         pre='PRE_''MARKER_OK'; \
         mid='BETWEEN_''SHUTDOWN_AND_ATTACH'; \
         printf '\\033]2;%s\\007%s\\n' \"$t_pre\" \"$pre\"; \
         i=0; emitted_mid=0; \
         while [ ! -e '{}' ] && [ \"$i\" -lt 500 ]; do \
           i=$((i + 1)); \
           printf 'TICK_%s_OK\\n' \"$i\"; \
           printf '%s' \"$i\" > '{}'; \
           if [ \"$emitted_mid\" -eq 0 ] && [ -e '{}' ]; then \
             printf '\\033]2;%s\\007%s\\n' \"$t_post\" \"$mid\"; \
             printf 'done' > '{}'; \
             emitted_mid=1; \
           fi; \
           sleep 0.12; \
         done",
        sh_single_quote(&pid_file.to_string_lossy()),
        sh_single_quote(&done_file.to_string_lossy()),
        sh_single_quote(&tick_file.to_string_lossy()),
        sh_single_quote(&between_trigger.to_string_lossy()),
        sh_single_quote(&between_ack.to_string_lossy()),
    );
    assert!(!cmd.contains("SidecarTitleBefore"));
    assert!(!cmd.contains("SidecarTitleAlive"));
    assert!(!cmd.contains("PRE_MARKER_OK"));
    assert!(!cmd.contains("BETWEEN_SHUTDOWN_AND_ATTACH"));

    let term =
        open_windowed_terminal(&client, addr, &devserver_token, "warm-sidecar", Some(&cmd)).await;
    let shell_pid: u32 = wait_for_file_text(&pid_file, Duration::from_secs(15), "shell pid")
        .await
        .parse()
        .expect("parse shell pid");
    let shell_ct = process_creation_time(shell_pid).unwrap_or(0);
    let (shim_pid, shim_ct) =
        wait_for_manifest_session(&sandbox, &term.session_id, Duration::from_secs(15)).await;
    let ticks_before: u64 =
        wait_for_file_text(&tick_file, Duration::from_secs(10), "initial ticks")
            .await
            .parse()
            .expect("parse tick count");

    // Warm restart while the windowed shell is actively producing output.
    let mut restart_cmd = sandbox.command();
    restart_cmd.args([
        "devserver",
        "restart",
        "--service=chan",
        "--no-tunnel",
        "--bind=127.0.0.1",
        &format!("--port={port}"),
    ]);
    let restart_out = run_chan(restart_cmd).await;
    assert!(
        restart_out.status.success(),
        "warm restart failed ({}):\nstderr: {}\nlog:\n{}",
        restart_out.status,
        String::from_utf8_lossy(&restart_out.stderr),
        sandbox.read_log()
    );

    let pid2 = sandbox.read_daemon_pid().expect("pid2");
    assert_ne!(pid1, pid2, "warm restart must replace devserver PID");
    assert!(health_ok(&client, addr).await, "pid2 should be healthy");

    // Both the shim and shell must still be the exact same live processes.
    assert!(
        !process_exit_confirmed(shim_pid, shim_ct),
        "shim pid {shim_pid} should survive warm restart"
    );
    assert!(
        !process_exit_confirmed(shell_pid, shell_ct),
        "shell pid {shell_pid} should survive warm restart"
    );

    // Wait for ticks to advance past the pre-restart watermark, then trigger a
    // dedicated marker strictly after pid1 shut down and strictly before any
    // WebSocket reattaches to pid2, so `BETWEEN_SHUTDOWN_AND_ATTACH` is
    // strictly ordered after `TICK_{target_tick}_OK` regardless of restart speed.
    let advance_deadline = Instant::now() + Duration::from_secs(10);
    let target_tick = ticks_before + 3;
    loop {
        let cur: u64 = std::fs::read_to_string(&tick_file)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0);
        if cur >= target_tick {
            break;
        }
        assert!(
            Instant::now() < advance_deadline,
            "shell ticks did not advance past {ticks_before} (cur={cur})"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    std::fs::write(&between_trigger, "go").expect("write between trigger");
    let _ = wait_for_file_text(&between_ack, Duration::from_secs(10), "between ack").await;

    // Reattach over WS on the replacement daemon and verify pre-restart output,
    // parsed OSC title metadata (TitleOnly / foreground title), and output
    // emitted strictly between shutdown and reattachment all arrive intact.
    // Wait for `BETWEEN_SHUTDOWN_AND_ATTACH` (which is emitted after
    // `ticks_before` and the restart gap), then assert all three markers.
    let replay = collect_ws_capture_until(
        addr,
        &term,
        None,
        "BETWEEN_SHUTDOWN_AND_ATTACH",
        Duration::from_secs(15),
    )
    .await;
    assert!(
        replay.binary_output.contains("PRE_MARKER_OK"),
        "missing pre-restart output in binary replay:\n{}",
        replay.binary_output
    );
    assert!(
        replay
            .binary_output
            .contains(&format!("TICK_{target_tick}_OK")),
        "missing post-restart tick TICK_{target_tick}_OK in binary replay:\n{}",
        replay.binary_output
    );
    assert_eq!(
        replay.program_title.as_deref(),
        Some("SidecarTitleAlive"),
        "expected restored OSC title in parsed session/program WS frame"
    );

    // Stop the devserver and verify both shim and shell are cleanly reaped.
    let _ = std::fs::write(&done_file, "stop");
    let mut stop_cmd = sandbox.command();
    stop_cmd.args(["devserver", "stop", "--service=chan"]);
    let stop_out = run_chan(stop_cmd).await;
    assert!(
        stop_out.status.success(),
        "stop failed ({}):\nstderr: {}",
        stop_out.status,
        String::from_utf8_lossy(&stop_out.stderr)
    );
    wait_process_exited(shim_pid, shim_ct, Duration::from_secs(10), "shim").await;
    wait_process_exited(shell_pid, shell_ct, Duration::from_secs(10), "shell").await;
    assert!(
        !sandbox.sidecar_manifest_path().exists(),
        "sidecar-restart.json should be removed on stop"
    );
}

#[tokio::test]
async fn self_restart_from_inside_sidecar_terminal_keeps_caller_shell_alive() {
    let sandbox = SidecarSandbox::new();
    let (port, addr) = start_daemon_on_free_port(&sandbox).await;
    let client = http_client();
    let pid1 = sandbox.read_daemon_pid().expect("pid1");
    let devserver_token = sandbox.read_devserver_token();

    let pid_file = sandbox.scratch_file("self-restart.pid");
    let rc_file = sandbox.scratch_file("self-restart.rc");
    let done_file = sandbox.scratch_file("self-restart.done");

    #[cfg(windows)]
    let cmd = format!(
        "[System.IO.File]::WriteAllText('{}', \"$PID\"); \
         & '{}' devserver restart --service=chan --no-tunnel --bind=127.0.0.1 --port={port}; \
         $rc = $LASTEXITCODE; \
         [System.IO.File]::WriteAllText('{}', \"RC=$rc\"); \
         [Console]::Write(\"SELF_RESTART_SURVIVED_RC=$rc`r`n\"); \
         while (-not (Test-Path '{}')) {{ Start-Sleep -Milliseconds 100 }}",
        ps_single_quote(&pid_file.to_string_lossy()),
        ps_single_quote(CHAN),
        ps_single_quote(&rc_file.to_string_lossy()),
        ps_single_quote(&done_file.to_string_lossy()),
    );
    #[cfg(not(windows))]
    let cmd = format!(
        "printf '%s' \"$$\" > '{}'; \
         '{}' devserver restart --service=chan --no-tunnel --bind=127.0.0.1 --port={port}; \
         rc=$?; \
         printf 'RC=%s' \"$rc\" > '{}'; \
         printf 'SELF_RESTART_SURVIVED_RC=%s\\n' \"$rc\"; \
         while [ ! -e '{}' ]; do sleep 0.1; done",
        sh_single_quote(&pid_file.to_string_lossy()),
        sh_single_quote(CHAN),
        sh_single_quote(&rc_file.to_string_lossy()),
        sh_single_quote(&done_file.to_string_lossy()),
    );

    let term =
        open_windowed_terminal(&client, addr, &devserver_token, "self-restart", Some(&cmd)).await;
    let shell_pid: u32 = wait_for_file_text(&pid_file, Duration::from_secs(15), "caller pid")
        .await
        .parse()
        .expect("parse caller pid");
    let shell_ct = process_creation_time(shell_pid).unwrap_or(0);
    let (shim_pid, shim_ct) =
        wait_for_manifest_session(&sandbox, &term.session_id, Duration::from_secs(15)).await;

    // Wait for the caller's own restart command to complete and record RC=0.
    let rc_text = wait_for_file_text(&rc_file, Duration::from_secs(45), "self-restart rc").await;
    assert_eq!(
        rc_text,
        "RC=0",
        "self-restart from inside sidecar terminal failed ({rc_text}); log:\n{}",
        sandbox.read_log()
    );

    let pid2 = sandbox.read_daemon_pid().expect("pid2");
    assert_ne!(pid1, pid2, "self-restart must spawn a fresh daemon PID");
    assert!(health_ok(&client, addr).await, "pid2 should be healthy");
    assert!(
        !process_exit_confirmed(shell_pid, shell_ct),
        "caller shell pid {shell_pid} must stay alive after self-restart"
    );
    assert!(
        !process_exit_confirmed(shim_pid, shim_ct),
        "caller shim pid {shim_pid} must stay alive after self-restart"
    );

    let ws_out = collect_ws_output_until(
        addr,
        &term,
        None,
        "SELF_RESTART_SURVIVED_RC=0",
        Duration::from_secs(15),
    )
    .await;
    assert!(ws_out.contains("SELF_RESTART_SURVIVED_RC=0"));

    let _ = std::fs::write(&done_file, "stop");
    let mut stop_cmd = sandbox.command();
    stop_cmd.args(["devserver", "stop", "--service=chan"]);
    let stop_out = run_chan(stop_cmd).await;
    assert!(stop_out.status.success(), "stop failed");
    wait_process_exited(shim_pid, shim_ct, Duration::from_secs(10), "shim").await;
    wait_process_exited(shell_pid, shell_ct, Duration::from_secs(10), "shell").await;
}

#[tokio::test]
async fn abrupt_crash_recovery_restart_after_crash_and_server_absent_stop_sweep() {
    let sandbox = SidecarSandbox::new();
    let (port, addr) = start_daemon_on_free_port(&sandbox).await;
    let client = http_client();
    let pid1 = sandbox.read_daemon_pid().expect("pid1");
    let pid1_ct = process_creation_time(pid1).unwrap_or(0);
    let devserver_token = sandbox.read_devserver_token();

    let pid_file = sandbox.scratch_file("crash-shell.pid");
    let tick_file = sandbox.scratch_file("crash-shell.ticks");
    let done_file = sandbox.scratch_file("crash-shell.done");

    let downtime_trigger = sandbox.scratch_file("crash-shell.downtime-go");
    let downtime_ack = sandbox.scratch_file("crash-shell.downtime-ack");

    #[cfg(windows)]
    let cmd = format!(
        "[System.IO.File]::WriteAllText('{}', \"$PID\"); \
         $pre = 'CRASH_' + 'BEFORE_OK'; \
         $dt_title = 'Sidecar' + 'Title' + 'Downtime'; \
         $down = 'STRICT_CRASH_' + 'DOWNTIME_OK'; \
         [Console]::Write(\"$pre`r`n\"); \
         $i = 0; $emitted = $false; \
         while (-not (Test-Path '{}') -and $i -lt 500) {{ \
           $i++; \
           [Console]::Write(\"CRASH_TICK_${{i}}_OK`r`n\"); \
           [System.IO.File]::WriteAllText('{}', \"$i\"); \
           if (-not $emitted -and (Test-Path '{}')) {{ \
             [Console]::Write(\"$([char]27)]2;$dt_title$([char]7)$down`r`n\"); \
             [System.IO.File]::WriteAllText('{}', 'done'); \
             $emitted = $true \
           }}; \
           Start-Sleep -Milliseconds 120 \
         }}",
        ps_single_quote(&pid_file.to_string_lossy()),
        ps_single_quote(&done_file.to_string_lossy()),
        ps_single_quote(&tick_file.to_string_lossy()),
        ps_single_quote(&downtime_trigger.to_string_lossy()),
        ps_single_quote(&downtime_ack.to_string_lossy()),
    );
    #[cfg(not(windows))]
    let cmd = format!(
        "printf '%s' \"$$\" > '{}'; \
         pre='CRASH_''BEFORE_OK'; \
         dt_title='Sidecar''Title''Downtime'; \
         down='STRICT_CRASH_''DOWNTIME_OK'; \
         printf '%s\\n' \"$pre\"; \
         i=0; emitted=0; \
         while [ ! -e '{}' ] && [ \"$i\" -lt 500 ]; do \
           i=$((i + 1)); \
           printf 'CRASH_TICK_%s_OK\\n' \"$i\"; \
           printf '%s' \"$i\" > '{}'; \
           if [ \"$emitted\" -eq 0 ] && [ -e '{}' ]; then \
             printf '\\033]2;%s\\007%s\\n' \"$dt_title\" \"$down\"; \
             printf 'done' > '{}'; \
             emitted=1; \
           fi; \
           sleep 0.12; \
         done",
        sh_single_quote(&pid_file.to_string_lossy()),
        sh_single_quote(&done_file.to_string_lossy()),
        sh_single_quote(&tick_file.to_string_lossy()),
        sh_single_quote(&downtime_trigger.to_string_lossy()),
        sh_single_quote(&downtime_ack.to_string_lossy()),
    );
    assert!(!cmd.contains("SidecarTitleDowntime"));
    assert!(!cmd.contains("CRASH_BEFORE_OK"));
    assert!(!cmd.contains("STRICT_CRASH_DOWNTIME_OK"));

    let term =
        open_windowed_terminal(&client, addr, &devserver_token, "crash-sidecar", Some(&cmd)).await;
    let shell_pid: u32 = wait_for_file_text(&pid_file, Duration::from_secs(15), "crash shell pid")
        .await
        .parse()
        .expect("parse crash shell pid");
    let shell_ct = process_creation_time(shell_pid).unwrap_or(0);
    let (shim_pid, shim_ct) =
        wait_for_manifest_session(&sandbox, &term.session_id, Duration::from_secs(15)).await;
    let ticks_before: u64 =
        wait_for_file_text(&tick_file, Duration::from_secs(10), "pre-crash ticks")
            .await
            .parse()
            .expect("parse pre-crash ticks");

    // 1. Abruptly kill pid1 (SIGKILL on Unix, TerminateProcess on Windows),
    //    bypassing graceful shutdown and seal_flush_detach().
    hard_kill_pid(pid1);
    wait_process_exited(pid1, pid1_ct, Duration::from_secs(10), "killed pid1").await;
    assert!(
        !health_ok(&client, addr).await,
        "killed devserver must not answer /api/health"
    );

    // Emit a dedicated marker strictly while zero devserver process exists,
    // plus advance ticks during full downtime.
    std::fs::write(&downtime_trigger, "go").expect("write crash downtime trigger");
    let _ = wait_for_file_text(&downtime_ack, Duration::from_secs(10), "crash downtime ack").await;
    let downtime_target = ticks_before + 3;
    let dt_deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let cur: u64 = std::fs::read_to_string(&tick_file)
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .unwrap_or(0);
        if cur >= downtime_target {
            break;
        }
        assert!(
            Instant::now() < dt_deadline,
            "shell stopped ticking while devserver was down (cur={cur})"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // 2. Start a fresh devserver (pid2) and verify crash recovery.
    let mut start2_cmd = sandbox.command();
    start2_cmd.args([
        "devserver",
        "start",
        "--service=chan",
        "--no-tunnel",
        "--bind=127.0.0.1",
        &format!("--port={port}"),
    ]);
    let start2_out = run_chan(start2_cmd).await;
    assert!(
        start2_out.status.success(),
        "post-crash start failed ({}):\nstderr: {}\nlog:\n{}",
        start2_out.status,
        String::from_utf8_lossy(&start2_out.stderr),
        sandbox.read_log()
    );
    let pid2 = sandbox.read_daemon_pid().expect("pid2");
    assert_ne!(pid1, pid2);
    assert!(health_ok(&client, addr).await);
    assert!(!process_exit_confirmed(shim_pid, shim_ct));
    assert!(!process_exit_confirmed(shell_pid, shell_ct));

    let recovered = collect_ws_capture_until(
        addr,
        &term,
        None,
        &format!("CRASH_TICK_{downtime_target}_OK"),
        Duration::from_secs(15),
    )
    .await;
    assert!(
        recovered.binary_output.contains("CRASH_BEFORE_OK"),
        "missing pre-crash output after recovery:\n{}",
        recovered.binary_output
    );
    assert!(
        recovered.binary_output.contains("STRICT_CRASH_DOWNTIME_OK"),
        "missing strict-downtime output after recovery:\n{}",
        recovered.binary_output
    );
    assert_eq!(
        recovered.program_title.as_deref(),
        Some("SidecarTitleDowntime"),
        "expected downtime OSC title parsed from sidecar replay after crash recovery"
    );

    // 3. Restart-after-crash: warm restart pid2 -> pid3 keeps same shell alive.
    let mut restart_cmd = sandbox.command();
    restart_cmd.args([
        "devserver",
        "restart",
        "--service=chan",
        "--no-tunnel",
        "--bind=127.0.0.1",
        &format!("--port={port}"),
    ]);
    let restart_out = run_chan(restart_cmd).await;
    assert!(
        restart_out.status.success(),
        "restart-after-crash failed ({}):\nstderr: {}\nlog:\n{}",
        restart_out.status,
        String::from_utf8_lossy(&restart_out.stderr),
        sandbox.read_log()
    );
    let pid3 = sandbox.read_daemon_pid().expect("pid3");
    let pid3_ct = process_creation_time(pid3).unwrap_or(0);
    assert_ne!(pid2, pid3);
    assert!(health_ok(&client, addr).await, "pid3 should be healthy");
    assert!(!process_exit_confirmed(shim_pid, shim_ct));
    assert!(!process_exit_confirmed(shell_pid, shell_ct));

    // Prove pid3 actually adopted and serves the surviving session (not just
    // that the processes are still alive): wait for ticks to advance further
    // and attach over WS to pid3.
    let ticks_on_pid3: u64 = wait_for_file_text(&tick_file, Duration::from_secs(10), "pid3 ticks")
        .await
        .parse()
        .expect("parse pid3 ticks");
    let pid3_target = ticks_on_pid3 + 2;
    let pid3_output = collect_ws_output_until(
        addr,
        &term,
        None,
        &format!("CRASH_TICK_{pid3_target}_OK"),
        Duration::from_secs(15),
    )
    .await;
    assert!(
        pid3_output.contains("CRASH_BEFORE_OK"),
        "missing pre-crash output after restart-after-crash adoption on pid3:\n{pid3_output}"
    );
    assert!(
        pid3_output.contains("STRICT_CRASH_DOWNTIME_OK"),
        "missing downtime output after restart-after-crash adoption on pid3:\n{pid3_output}"
    );

    // 4. Stop-with-server-absent: hard-kill pid3, then run `devserver stop`
    //    and prove the fallback sweep closes the orphaned shim and shell.
    hard_kill_pid(pid3);
    wait_process_exited(pid3, pid3_ct, Duration::from_secs(10), "killed pid3").await;
    assert!(!process_exit_confirmed(shim_pid, shim_ct));

    let mut sweep_stop = sandbox.command();
    sweep_stop.args(["devserver", "stop", "--service=chan"]);
    let sweep_out = run_chan(sweep_stop).await;
    assert!(
        sweep_out.status.success(),
        "server-absent stop sweep failed ({}):\nstderr: {}",
        sweep_out.status,
        String::from_utf8_lossy(&sweep_out.stderr)
    );
    wait_process_exited(shim_pid, shim_ct, Duration::from_secs(10), "swept shim").await;
    wait_process_exited(shell_pid, shell_ct, Duration::from_secs(10), "swept shell").await;
    assert!(
        !sandbox.sidecar_manifest_path().exists(),
        "sidecar-restart.json should be cleaned by stop sweep"
    );
}

#[tokio::test]
async fn kill_sessions_restart_and_flooding_drain_reap_cleanly() {
    let sandbox = SidecarSandbox::new();
    let (port, addr) = start_daemon_on_free_port(&sandbox).await;
    let client = http_client();
    let pid1 = sandbox.read_daemon_pid().expect("pid1");
    let devserver_token = sandbox.read_devserver_token();

    let flood_pid_file = sandbox.scratch_file("flood1.pid");
    #[cfg(windows)]
    let flood_cmd = format!(
        "[System.IO.File]::WriteAllText('{}', \"$PID\"); \
         $line = 'FLOOD_' + ('X' * 200); \
         while ($true) {{ [Console]::WriteLine($line) }}",
        ps_single_quote(&flood_pid_file.to_string_lossy()),
    );
    #[cfg(not(windows))]
    let flood_cmd = format!(
        "printf '%s' \"$$\" > '{}'; \
         while :; do printf 'FLOOD_XXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXXX\\n'; done",
        sh_single_quote(&flood_pid_file.to_string_lossy()),
    );

    let term1 = open_windowed_terminal(
        &client,
        addr,
        &devserver_token,
        "flood-kill",
        Some(&flood_cmd),
    )
    .await;
    let shell1_pid: u32 =
        wait_for_file_text(&flood_pid_file, Duration::from_secs(15), "flood1 pid")
            .await
            .parse()
            .expect("parse flood1 pid");
    let shell1_ct = process_creation_time(shell1_pid).unwrap_or(0);
    let (shim1_pid, shim1_ct) =
        wait_for_manifest_session(&sandbox, &term1.session_id, Duration::from_secs(15)).await;

    // 1. `restart --kill-sessions` must replace the daemon AND close the
    //    flooding PTY/ConPTY cleanly without ClosePseudoConsole deadlock.
    let mut kill_restart = sandbox.command();
    kill_restart.args([
        "devserver",
        "restart",
        "--service=chan",
        "--kill-sessions",
        "--no-tunnel",
        "--bind=127.0.0.1",
        &format!("--port={port}"),
    ]);
    let kr_out = run_chan(kill_restart).await;
    assert!(
        kr_out.status.success(),
        "restart --kill-sessions failed ({}):\nstderr: {}\nlog:\n{}",
        kr_out.status,
        String::from_utf8_lossy(&kr_out.stderr),
        sandbox.read_log()
    );
    let pid2 = sandbox.read_daemon_pid().expect("pid2");
    assert_ne!(pid1, pid2);
    wait_process_exited(shim1_pid, shim1_ct, Duration::from_secs(10), "shim1").await;
    wait_process_exited(shell1_pid, shell1_ct, Duration::from_secs(10), "shell1").await;

    // 2. Spawn a second flooding terminal on pid2 and call explicit HTTP
    //    POST /api/devserver/terminal-sessions/drain -> must report closed >= 1
    //    and lingering == [] (real Exit-ack + retirement proof on Windows too).
    let flood2_pid_file = sandbox.scratch_file("flood2.pid");
    #[cfg(windows)]
    let flood2_cmd = format!(
        "[System.IO.File]::WriteAllText('{}', \"$PID\"); \
         $line = 'DRAIN_' + ('Y' * 200); \
         while ($true) {{ [Console]::WriteLine($line) }}",
        ps_single_quote(&flood2_pid_file.to_string_lossy()),
    );
    #[cfg(not(windows))]
    let flood2_cmd = format!(
        "printf '%s' \"$$\" > '{}'; \
         while :; do printf 'DRAIN_YYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYYY\\n'; done",
        sh_single_quote(&flood2_pid_file.to_string_lossy()),
    );

    let term2 = open_windowed_terminal(
        &client,
        addr,
        &devserver_token,
        "flood-drain",
        Some(&flood2_cmd),
    )
    .await;
    let shell2_pid: u32 =
        wait_for_file_text(&flood2_pid_file, Duration::from_secs(15), "flood2 pid")
            .await
            .parse()
            .expect("parse flood2 pid");
    let shell2_ct = process_creation_time(shell2_pid).unwrap_or(0);
    let (shim2_pid, shim2_ct) =
        wait_for_manifest_session(&sandbox, &term2.session_id, Duration::from_secs(15)).await;

    let drain_resp = client
        .post(format!(
            "http://{addr}/api/devserver/terminal-sessions/drain"
        ))
        .bearer_auth(&devserver_token)
        .send()
        .await
        .expect("POST /api/devserver/terminal-sessions/drain");
    let drain_status = drain_resp.status();
    let drain_body = drain_resp.text().await.unwrap_or_default();
    assert!(
        drain_status.is_success(),
        "drain failed ({drain_status}): {drain_body}"
    );
    let drain_json: serde_json::Value = serde_json::from_str(&drain_body).expect("drain json");
    let closed_count = drain_json["closed"].as_u64().unwrap_or(0);
    let dead_count = drain_json["dead"].as_u64().unwrap_or(0);
    assert!(
        closed_count >= 1,
        "drain should close the flooding sidecar session: {drain_body}"
    );
    assert!(
        dead_count >= 1 && dead_count == closed_count,
        "drain must confirm dead == closed ({dead_count} vs {closed_count}): {drain_body}"
    );
    assert_eq!(
        drain_json["lingering"].as_array().map(Vec::len),
        Some(0),
        "drain must confirm zero lingering processes via real Exit/retirement proof: {drain_body}"
    );
    wait_process_exited(shim2_pid, shim2_ct, Duration::from_secs(10), "shim2").await;
    wait_process_exited(shell2_pid, shell2_ct, Duration::from_secs(10), "shell2").await;

    let mut stop_cmd = sandbox.command();
    stop_cmd.args(["devserver", "stop", "--service=chan"]);
    let stop_out = run_chan(stop_cmd).await;
    assert!(stop_out.status.success(), "final stop failed");
}

#[tokio::test]
async fn default_shell_tab_spawns_and_survives_warm_restart() {
    let sandbox = SidecarSandbox::new();
    let (port, addr) = start_daemon_on_free_port(&sandbox).await;
    let client = http_client();
    let pid1 = sandbox.read_daemon_pid().expect("pid1");
    let devserver_token = sandbox.read_devserver_token();

    // Open a windowed terminal with NO explicit command (default interactive
    // shell), exercising empty-argv default program spawning inside __pty-shim.
    let term = open_windowed_terminal(&client, addr, &devserver_token, "default-shell", None).await;
    let (shim_pid, shim_ct) =
        wait_for_manifest_session(&sandbox, &term.session_id, Duration::from_secs(15)).await;

    let before_file = sandbox.scratch_file("default-before.txt");
    let after_file = sandbox.scratch_file("default-after.txt");

    // Run a command over WS in the default shell before restart, proving real
    // shell execution via a redirected file and stdout ring output.
    let before_cmd = format!(
        "echo DEFAULT_BEFORE_FILE > \"{}\"\recho DEFAULT_BEFORE_RESTART\r",
        before_file.display()
    );
    let before = collect_ws_output_until(
        addr,
        &term,
        Some(&before_cmd),
        "DEFAULT_BEFORE_RESTART",
        Duration::from_secs(15),
    )
    .await;
    assert!(before.contains("DEFAULT_BEFORE_RESTART"));
    let before_disk =
        wait_for_file_text(&before_file, Duration::from_secs(10), "default-before file").await;
    assert!(
        before_disk.contains("DEFAULT_BEFORE_FILE"),
        "expected default shell to execute pre-restart redirect, got: {before_disk:?}"
    );

    // Warm restart must preserve the default shell and shim.
    let mut restart_cmd = sandbox.command();
    restart_cmd.args([
        "devserver",
        "restart",
        "--service=chan",
        "--no-tunnel",
        "--bind=127.0.0.1",
        &format!("--port={port}"),
    ]);
    let restart_out = run_chan(restart_cmd).await;
    assert!(
        restart_out.status.success(),
        "warm restart failed ({}):\nstderr: {}\nlog:\n{}",
        restart_out.status,
        String::from_utf8_lossy(&restart_out.stderr),
        sandbox.read_log()
    );
    let pid2 = sandbox.read_daemon_pid().expect("pid2");
    assert_ne!(pid1, pid2);
    assert!(!process_exit_confirmed(shim_pid, shim_ct));

    // Reattach on the replacement daemon and verify the same default shell
    // still replays pre-restart output and executes new interactive input.
    let after_cmd = format!(
        "echo DEFAULT_AFTER_FILE > \"{}\"\recho DEFAULT_AFTER_RESTART\r",
        after_file.display()
    );
    let after = collect_ws_output_until(
        addr,
        &term,
        Some(&after_cmd),
        "DEFAULT_AFTER_RESTART",
        Duration::from_secs(15),
    )
    .await;
    assert!(after.contains("DEFAULT_BEFORE_RESTART"));
    assert!(after.contains("DEFAULT_AFTER_RESTART"));
    let after_disk =
        wait_for_file_text(&after_file, Duration::from_secs(10), "default-after file").await;
    assert!(
        after_disk.contains("DEFAULT_AFTER_FILE"),
        "expected default shell to execute post-restart redirect, got: {after_disk:?}"
    );

    let mut stop_cmd = sandbox.command();
    stop_cmd.args(["devserver", "stop", "--service=chan"]);
    let stop_out = run_chan(stop_cmd).await;
    assert!(stop_out.status.success(), "stop failed");
    wait_process_exited(shim_pid, shim_ct, Duration::from_secs(10), "default shim").await;
}

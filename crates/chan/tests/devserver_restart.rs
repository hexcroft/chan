//! Subprocess integration proofs for `--service=chan` graceful shutdown and
//! detached restart (`__restart-devserver`), covering both ordinary restarts
//! with leaked terminal environment variables and restarting from inside a
//! live terminal hosted by the devserver itself (ConPTY on Windows, PTY on
//! Unix).

use std::net::{SocketAddr, TcpListener};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use tempfile::TempDir;

const CHAN: &str = env!("CARGO_BIN_EXE_chan");

fn is_chan_var_case_insensitive(key: &std::ffi::OsStr) -> bool {
    let upper = key.to_string_lossy().to_ascii_uppercase();
    upper == "CHAN" || upper.starts_with("CHAN_")
}

struct RestartSandbox {
    chan_home: TempDir,
    home: TempDir,
    runtime: TempDir,
    scratch: TempDir,
}

impl RestartSandbox {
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

    fn workspace(&self, name: &str) -> PathBuf {
        let root = self.scratch.path().join(name);
        std::fs::create_dir_all(&root).expect("create workspace root");
        root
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

    fn devserver_config_path(&self) -> PathBuf {
        self.chan_home.path().join("devserver").join("config.json")
    }

    fn devserver_log_path(&self) -> PathBuf {
        self.chan_home
            .path()
            .join("devserver")
            .join("devserver.log")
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

    fn read_log(&self) -> String {
        std::fs::read_to_string(self.devserver_log_path()).unwrap_or_default()
    }
}

impl Drop for RestartSandbox {
    fn drop(&mut self) {
        let _ = self
            .command()
            .args(["devserver", "stop", "--service=chan"])
            .output();
        // On a failing test, an in-flight detached `__restart-devserver` helper
        // can start a replacement daemon right after the first stop completes.
        // Give it a short beat to settle and issue a second stop so no daemon
        // survives against the deleted temporary CHAN_HOME.
        if std::thread::panicking() || self.daemon_record_path().exists() {
            std::thread::sleep(Duration::from_millis(500));
            let _ = self
                .command()
                .args(["devserver", "stop", "--service=chan"])
                .output();
        }
    }
}

const PORT_IN_USE: &str = "the port is already in use";
const PORT_ATTEMPTS: usize = 5;

fn free_loopback_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().expect("ephemeral local_addr").port()
}

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(5))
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

async fn start_daemon_on_free_port(sandbox: &RestartSandbox) -> (u16, SocketAddr) {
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

async fn mount_workspace(
    client: &reqwest::Client,
    addr: SocketAddr,
    token: &str,
    root: &Path,
) -> (String, String) {
    let resp = client
        .post(format!("http://{addr}/api/devserver/workspaces"))
        .bearer_auth(token)
        .json(&serde_json::json!({ "path": root.to_string_lossy() }))
        .send()
        .await
        .expect("POST /api/devserver/workspaces");
    let status = resp.status();
    let text = resp.text().await.unwrap_or_default();
    assert!(
        status.is_success(),
        "POST /api/devserver/workspaces -> {status}: {text}"
    );
    let mounted: serde_json::Value = serde_json::from_str(&text).expect("mounted json");
    let prefix = mounted["prefix"]
        .as_str()
        .expect("workspace prefix")
        .to_string();

    let list_resp = client
        .get(format!("http://{addr}/api/devserver/workspaces"))
        .bearer_auth(token)
        .send()
        .await
        .expect("GET /api/devserver/workspaces");
    let list_text = list_resp.text().await.unwrap_or_default();
    let entries: Vec<serde_json::Value> =
        serde_json::from_str(&list_text).expect("workspace list json");
    let ws_token = entries
        .iter()
        .find(|entry| entry["prefix"].as_str() == Some(prefix.as_str()))
        .and_then(|entry| entry["token"].as_str())
        .expect("workspace token")
        .to_string();

    (prefix, ws_token)
}

#[tokio::test]
async fn detached_restart_replaces_daemon_gracefully_and_scrubs_terminal_env() {
    let sandbox = RestartSandbox::new();
    let (port, addr) = start_daemon_on_free_port(&sandbox).await;
    let client = http_client();
    let pid1 = sandbox.read_daemon_pid().expect("pid1 in daemon.json");
    assert!(health_ok(&client, addr).await, "pid1 should be healthy");

    let mut restart_cmd = sandbox.command();
    restart_cmd
        .env("CHAN", "1")
        .env("CHAN_CONTROL_SOCKET", "stale-control-socket")
        .env("CHAN_SESSION_ID", "stale-session-id")
        .env("CHAN_TAB_NAME", "Terminal-99")
        .env("CHAN_AGENT", "agy")
        .env("CHAN_DESKTOP_HANDOFF", "1")
        .env("CHAN_TUNNEL_URL", "https://stale.example/v1/tunnel")
        .args([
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
        "restart failed ({}):\nstdout: {}\nstderr: {}\nlog:\n{}",
        restart_out.status,
        String::from_utf8_lossy(&restart_out.stdout),
        String::from_utf8_lossy(&restart_out.stderr),
        sandbox.read_log()
    );

    let pid2 = sandbox.read_daemon_pid().expect("pid2 in daemon.json");
    assert_ne!(pid1, pid2, "restart must spawn a fresh daemon PID");
    assert!(health_ok(&client, addr).await, "pid2 should be healthy");

    // Verify end-to-end that the replacement daemon scrubbed all inherited
    // caller terminal and tunnel environment variables before spawning PTYs.
    let devserver_token = sandbox.read_devserver_token();
    let ws_root = sandbox.workspace("env-scrub-ws");
    let (prefix, ws_token) = mount_workspace(&client, addr, &devserver_token, &ws_root).await;
    let probe_path = sandbox.scratch.path().join("env-probe.txt");
    let probe_tmp = sandbox.scratch.path().join("env-probe.txt.tmp");
    #[cfg(windows)]
    let probe_cmd = format!(
        "[System.IO.File]::WriteAllText('{}', \"AGENT=$($env:CHAN_AGENT)|HANDOFF=$($env:CHAN_DESKTOP_HANDOFF)|TUNNEL=$($env:CHAN_TUNNEL_URL)|CTRL=$($env:CHAN_CONTROL_SOCKET)|SID=$($env:CHAN_SESSION_ID)|TAB=$($env:CHAN_TAB_NAME)\"); Move-Item -Force '{}' '{}'",
        probe_tmp.to_string_lossy().replace('\'', "''"),
        probe_tmp.to_string_lossy().replace('\'', "''"),
        probe_path.to_string_lossy().replace('\'', "''"),
    );
    #[cfg(not(windows))]
    let probe_cmd = format!(
        "printf 'AGENT=%s|HANDOFF=%s|TUNNEL=%s|CTRL=%s|SID=%s|TAB=%s' \"$CHAN_AGENT\" \"$CHAN_DESKTOP_HANDOFF\" \"$CHAN_TUNNEL_URL\" \"$CHAN_CONTROL_SOCKET\" \"$CHAN_SESSION_ID\" \"$CHAN_TAB_NAME\" > '{}' && mv -f '{}' '{}'",
        probe_tmp.to_string_lossy().replace('\'', "'\\''"),
        probe_tmp.to_string_lossy().replace('\'', "'\\''"),
        probe_path.to_string_lossy().replace('\'', "'\\''"),
    );
    let probe_resp = client
        .post(format!("http://{addr}{prefix}/api/terminals"))
        .bearer_auth(&ws_token)
        .json(&serde_json::json!({
            "name": "env-probe",
            "command": probe_cmd,
        }))
        .send()
        .await
        .expect("POST /api/terminals for env probe");
    assert!(
        probe_resp.status().is_success(),
        "env probe terminal failed: {}",
        probe_resp.status()
    );
    let probe_deadline = Instant::now() + Duration::from_secs(15);
    let probe_contents = loop {
        if let Ok(contents) = std::fs::read_to_string(&probe_path) {
            break contents;
        }
        assert!(
            Instant::now() < probe_deadline,
            "env probe file never appeared; devserver.log:\n{}",
            sandbox.read_log()
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    assert!(
        probe_contents.contains("AGENT=|HANDOFF=|TUNNEL=|"),
        "caller terminal/tunnel env vars leaked into replacement daemon: {probe_contents}"
    );
    assert!(
        !probe_contents.contains("stale-control-socket")
            && !probe_contents.contains("stale-session-id")
            && !probe_contents.contains("Terminal-99"),
        "stale terminal metadata leaked into replacement daemon: {probe_contents}"
    );

    let log_after_restart = sandbox.read_log();
    assert!(
        !log_after_restart.contains("sending terminate signal"),
        "graceful shutdown should complete without signal escalation:\n{log_after_restart}"
    );

    let mut stop_cmd = sandbox.command();
    stop_cmd.args(["devserver", "stop", "--service=chan"]);
    let stop_out = run_chan(stop_cmd).await;
    assert!(
        stop_out.status.success(),
        "stop failed ({}):\nstderr: {}",
        stop_out.status,
        String::from_utf8_lossy(&stop_out.stderr)
    );
    assert!(
        !health_ok(&client, addr).await,
        "stopped daemon must no longer answer /api/health"
    );
    let stop_stderr = String::from_utf8_lossy(&stop_out.stderr);
    assert!(
        !stop_stderr.contains("sending terminate signal"),
        "graceful stop should complete without signal escalation:\n{stop_stderr}"
    );
}

#[tokio::test]
async fn restart_from_inside_devserver_hosted_terminal_survives_pty_close() {
    let sandbox = RestartSandbox::new();
    let (port, addr) = start_daemon_on_free_port(&sandbox).await;
    let client = http_client();
    let pid1 = sandbox.read_daemon_pid().expect("pid1 in daemon.json");
    let devserver_token = sandbox.read_devserver_token();

    let ws_root = sandbox.workspace("pty-restart-ws");
    let (prefix, ws_token) = mount_workspace(&client, addr, &devserver_token, &ws_root).await;

    // Invoke `chan devserver restart` from inside a real PTY/ConPTY owned by
    // the running devserver (`pid1`). When `pid1` shuts down it tears down
    // this PTY and kills the invoking shell; the detached `__restart-devserver`
    // helper must survive and start `pid2`.
    #[cfg(windows)]
    let restart_shell_cmd = format!(
        "& '{}' devserver restart --service=chan --no-tunnel --bind=127.0.0.1 --port={port}",
        CHAN.replace('\'', "''"),
    );
    #[cfg(not(windows))]
    let restart_shell_cmd = format!(
        "'{}' devserver restart --service=chan --no-tunnel --bind=127.0.0.1 --port={port}",
        CHAN.replace('\'', "'\\''"),
    );

    let term_resp = client
        .post(format!("http://{addr}{prefix}/api/terminals"))
        .bearer_auth(&ws_token)
        .json(&serde_json::json!({
            "name": "restart-caller",
            "command": restart_shell_cmd,
        }))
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
    let session_id = term_json["session"].as_str().expect("session id");

    let deadline = Instant::now() + Duration::from_secs(30);
    let pid2 = loop {
        if let Some(current_pid) = sandbox.read_daemon_pid() {
            if current_pid != pid1 && health_ok(&client, addr).await {
                break current_pid;
            }
        }
        if Instant::now() >= deadline {
            let mut ws_dump = String::new();
            let ws_url =
                format!("ws://{addr}{prefix}/api/terminal/ws?session={session_id}&t={ws_token}");
            if let Ok(Ok((mut ws, _))) = tokio::time::timeout(
                Duration::from_secs(2),
                tokio_tungstenite::connect_async(&ws_url),
            )
            .await
            {
                use futures::StreamExt;
                for _ in 0..16 {
                    match tokio::time::timeout(Duration::from_millis(250), ws.next()).await {
                        Ok(Some(Ok(msg))) => {
                            ws_dump.push_str(&format!("{msg:?}\n"));
                        }
                        _ => break,
                    }
                }
            }
            panic!(
                "devserver did not come back with a new PID after PTY-hosted restart (pid1={pid1}, latest_pid={:?}, term_body={term_body}):\n--- ws_dump ---\n{ws_dump}\n--- devserver.log ---\n{}",
                sandbox.read_daemon_pid(),
                sandbox.read_log()
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    };
    assert_ne!(pid1, pid2);

    let list_resp = client
        .get(format!("http://{addr}/api/devserver/workspaces"))
        .bearer_auth(&devserver_token)
        .send()
        .await
        .expect("GET workspaces on replacement daemon");
    assert!(
        list_resp.status().is_success(),
        "replacement daemon must answer authenticated workspace list"
    );
    let list_text = list_resp.text().await.unwrap_or_default();
    assert!(
        list_text.contains(&prefix),
        "mounted workspace {prefix} should still be present after restart: {list_text}"
    );

    let log_text = sandbox.read_log();
    assert!(
        !log_text.contains("sending terminate signal"),
        "PTY-hosted restart should shut down gracefully without signal escalation:\n{log_text}"
    );

    let mut stop_cmd = sandbox.command();
    stop_cmd.args(["devserver", "stop", "--service=chan"]);
    let stop_out = run_chan(stop_cmd).await;
    assert!(
        stop_out.status.success(),
        "stop failed ({}):\nstderr: {}",
        stop_out.status,
        String::from_utf8_lossy(&stop_out.stderr)
    );
}

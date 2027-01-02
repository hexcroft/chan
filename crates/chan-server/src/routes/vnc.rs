//! Raw RFB WebSocket bridge (`GET /api/vnc/ws`) for VNC client tabs.
//!
//! Bridges binary WebSocket frames to a TCP endpoint (`?host=...&port=...`) or,
//! on Unix hosts, a Unix domain socket (`?unix=...`, for QEMU `-vnc unix:...`).
//! Runs inside `chan-server` so local, SSH-tunneled, and gateway-tunneled
//! windows need no external websockify process.

#[cfg(unix)]
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chan_shell::{validate_vnc_unix_path, VncTarget, DEFAULT_VNC_PORT};
use futures::{SinkExt, StreamExt};
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::OwnedSemaphorePermit;
use tokio::time::timeout;

use crate::error::err;
use crate::extract::Query;
use crate::signal::now_unix_secs;
use crate::state::AppState;

/// Concurrent VNC WebSocket bridges allowed per tenant.
pub(crate) const MAX_VNC_CONNECTIONS_PER_TENANT: usize = 32;

/// Maximum time spent dialing the upstream VNC server before closing the
/// upgraded socket with a dial-error close frame.
const VNC_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Largest single WebSocket message accepted from the VNC client.
const MAX_VNC_WS_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Read buffer size for upstream RFB bytes pushed to the WebSocket.
const RFB_READ_BUF_BYTES: usize = 64 * 1024;

/// Application close code indicating the upstream VNC dial failed or timed out.
const CLOSE_CODE_DIAL_FAILED: u16 = 4002;

#[derive(Debug, Default, Deserialize)]
pub struct VncWsQuery {
    host: Option<String>,
    port: Option<u16>,
    unix: Option<String>,
    h: Option<String>,
    w: Option<String>,
}

fn parse_query_target(query: &VncWsQuery) -> Result<VncTarget, (StatusCode, String)> {
    match (&query.unix, &query.host, query.port) {
        (Some(_), Some(_), _) | (Some(_), _, Some(_)) => Err((
            StatusCode::BAD_REQUEST,
            "specify either host/port or unix, not both".into(),
        )),
        (Some(path), None, None) => {
            validate_vnc_unix_path(path).map_err(|msg| (StatusCode::BAD_REQUEST, msg))?;
            #[cfg(not(unix))]
            {
                Err((
                    StatusCode::NOT_IMPLEMENTED,
                    "Unix domain socket VNC targets are only supported on Unix hosts".into(),
                ))
            }
            #[cfg(unix)]
            {
                Ok(VncTarget::Unix { path: path.clone() })
            }
        }
        (None, Some(host), port) => {
            let target = VncTarget::Tcp {
                host: host.trim().to_owned(),
                port: port.unwrap_or(DEFAULT_VNC_PORT),
            };
            target
                .validate()
                .map_err(|msg| (StatusCode::BAD_REQUEST, msg))?;
            Ok(target)
        }
        (None, None, _) => Err((
            StatusCode::BAD_REQUEST,
            "VNC target requires host or unix query parameter".into(),
        )),
    }
}

/// `GET /api/vnc/ws` - upgrade a VNC tab's WebSocket and bridge binary RFB
/// frames to the requested TCP or Unix socket endpoint.
pub async fn api_vnc_ws(
    State(state): State<Arc<AppState>>,
    Query(query): Query<VncWsQuery>,
    ws: WebSocketUpgrade,
) -> Response {
    let target = match parse_query_target(&query) {
        Ok(target) => target,
        Err((status, message)) => return err(status, message),
    };
    let permit = match Arc::clone(&state.vnc_permits).try_acquire_owned() {
        Ok(permit) => permit,
        Err(_) => {
            return err(
                StatusCode::SERVICE_UNAVAILABLE,
                "too many active VNC connections".into(),
            );
        }
    };
    let clients = state.client_sessions.clone();
    let holder = query.h;
    let window = query.w.unwrap_or_default();

    ws.protocols(["binary"])
        .max_message_size(MAX_VNC_WS_FRAME_BYTES)
        .on_upgrade(move |socket| {
            crate::client_connections::serve(
                socket,
                clients,
                holder,
                window,
                "vnc",
                move |socket, client| vnc_ws_bridge(socket, state, target, permit, client),
            )
        })
        .into_response()
}

async fn vnc_ws_bridge(
    mut socket: WebSocket,
    state: Arc<AppState>,
    target: VncTarget,
    _permit: OwnedSemaphorePermit,
    _client: chan_library::client_sessions::ClientConnection,
) {
    state
        .last_activity
        .store(now_unix_secs(), Ordering::Relaxed);
    let mut shutdown = state.shutdown_rx.clone();
    // Keep the tenant's stop signal outside every await, including the
    // greeting, blocked writes and the closing handshake. Neither half of
    // the pump outlives this future on a session detach.
    tokio::select! {
        biased;
        _ = shutdown.wait_for(|stop| *stop) => {}
        _ = async {
            let end = match target {
                VncTarget::Tcp { host, port } => {
                    bridge(&mut socket, &state, async {
                        let stream = TcpStream::connect((host.as_str(), port)).await?;
                        let _ = stream.set_nodelay(true);
                        Ok(stream)
                    }).await
                }
                #[cfg(unix)]
                VncTarget::Unix { path } => bridge(&mut socket, &state, dial_unix(path)).await,
                #[cfg(not(unix))]
                VncTarget::Unix { .. } => End::DialFailed,
            };
            end.finish(&mut socket).await;
        } => return,
    }
    // A sleeping browser may never drain the send buffer. Give a live
    // one a chance to receive Going Away without waiting for a reply.
    let _ = timeout(
        Duration::from_millis(200),
        socket.send(close(1001, "server shutting down")),
    )
    .await;
}

#[cfg(unix)]
async fn dial_unix(path: String) -> std::io::Result<tokio::net::UnixStream> {
    // Filesystem lookups can block on a network mount. Resolve the parent
    // before comparing it with the directories used by local IPC.
    let path = tokio::task::spawn_blocking(move || checked_socket_path(Path::new(&path)))
        .await
        .map_err(std::io::Error::other)?
        .inspect_err(|err| tracing::debug!(kind = ?err.kind(), "VNC socket validation failed"))?;
    tokio::net::UnixStream::connect(path).await
}

#[cfg(unix)]
fn checked_socket_path(path: &Path) -> std::io::Result<PathBuf> {
    checked_socket_path_in(
        path,
        crate::mcp_bridge::runtime_dir().as_deref(),
        &std::env::temp_dir(),
        Path::new("/tmp"),
    )
}

#[cfg(unix)]
fn checked_socket_path_in(
    path: &Path,
    runtime: Option<&Path>,
    temp: &Path,
    system_tmp: &Path,
) -> std::io::Result<PathBuf> {
    use std::io::ErrorKind;
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    fn existing_dir(dir: &Path) -> std::io::Result<Option<PathBuf>> {
        match dir.canonicalize() {
            Ok(dir) => Ok(Some(dir)),
            Err(err) if err.kind() == ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err),
        }
    }

    let denied = || std::io::Error::from(ErrorKind::PermissionDenied);
    let parent = path.parent().ok_or_else(denied)?.canonicalize()?;
    let name = path.file_name().ok_or_else(denied)?;
    // QEMU and libvirt share the runtime directory with chan. Only chan's
    // own endpoint names and devserver subtree are reserved here.
    if let Some(rt) = runtime.map(existing_dir).transpose()?.flatten() {
        if let Ok(relative) = parent.strip_prefix(rt) {
            let direct = relative.as_os_str().is_empty();
            let bytes = name.as_encoded_bytes();
            if relative.starts_with("chan-devserver")
                || (direct
                    && (bytes.starts_with(b"chan-control-")
                        || bytes.starts_with(b"chan-mcp-")
                        || bytes.starts_with(b"chan-pty-")
                        || bytes.starts_with(b"chan-desktop.")))
            {
                return Err(denied());
            }
        }
    }
    // A sibling process may have a different TMPDIR. Control and MCP
    // always fall back to /tmp, whereas the handoffs use temp_dir().
    let uid = rustix::process::getuid().as_raw();
    for dir in [
        chan_shell::control_socket_fallback_dir_at(system_tmp),
        chan_shell::control_socket_fallback_dir_at(temp),
        temp.join(format!("chan-desktop-{uid}")),
        temp.join(format!("chan-devserver-{uid}")),
        system_tmp.join(format!("chan-desktop-{uid}")),
        system_tmp.join(format!("chan-devserver-{uid}")),
    ] {
        if existing_dir(&dir)?.is_some_and(|dir| parent.starts_with(dir)) {
            return Err(denied());
        }
    }
    let target = parent.join(name);
    let meta = target.symlink_metadata()?;
    // Do not follow a final symlink or accept an alias of a protected socket.
    if !meta.file_type().is_socket() || meta.nlink() != 1 {
        return Err(denied());
    }
    Ok(target)
}

const GREETING_TIMEOUT: Duration = Duration::from_secs(5);
const PING_INTERVAL: Duration = Duration::from_secs(20);
const CLIENT_IDLE: Duration = Duration::from_secs(65);
const WRITE_TIMEOUT: Duration = Duration::from_secs(30);
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

enum End {
    DialFailed,
    Close(u16, &'static str),
    PeerClose,
    Gone,
}

fn close(code: u16, reason: &'static str) -> Message {
    Message::Close(Some(CloseFrame {
        code,
        reason: reason.into(),
    }))
}

impl End {
    async fn finish(self, socket: &mut WebSocket) {
        let message = match self {
            Self::Close(code, reason) => close(code, reason),
            Self::DialFailed => close(CLOSE_CODE_DIAL_FAILED, "failed to connect to VNC server"),
            Self::PeerClose => return crate::routes::flush_client_close(socket).await,
            Self::Gone => return,
        };
        let _ = timeout(CLOSE_TIMEOUT, async {
            if socket.send(message).await.is_ok() {
                while let Some(Ok(msg)) = socket.recv().await {
                    if matches!(msg, Message::Close(_)) {
                        break;
                    }
                }
            }
        })
        .await;
    }
}

// RFB starts with a server ProtocolVersion. Never send client bytes to a
// service that did not speak first, even if it accepted the connection.
async fn greeting(stream: &mut (impl AsyncRead + Unpin)) -> Option<[u8; 12]> {
    let mut bytes = [0; 12];
    timeout(GREETING_TIMEOUT, stream.read_exact(&mut bytes))
        .await
        .ok()?
        .ok()?;
    (bytes.starts_with(b"RFB ")
        && bytes[4..7].iter().all(u8::is_ascii_digit)
        && bytes[7] == b'.'
        && bytes[8..11].iter().all(u8::is_ascii_digit)
        && bytes[11] == b'\n')
        .then_some(bytes)
}

async fn bridge<S>(
    socket: &mut WebSocket,
    state: &AppState,
    connect: impl std::future::Future<Output = std::io::Result<S>>,
) -> End
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let setup = async {
        let mut stream = match timeout(VNC_CONNECT_TIMEOUT, connect).await {
            Ok(Ok(stream)) => stream,
            Ok(Err(err)) => {
                tracing::debug!(kind = ?err.kind(), "VNC dial failed");
                return None;
            }
            Err(_) => {
                tracing::debug!("VNC dial timed out");
                return None;
            }
        };
        let Some(banner) = greeting(&mut stream).await else {
            tracing::debug!("VNC greeting missing or invalid");
            return None;
        };
        Some((stream, banner))
    };
    tokio::pin!(setup);
    let (stream, banner) = loop {
        tokio::select! {
            biased;
            result = &mut setup => match result {
                Some(pair) => break pair,
                None => return End::DialFailed,
            },
            incoming = socket.recv() => match incoming {
                Some(Ok(Message::Text(_))) => return End::Close(1003, "expected binary RFB frame"),
                Some(Ok(Message::Close(_))) => return End::PeerClose,
                None | Some(Err(_)) => return End::Gone,
                Some(Ok(_)) => {}
            }
        }
    };
    pump_stream(socket, stream, banner, state).await
}

async fn pump_stream<S>(
    socket: &mut WebSocket,
    stream: S,
    banner: [u8; 12],
    state: &AppState,
) -> End
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut reader, mut writer) = tokio::io::split(stream);
    let (mut sink, mut source) = socket.split();
    let output = async {
        let mut ping = tokio::time::interval(PING_INTERVAL);
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ping.tick().await;
        let mut buf = vec![0; RFB_READ_BUF_BYTES];
        let mut message = Message::Binary(Bytes::copy_from_slice(&banner));
        loop {
            if !matches!(timeout(WRITE_TIMEOUT, sink.send(message)).await, Ok(Ok(()))) {
                return End::Gone;
            }
            message = tokio::select! {
                biased;
                _ = ping.tick() => Message::Ping(Bytes::new()),
                read = reader.read(&mut buf) => match read {
                    Ok(0) => return End::Close(1000, "remote VNC server closed connection"),
                    Ok(n) => {
                        state.last_activity.store(now_unix_secs(), Ordering::Relaxed);
                        Message::Binary(Bytes::copy_from_slice(&buf[..n]))
                    }
                    Err(_) => return End::Close(1011, "VNC read error"),
                }
            };
        }
    };
    let input = async {
        loop {
            match timeout(CLIENT_IDLE, source.next()).await {
                Ok(Some(Ok(Message::Binary(data)))) => {
                    state
                        .last_activity
                        .store(now_unix_secs(), Ordering::Relaxed);
                    if !matches!(
                        timeout(WRITE_TIMEOUT, writer.write_all(&data)).await,
                        Ok(Ok(()))
                    ) {
                        return End::Close(1011, "VNC write error");
                    }
                }
                Ok(Some(Ok(Message::Text(_)))) => {
                    return End::Close(1003, "expected binary RFB frame")
                }
                Ok(Some(Ok(Message::Ping(_) | Message::Pong(_)))) => {}
                Ok(Some(Ok(Message::Close(_)))) => return End::PeerClose,
                Ok(None | Some(Err(_))) => return End::Gone,
                Err(_) => return End::Close(1001, "VNC client timed out"),
            }
        }
    };
    let end = tokio::select! {
        end = output => end,
        end = input => end,
    };
    let _ = timeout(CLOSE_TIMEOUT, writer.shutdown()).await;
    end
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;
    use tokio::sync::watch;
    use tokio_tungstenite::tungstenite::{Error as WsError, Message as ClientMessage};

    async fn spawn_vnc_server(
        state: Arc<AppState>,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let app = crate::terminal_router(state);
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (addr, handle)
    }

    #[tokio::test]
    async fn tcp_bridge_forwards_binary_rfb_bytes_both_ways() {
        let upstream = TcpListener::bind("127.0.0.1:0").await.expect("bind rfb");
        let upstream_port = upstream.local_addr().expect("addr").port();
        let rfb_task = tokio::spawn(async move {
            let (mut stream, _) = upstream.accept().await.expect("accept");
            stream.write_all(b"RFB 003.008\n").await.expect("write");
            let mut reply = [0u8; 12];
            stream.read_exact(&mut reply).await.expect("read");
            assert_eq!(&reply, b"RFB 003.008\n");
            stream.write_all(b"\x01\x01").await.expect("write sec");
        });

        let state = crate::state::test_support::make_test_state(false);
        let (addr, server) = spawn_vnc_server(state).await;
        let url = format!("ws://{addr}/api/vnc/ws?host=127.0.0.1&port={upstream_port}&w=win-1");
        let (mut ws, _) = tokio_tungstenite::connect_async(url)
            .await
            .expect("ws connect");

        let first = ws.next().await.expect("greeting").expect("frame");
        assert_eq!(
            first,
            ClientMessage::Binary(b"RFB 003.008\n".to_vec().into())
        );
        ws.send(ClientMessage::Binary(b"RFB 003.008\n".to_vec().into()))
            .await
            .expect("send reply");
        let sec = ws.next().await.expect("sec").expect("frame");
        assert_eq!(sec, ClientMessage::Binary(b"\x01\x01".to_vec().into()));

        // Upstream closes cleanly -> bridge sends normal close frame.
        let close = ws.next().await.expect("close").expect("frame");
        assert!(
            matches!(close, ClientMessage::Close(Some(frame)) if u16::from(frame.code) == 1000)
        );
        rfb_task.await.expect("rfb task");
        server.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_bridge_forwards_binary_rfb_bytes() {
        let dir = tempfile::tempdir().expect("tempdir");
        let sock_path = dir.path().join("qemu.sock");
        let upstream = tokio::net::UnixListener::bind(&sock_path).expect("bind unix");
        let rfb_task = tokio::spawn(async move {
            let (mut stream, _) = upstream.accept().await.expect("accept unix");
            stream.write_all(b"RFB 003.008\n").await.expect("write");
            let mut reply = [0u8; 4];
            stream.read_exact(&mut reply).await.expect("read");
            assert_eq!(&reply, b"ping");
        });

        let state = crate::state::test_support::make_test_state(false);
        let (addr, server) = spawn_vnc_server(state).await;
        let encoded = url::form_urlencoded::byte_serialize(sock_path.to_str().unwrap().as_bytes())
            .collect::<String>();
        let url = format!("ws://{addr}/api/vnc/ws?unix={encoded}&w=win-1");
        let (mut ws, _) = tokio_tungstenite::connect_async(url)
            .await
            .expect("ws connect");

        let first = ws.next().await.expect("greeting").expect("frame");
        assert_eq!(
            first,
            ClientMessage::Binary(b"RFB 003.008\n".to_vec().into())
        );
        ws.send(ClientMessage::Binary(b"ping".to_vec().into()))
            .await
            .expect("send");
        rfb_task.await.expect("unix rfb task");
        server.abort();
    }

    #[tokio::test]
    async fn dial_failure_closes_ws_with_reason() {
        // Bind and immediately drop a loopback port to get a closed port.
        let closed_port = {
            let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
            listener.local_addr().expect("addr").port()
        };
        let state = crate::state::test_support::make_test_state(false);
        let (addr, server) = spawn_vnc_server(state).await;
        let url = format!("ws://{addr}/api/vnc/ws?host=127.0.0.1&port={closed_port}");
        let (mut ws, _) = tokio_tungstenite::connect_async(url)
            .await
            .expect("ws upgrade");
        let close = ws.next().await.expect("close").expect("frame");
        match close {
            ClientMessage::Close(Some(frame)) => {
                assert_eq!(u16::from(frame.code), CLOSE_CODE_DIAL_FAILED);
                assert!(
                    frame.reason.contains("failed to connect"),
                    "unexpected reason: {:?}",
                    frame.reason
                );
            }
            other => panic!("expected dial-failure close frame, got {other:?}"),
        }
        server.abort();
    }

    #[tokio::test]
    async fn rejects_malformed_queries_and_permit_exhaustion() {
        let state = crate::state::test_support::make_test_state(false);
        let (addr, server) = spawn_vnc_server(Arc::clone(&state)).await;
        for query in [
            "",
            "?host=127.0.0.1&port=0",
            "?host=user:pass@127.0.0.1&port=5900",
            "?host=127.0.0.1&unix=/tmp/a.sock",
            "?unix=relative.sock",
        ] {
            let err = tokio_tungstenite::connect_async(format!("ws://{addr}/api/vnc/ws{query}"))
                .await
                .expect_err("expected HTTP rejection");
            match err {
                WsError::Http(resp) => {
                    assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "query={query}");
                }
                other => panic!("expected HTTP 400 for query={query}, got {other:?}"),
            }
        }

        // Exhaust permits and verify 503.
        let held = state
            .vnc_permits
            .acquire_many(MAX_VNC_CONNECTIONS_PER_TENANT as u32)
            .await
            .expect("permits");
        let err = tokio_tungstenite::connect_async(format!(
            "ws://{addr}/api/vnc/ws?host=127.0.0.1&port=5900"
        ))
        .await
        .expect_err("expected HTTP 503 rejection");
        match err {
            WsError::Http(resp) => assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE),
            other => panic!("expected HTTP 503, got {other:?}"),
        }
        drop(held);
        server.abort();
    }

    type Client = tokio_tungstenite::WebSocketStream<TcpStream>;

    struct Bridge {
        state: Arc<AppState>,
        stop: watch::Sender<bool>,
        client: Client,
        upstream: TcpStream,
        server: tokio::task::JoinHandle<()>,
    }

    impl Drop for Bridge {
        fn drop(&mut self) {
            self.server.abort();
        }
    }

    impl Bridge {
        async fn open() -> Self {
            let mut state = crate::state::test_support::make_test_state(false);
            let (stop, shutdown) = watch::channel(false);
            Arc::get_mut(&mut state).unwrap().shutdown_rx = shutdown;
            let (addr, server) = spawn_vnc_server(Arc::clone(&state)).await;
            let listener = tokio::net::TcpSocket::new_v4().unwrap();
            listener.set_recv_buffer_size(4096).unwrap();
            listener.bind("127.0.0.1:0".parse().unwrap()).unwrap();
            let port = listener.local_addr().unwrap().port();
            let listener = listener.listen(1).unwrap();
            let socket = tokio::net::TcpSocket::new_v4().unwrap();
            socket.set_recv_buffer_size(4096).unwrap();
            let url = format!("ws://{addr}/api/vnc/ws?host=127.0.0.1&port={port}&w=win-1&h=holder");
            let (client, _) =
                tokio_tungstenite::client_async(url, socket.connect(addr).await.unwrap())
                    .await
                    .unwrap();
            let (upstream, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
                .await
                .unwrap()
                .unwrap();
            Self {
                state,
                stop,
                client,
                upstream,
                server,
            }
        }

        async fn greet(&mut self) {
            let greeting = b"RFB 003.008\n";
            self.upstream.write_all(greeting).await.unwrap();
            assert_eq!(
                self.client.next().await.unwrap().unwrap(),
                ClientMessage::Binary(Bytes::from_static(greeting))
            );
        }

        async fn expect_close(&mut self, code: u16) {
            let msg = tokio::time::timeout(Duration::from_secs(1), self.client.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            let ClientMessage::Close(Some(frame)) = msg else {
                panic!("expected close, got {msg:?}")
            };
            assert_eq!(u16::from(frame.code), code);
            assert!(!frame.reason.contains("127.0.0.1"));
        }

        async fn terminate(&self, detach: bool) {
            let permits = &self.state.vnc_permits;
            assert_eq!(
                permits.available_permits(),
                MAX_VNC_CONNECTIONS_PER_TENANT - 1
            );
            if detach {
                let sessions = &self.state.client_sessions.registry;
                let id = sessions
                    .list()
                    .into_iter()
                    .find(|s| s.holder == "holder")
                    .unwrap()
                    .id;
                sessions.detach(&id).unwrap();
            } else {
                self.stop.send(true).unwrap();
            }
            let _all = tokio::time::timeout(
                Duration::from_secs(1),
                permits.acquire_many(MAX_VNC_CONNECTIONS_PER_TENANT as u32),
            )
            .await
            .expect("stalled bridge retained its permit")
            .unwrap();
        }
    }

    #[tokio::test(start_paused = true)]
    async fn greeting_requires_two_decimal_triplets_and_a_newline_within_five_seconds() {
        for bad in [
            b"RFB 0a3.008\n",
            b"RFB 003.00A\n",
            b"RFB 003.008 ",
            b"ABC 003.008\n",
        ] {
            assert!(greeting(&mut &bad[..]).await.is_none());
        }
        let (mut client, _peer) = tokio::io::duplex(12);
        let start = tokio::time::Instant::now();
        assert!(greeting(&mut client).await.is_none());
        assert!((Duration::from_secs(5)..Duration::from_millis(5010)).contains(&start.elapsed()));
    }

    #[cfg(unix)]
    #[test]
    fn unix_socket_allows_vm_sockets_but_reserves_chan_endpoints() {
        use std::os::unix::fs::symlink;
        use std::os::unix::net::UnixListener;

        let root = tempfile::tempdir().unwrap();
        let runtime = root.path().join("run");
        let temp = root.path().join("custom");
        let system_tmp = root.path().join("tmp");
        let check = |path: &Path| checked_socket_path_in(path, Some(&runtime), &temp, &system_tmp);
        let bind = |path: &Path| {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            UnixListener::bind(path).unwrap()
        };
        for rel in [
            "qemu.sock",
            "libvirt/vm.sock",
            "chan-devserver-vm/qemu.sock",
        ] {
            let path = runtime.join(rel);
            let _listener = bind(&path);
            assert_eq!(check(&path).unwrap(), path.canonicalize().unwrap());
        }
        for rel in [
            "chan-control-123.sock",
            "chan-mcp-123.sock",
            "chan-pty-0123456789abcdef.sock",
            "chan-desktop.sock",
            "chan-devserver/abc.sock",
            "chan-devserver/nested/abc.sock",
        ] {
            let path = runtime.join(rel);
            let _listener = bind(&path);
            assert_eq!(
                check(&path).unwrap_err().kind(),
                std::io::ErrorKind::PermissionDenied,
                "{rel}"
            );
        }
        let alias = root.path().join("alias");
        symlink(runtime.join("chan-devserver"), &alias).unwrap();
        assert_eq!(
            check(&alias.join("abc.sock")).unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );

        let uid = rustix::process::getuid().as_raw();
        for dir in [
            chan_shell::control_socket_fallback_dir_at(&system_tmp),
            chan_shell::control_socket_fallback_dir_at(&temp),
            system_tmp.join(format!("chan-desktop-{uid}")),
            system_tmp.join(format!("chan-devserver-{uid}")),
            temp.join(format!("chan-desktop-{uid}")),
            temp.join(format!("chan-devserver-{uid}")),
        ] {
            for name in ["any.sock", "chan-pty-1.sock"] {
                let path = dir.join(name);
                let _listener = bind(&path);
                let err = checked_socket_path_in(&path, None, &temp, &system_tmp).unwrap_err();
                assert_eq!(err.kind(), std::io::ErrorKind::PermissionDenied, "{path:?}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn unix_socket_checks_resolved_parent_file_type_and_exact_bytes() {
        use std::os::unix::fs::symlink;
        use std::os::unix::net::UnixListener;

        let public = tempfile::tempdir().unwrap();
        let path = public.path().join("vm.sock ");
        let _listener = UnixListener::bind(&path).unwrap();
        let query = VncWsQuery {
            unix: Some(path.to_str().unwrap().into()),
            ..Default::default()
        };
        assert_eq!(
            parse_query_target(&query).unwrap().display_label(),
            path.to_str().unwrap()
        );
        assert_eq!(
            checked_socket_path(&path).unwrap(),
            path.canonicalize().unwrap()
        );
        let regular = tempfile::NamedTempFile::new_in(public.path()).unwrap();
        assert!(checked_socket_path(regular.path()).is_err());
        let link = public.path().join("link");
        symlink(&path, &link).unwrap();
        assert!(checked_socket_path(&link).is_err());
        let alias = public.path().join("alias");
        std::fs::hard_link(&path, &alias).unwrap();
        assert!(checked_socket_path(&alias).is_err());
        assert!(checked_socket_path(&path).is_err());
    }

    #[tokio::test]
    async fn ping_keeps_a_quiet_client_alive_and_silence_releases_its_slot() {
        let mut b = Bridge::open().await;
        b.greet().await;
        for _ in 0..4 {
            tokio::time::pause();
            tokio::time::advance(PING_INTERVAL).await;
            tokio::time::resume();
            let msg = timeout(Duration::from_secs(1), b.client.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(matches!(msg, ClientMessage::Ping(_)));
            // Wait for the server to consume the automatic Pong before
            // advancing the virtual clock. A local flush alone cannot prove it.
            b.client
                .send(ClientMessage::Ping(Bytes::from_static(b"seen")))
                .await
                .unwrap();
            let reply = timeout(Duration::from_secs(1), b.client.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(reply, ClientMessage::Pong(Bytes::from_static(b"seen")));
        }
        tokio::time::pause();
        tokio::time::advance(CLIENT_IDLE + Duration::from_secs(1)).await;
        tokio::time::resume();
        timeout(Duration::from_secs(1), async {
            while let Some(Ok(msg)) = b.client.next().await {
                match msg {
                    ClientMessage::Ping(_) => continue,
                    ClientMessage::Close(Some(frame)) => {
                        assert_eq!(u16::from(frame.code), 1001);
                        return;
                    }
                    other => panic!("unexpected {other:?}"),
                }
            }
            panic!("missing idle close");
        })
        .await
        .unwrap();
        b.client.flush().await.unwrap();
        let _all = timeout(
            Duration::from_secs(1),
            b.state
                .vnc_permits
                .acquire_many(MAX_VNC_CONNECTIONS_PER_TENANT as u32),
        )
        .await
        .unwrap()
        .unwrap();
    }

    #[tokio::test]
    async fn rejects_bad_server_greeting_without_forwarding_client_data() {
        let mut b = Bridge::open().await;
        b.client
            .send(ClientMessage::Binary(Bytes::from_static(b"early")))
            .await
            .unwrap();
        b.upstream.write_all(b"RFB 003x008\n").await.unwrap();
        b.expect_close(CLOSE_CODE_DIAL_FAILED).await;
        let mut buf = [0; 8];
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), b.upstream.read(&mut buf))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    }

    #[tokio::test]
    async fn rejects_text_while_waiting_for_server_greeting() {
        let mut b = Bridge::open().await;
        b.client
            .send(ClientMessage::Text("text".into()))
            .await
            .unwrap();
        b.expect_close(1003).await;
    }

    #[tokio::test]
    async fn shutdown_and_detach_interrupt_a_stalled_upstream_writer() {
        for detach in [false, true] {
            let mut b = Bridge::open().await;
            b.greet().await;
            // Stop reading upstream. A frame larger than both socket buffers
            // keeps write_all pending. The opposite direction must still run.
            b.client
                .send(ClientMessage::Binary(vec![0; 12 * 1024 * 1024].into()))
                .await
                .unwrap();
            let mut byte = [0];
            assert_eq!(
                timeout(Duration::from_secs(5), b.upstream.peek(&mut byte))
                    .await
                    .unwrap()
                    .unwrap(),
                1
            );
            b.upstream.write_all(b"ok").await.unwrap();
            let msg = tokio::time::timeout(Duration::from_secs(1), b.client.next())
                .await
                .expect("framebuffer blocked by input")
                .unwrap()
                .unwrap();
            assert_eq!(msg, ClientMessage::Binary(Bytes::from_static(b"ok")));
            b.terminate(detach).await;
        }
    }

    #[tokio::test]
    async fn shutdown_and_detach_interrupt_a_stalled_ws_reader() {
        for detach in [false, true] {
            let mut b = Bridge::open().await;
            b.greet().await;
            // The client stops reading. Fill the pipeline until even the
            // upstream producer sees backpressure, then prove input is live.
            let frame = vec![1; 64 * 1024];
            b.upstream.write_all(&frame).await.unwrap();
            assert_eq!(
                timeout(Duration::from_secs(5), b.client.get_ref().peek(&mut [0]))
                    .await
                    .unwrap()
                    .unwrap(),
                1
            );
            let flood = async {
                for _ in 0..1024 {
                    b.upstream.write_all(&frame).await.unwrap();
                }
            };
            assert!(tokio::time::timeout(Duration::from_millis(200), flood)
                .await
                .is_err());
            b.client
                .send(ClientMessage::Binary(Bytes::from_static(b"x")))
                .await
                .unwrap();
            let mut input = [0];
            tokio::time::timeout(Duration::from_secs(1), b.upstream.read_exact(&mut input))
                .await
                .expect("input blocked by framebuffer")
                .unwrap();
            assert_eq!(input, *b"x");
            b.terminate(detach).await;
        }
    }

    #[tokio::test]
    async fn client_session_detach_closes_active_vnc_socket() {
        let upstream = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let upstream_port = upstream.local_addr().expect("addr").port();
        let _accept = tokio::spawn(async move {
            let (_stream, _) = upstream.accept().await.expect("accept");
            tokio::time::sleep(Duration::from_secs(30)).await;
        });

        let state = crate::state::test_support::make_test_state(false);
        let (addr, server) = spawn_vnc_server(Arc::clone(&state)).await;
        let url = format!(
            "ws://{addr}/api/vnc/ws?host=127.0.0.1&port={upstream_port}&w=win-1&h=vnc-holder"
        );
        let (mut ws, _) = tokio_tungstenite::connect_async(url)
            .await
            .expect("ws connect");

        // Wait until the client session is registered, then detach it.
        let mut client_id = None;
        for _ in 0..50 {
            if let Some(info) = state
                .client_sessions
                .registry
                .list()
                .into_iter()
                .find(|entry| entry.holder == "vnc-holder")
            {
                client_id = Some(info.id);
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let id = client_id.expect("vnc client session registered");
        state
            .client_sessions
            .registry
            .detach(&id)
            .expect("detach client");

        // Server drops the active bridge when detached.
        let next = tokio::time::timeout(Duration::from_secs(2), ws.next())
            .await
            .expect("closed promptly after detach");
        assert!(
            matches!(
                next,
                None | Some(Ok(ClientMessage::Close(_))) | Some(Err(_))
            ),
            "expected close after detach, got {next:?}"
        );
        server.abort();
    }
}

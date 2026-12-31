//! Raw RFB WebSocket bridge (`GET /api/vnc/ws`) for VNC client tabs.
//!
//! Bridges binary WebSocket frames to a TCP endpoint (`?host=...&port=...`) or,
//! on Unix hosts, a Unix domain socket (`?unix=...`, for QEMU `-vnc unix:...`).
//! Runs inside `chan-server` so local, SSH-tunneled, and gateway-tunneled
//! windows need no external websockify process.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chan_shell::{validate_vnc_unix_path, VncTarget, DEFAULT_VNC_PORT};
use serde::Deserialize;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{watch, OwnedSemaphorePermit};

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

/// RFC 6455 limits WebSocket close reason payloads to 123 UTF-8 bytes.
const MAX_CLOSE_REASON_BYTES: usize = 120;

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
            let trimmed = path.trim();
            validate_vnc_unix_path(trimmed).map_err(|msg| (StatusCode::BAD_REQUEST, msg))?;
            #[cfg(not(unix))]
            {
                Err((
                    StatusCode::NOT_IMPLEMENTED,
                    "Unix domain socket VNC targets are only supported on Unix hosts".into(),
                ))
            }
            #[cfg(unix)]
            {
                Ok(VncTarget::Unix {
                    path: trimmed.to_owned(),
                })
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
    let mut shutdown_rx = state.shutdown_rx.clone();
    if *shutdown_rx.borrow() {
        send_close(&mut socket, 1001, "server shutting down").await;
        return;
    }

    match target {
        VncTarget::Tcp { host, port } => {
            let label = VncTarget::Tcp {
                host: host.clone(),
                port,
            }
            .display_label();
            let stream = match dial_tcp(&mut socket, &mut shutdown_rx, &host, port, &label).await {
                Some(stream) => stream,
                None => return,
            };
            pump_stream(socket, stream, &state, &mut shutdown_rx).await;
        }
        #[cfg(unix)]
        VncTarget::Unix { path } => {
            let stream = match dial_unix(&mut socket, &mut shutdown_rx, &path).await {
                Some(stream) => stream,
                None => return,
            };
            pump_stream(socket, stream, &state, &mut shutdown_rx).await;
        }
        #[cfg(not(unix))]
        VncTarget::Unix { .. } => {
            send_close(
                &mut socket,
                CLOSE_CODE_DIAL_FAILED,
                "Unix domain socket VNC targets are only supported on Unix hosts",
            )
            .await;
        }
    }
}

async fn dial_tcp(
    socket: &mut WebSocket,
    shutdown_rx: &mut watch::Receiver<bool>,
    host: &str,
    port: u16,
    label: &str,
) -> Option<TcpStream> {
    let connect = tokio::time::timeout(VNC_CONNECT_TIMEOUT, TcpStream::connect((host, port)));
    tokio::pin!(connect);
    let stream = loop {
        tokio::select! {
            biased;
            res = &mut connect => {
                match res {
                    Ok(Ok(stream)) => {
                        let _ = stream.set_nodelay(true);
                        break stream;
                    }
                    Ok(Err(error)) => {
                        send_close(
                            socket,
                            CLOSE_CODE_DIAL_FAILED,
                            &format!("failed to connect to {label}: {error}"),
                        )
                        .await;
                        return None;
                    }
                    Err(_) => {
                        send_close(
                            socket,
                            CLOSE_CODE_DIAL_FAILED,
                            &format!("timed out connecting to {label}"),
                        )
                        .await;
                        return None;
                    }
                }
            }
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    send_close(socket, 1001, "server shutting down").await;
                    return None;
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Close(_))) => {
                        crate::routes::flush_client_close(socket).await;
                        return None;
                    }
                    None | Some(Err(_)) => return None,
                    Some(Ok(_)) => {}
                }
            }
        }
    };
    Some(stream)
}

#[cfg(unix)]
async fn dial_unix(
    socket: &mut WebSocket,
    shutdown_rx: &mut watch::Receiver<bool>,
    path: &str,
) -> Option<tokio::net::UnixStream> {
    let connect = tokio::time::timeout(VNC_CONNECT_TIMEOUT, tokio::net::UnixStream::connect(path));
    tokio::pin!(connect);
    let stream = loop {
        tokio::select! {
            biased;
            res = &mut connect => {
                match res {
                    Ok(Ok(stream)) => break stream,
                    Ok(Err(error)) => {
                        send_close(
                            socket,
                            CLOSE_CODE_DIAL_FAILED,
                            &format!("failed to connect to {path}: {error}"),
                        )
                        .await;
                        return None;
                    }
                    Err(_) => {
                        send_close(
                            socket,
                            CLOSE_CODE_DIAL_FAILED,
                            &format!("timed out connecting to {path}"),
                        )
                        .await;
                        return None;
                    }
                }
            }
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    send_close(socket, 1001, "server shutting down").await;
                    return None;
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Close(_))) => {
                        crate::routes::flush_client_close(socket).await;
                        return None;
                    }
                    None | Some(Err(_)) => return None,
                    Some(Ok(_)) => {}
                }
            }
        }
    };
    Some(stream)
}

async fn pump_stream<S>(
    mut socket: WebSocket,
    stream: S,
    state: &AppState,
    shutdown_rx: &mut watch::Receiver<bool>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let (mut reader, mut writer) = tokio::io::split(stream);
    let mut buf = vec![0u8; RFB_READ_BUF_BYTES];

    loop {
        tokio::select! {
            read = reader.read(&mut buf) => {
                match read {
                    Ok(0) => {
                        send_close(&mut socket, 1000, "remote VNC server closed connection").await;
                        break;
                    }
                    Ok(n) => {
                        state.last_activity.store(now_unix_secs(), Ordering::Relaxed);
                        if socket
                            .send(Message::Binary(Bytes::copy_from_slice(&buf[..n])))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Err(error) => {
                        send_close(&mut socket, 1011, &format!("VNC read error: {error}")).await;
                        break;
                    }
                }
            }
            incoming = socket.recv() => {
                match incoming {
                    Some(Ok(Message::Binary(data))) => {
                        state.last_activity.store(now_unix_secs(), Ordering::Relaxed);
                        if writer.write_all(&data).await.is_err() {
                            send_close(&mut socket, 1011, "VNC write error").await;
                            break;
                        }
                    }
                    Some(Ok(Message::Text(_))) => {
                        send_close(&mut socket, 1003, "expected binary RFB frame").await;
                        break;
                    }
                    Some(Ok(Message::Ping(_))) | Some(Ok(Message::Pong(_))) => {
                        state.last_activity.store(now_unix_secs(), Ordering::Relaxed);
                    }
                    Some(Ok(Message::Close(_))) => {
                        crate::routes::flush_client_close(&mut socket).await;
                        break;
                    }
                    None | Some(Err(_)) => break,
                }
            }
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    send_close(&mut socket, 1001, "server shutting down").await;
                    break;
                }
            }
        }
    }
    let _ = writer.shutdown().await;
}

async fn send_close(socket: &mut WebSocket, code: u16, reason: &str) {
    let reason = truncate_close_reason(reason);
    let _ = socket
        .send(Message::Close(Some(CloseFrame {
            code,
            reason: reason.into(),
        })))
        .await;
    // Complete the RFC 6455 closing handshake (bounded) so dropping the
    // socket never races ahead of the peer reading our Close frame.
    let _ = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(Ok(msg)) = socket.recv().await {
            if matches!(msg, Message::Close(_)) {
                break;
            }
        }
    })
    .await;
}

fn truncate_close_reason(reason: &str) -> &str {
    if reason.len() <= MAX_CLOSE_REASON_BYTES {
        return reason;
    }
    let mut end = MAX_CLOSE_REASON_BYTES;
    while end > 0 && !reason.is_char_boundary(end) {
        end -= 1;
    }
    &reason[..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::{SinkExt, StreamExt};
    use tokio::net::TcpListener;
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

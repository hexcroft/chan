//! Connected-devserver window feed (`/api/library/windows/watch`) for mobile.
//!
//! Streams window and tmux updates from a connected gateway devserver and
//! measures round-trip reply times and missed pings through
//! [`ConnectionReading`](chan_server::connection_reading::ConnectionReading), feeding
//! the launcher's connection face and link health sparkline.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chan_server::connection_reading::{self, Clock, ConnectionReading, ProbePace, SystemClock};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::devserver::{ConnectionRows, DevserverConn};
use crate::state::DevserverWindowSnapshot;
use crate::AppState;

type GatewayWs =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

const FEED_PING_INTERVAL: Duration = Duration::from_secs(30);
const FEED_MAX_MISSED: u32 = 2;
const FEED_UNREACHABLE_AFTER: u32 = 2;
const RECONNECT_BACKOFF: Duration = Duration::from_secs(2);
const RECONNECT_BACKOFF_MAX: Duration = Duration::from_secs(30);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const WARN_EVERY: Duration = Duration::from_secs(5 * 60);
const FEED_PING_FRAME: &str = r#"{"type":"ping"}"#;

fn next_reconnect_backoff(current: Duration) -> Duration {
    current.saturating_mul(2).min(RECONNECT_BACKOFF_MAX)
}

#[derive(serde::Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum FeedServerFrame {
    Pong,
}

fn is_feed_pong(text: &str) -> bool {
    text.len() <= 64
        && matches!(
            serde_json::from_str::<FeedServerFrame>(text),
            Ok(FeedServerFrame::Pong)
        )
}

#[derive(serde::Deserialize)]
struct WindowFeedFrame {
    windows: Vec<serde_json::Value>,
    #[serde(default)]
    tmux_connections: Vec<chan_server::TmuxConnectionRecord>,
}

fn decode_window_frame(
    devserver_id: &str,
    text: &str,
    seen: &mut ConnectionRows,
) -> Option<(
    Vec<chan_server::WindowRecord>,
    Vec<chan_server::TmuxConnectionRecord>,
)> {
    match serde_json::from_str::<WindowFeedFrame>(text) {
        Ok(frame) => Some((
            crate::devserver::decode_window_rows(devserver_id, "watch frame", frame.windows, seen),
            frame.tmux_connections,
        )),
        Err(error) => {
            tracing::warn!(
                devserver = %devserver_id,
                %error,
                "unreadable devserver window frame is skipped; the view keeps its last snapshot"
            );
            None
        }
    }
}

fn gateway_ws_origin(conn: &DevserverConn) -> Result<&str, String> {
    conn.gateway
        .as_ref()
        .map(|gateway| gateway.proxy_origin.as_str())
        .ok_or_else(|| "not a gateway connection".to_string())
}

async fn gateway_ws_request(
    conn: &DevserverConn,
    path: &str,
) -> Result<
    (
        tokio_tungstenite::tungstenite::handshake::client::Request,
        String,
    ),
    String,
> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    let url = crate::devserver::gateway_ws_url(conn, path)?;
    let mut request = url
        .into_client_request()
        .map_err(|e| format!("bad gateway watch url: {e}"))?;
    let cookie_header = crate::devserver::gateway_cookie_header(conn).await?;
    request.headers_mut().insert(
        "Cookie",
        cookie_header
            .clone()
            .parse()
            .map_err(|e| format!("bad gateway cookie header: {e}"))?,
    );
    request.headers_mut().insert(
        "Origin",
        gateway_ws_origin(conn)?
            .parse()
            .map_err(|e| format!("bad gateway origin header: {e}"))?,
    );
    Ok((request, cookie_header))
}

fn ws_http_status(e: &tokio_tungstenite::tungstenite::Error) -> Option<u16> {
    match e {
        tokio_tungstenite::tungstenite::Error::Http(resp) => Some(resp.status().as_u16()),
        _ => None,
    }
}

async fn ws_connect(
    request: tokio_tungstenite::tungstenite::handshake::client::Request,
) -> Result<GatewayWs, tokio_tungstenite::tungstenite::Error> {
    tokio::time::timeout(CONNECT_TIMEOUT, ws_connect_inner(request))
        .await
        .map_err(|_| {
            tokio_tungstenite::tungstenite::Error::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "devserver window feed connection timed out",
            ))
        })?
}

async fn ws_connect_inner(
    request: tokio_tungstenite::tungstenite::handshake::client::Request,
) -> Result<GatewayWs, tokio_tungstenite::tungstenite::Error> {
    let connector = crate::devserver::ws_connector()
        .map_err(|e| tokio_tungstenite::tungstenite::Error::Io(std::io::Error::other(e)))?;
    let override_proxy = {
        #[cfg(test)]
        {
            crate::devserver::current_test_http_proxy()
        }
        #[cfg(not(test))]
        {
            None
        }
    };
    let route = crate::wireguard::ws_route(request.uri(), override_proxy.as_ref())
        .map_err(|e| tokio_tungstenite::tungstenite::Error::Io(std::io::Error::other(e)))?;
    match route {
        None => {
            tokio_tungstenite::connect_async_tls_with_config(request, None, false, Some(connector))
                .await
                .map(|(ws, _)| ws)
        }
        Some(route) => {
            let stream = crate::wireguard::connect_through(route)
                .await
                .map_err(tokio_tungstenite::tungstenite::Error::Io)?;
            tokio_tungstenite::client_async_tls_with_config(request, stream, None, Some(connector))
                .await
                .map(|(ws, _)| ws)
        }
    }
}

async fn connect_gateway_ws(conn: &DevserverConn, path: &str) -> Result<GatewayWs, String> {
    let (request, cookie_header) = gateway_ws_request(conn, path).await?;
    match ws_connect(request).await {
        Ok(ws) => Ok(ws),
        Err(e) if ws_http_status(&e) == Some(401) => {
            crate::devserver::refresh_gateway_session_if_current(conn, &cookie_header).await?;
            let (request, _) = gateway_ws_request(conn, path).await?;
            ws_connect(request)
                .await
                .map_err(|e| format!("connect gateway watch after refresh: {e}"))
        }
        Err(e) if ws_http_status(&e) == Some(404) => {
            // A gateway proxy rejects an expired gate cookie with 404 across
            // `/api/library/*`, while a stub server without `/watch` still
            // answers `/api/library/windows` with the current cookie. Probe
            // windows so only an expired cookie re-mints a session and
            // `/api/library/workspaces` poll counters stay untouched.
            crate::devserver::fetch_library_windows("", conn).await?;
            if crate::devserver::cached_gateway_cookie_header(conn).as_deref()
                != Some(cookie_header.as_str())
            {
                let (request, _) = gateway_ws_request(conn, path).await?;
                ws_connect(request)
                    .await
                    .map_err(|e| format!("connect gateway watch after refresh: {e}"))
            } else {
                Err(format!("connect gateway watch: {e}"))
            }
        }
        Err(e) => Err(format!("connect gateway watch: {e}")),
    }
}

struct FeedProbe<'a> {
    snapshot: &'a Mutex<DevserverWindowSnapshot>,
    clock: &'a dyn Clock,
    pace: watch::Receiver<ProbePace>,
    pace_closed: bool,
    on_face: &'a mut (dyn FnMut() + Send),
    last_ping: tokio::time::Instant,
    focused: bool,
    nudges: u64,
    tick_at: Option<tokio::time::Instant>,
}

impl<'a> FeedProbe<'a> {
    fn new(
        snapshot: &'a Mutex<DevserverWindowSnapshot>,
        clock: &'a dyn Clock,
        pace: watch::Receiver<ProbePace>,
        on_face: &'a mut (dyn FnMut() + Send),
    ) -> Self {
        Self {
            snapshot,
            clock,
            pace,
            pace_closed: false,
            on_face,
            last_ping: tokio::time::Instant::now(),
            focused: false,
            nudges: 0,
            tick_at: None,
        }
    }

    fn record(
        &mut self,
        event: impl FnOnce(&mut ConnectionReading, connection_reading::Stamp) -> bool,
    ) {
        let (changed, waits) = {
            let mut snapshot = self.snapshot.lock().unwrap();
            let now = self.clock.now();
            let changed = event(&mut snapshot.health, now);
            (changed, snapshot.health.waits())
        };
        self.tick_at = match (waits, self.tick_at) {
            (false, _) => None,
            (true, None) => Some(tokio::time::Instant::now() + connection_reading::WAKE_TICK),
            (true, kept) => kept,
        };
        if changed {
            (self.on_face)();
        }
    }

    fn opened(&mut self) {
        self.snapshot.lock().unwrap().feed_open = true;
        self.record(ConnectionReading::opened);
        let pace = *self.pace.borrow_and_update();
        self.focused = pace.focused;
        self.nudges = pace.nudges;
    }

    async fn ping<S>(&mut self, ws: &mut S)
    where
        S: futures::Sink<
                tokio_tungstenite::tungstenite::Message,
                Error = tokio_tungstenite::tungstenite::Error,
            > + Unpin,
    {
        use futures::SinkExt;
        self.record(ConnectionReading::ping_sent);
        self.last_ping = tokio::time::Instant::now();
        if let Err(error) = ws
            .send(tokio_tungstenite::tungstenite::Message::text(
                FEED_PING_FRAME,
            ))
            .await
        {
            tracing::debug!(%error, "devserver window feed ping not sent");
        }
    }

    fn pong(&mut self) {
        self.record(ConnectionReading::pong);
    }

    fn set_arrived(&mut self) {
        self.record(ConnectionReading::set_arrived);
    }

    fn tick(&mut self) {
        self.tick_at = None;
        self.record(ConnectionReading::tick);
    }

    fn lost(&mut self) {
        self.snapshot.lock().unwrap().feed_open = false;
        self.record(ConnectionReading::lost);
    }

    fn answered(&self) -> bool {
        self.snapshot.lock().unwrap().health.socket_answered()
    }

    fn next_ping(&self) -> Option<tokio::time::Instant> {
        self.answered()
            .then(|| self.last_ping + connection_reading::cadence(self.focused))
    }

    fn paced(&mut self, pace: ProbePace) -> bool {
        self.focused = pace.focused;
        let nudged = pace.nudges != self.nudges;
        self.nudges = pace.nudges;
        nudged && self.answered()
    }
}

async fn pace_change(probe: &mut FeedProbe<'_>) -> Option<ProbePace> {
    if probe.pace_closed {
        std::future::pending().await
    } else {
        match probe.pace.changed().await {
            Ok(()) => Some(*probe.pace.borrow_and_update()),
            Err(_) => None,
        }
    }
}

async fn sleep_until_some(at: Option<tokio::time::Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

async fn feed_pump<S>(
    ws: &mut S,
    ping_interval: Duration,
    max_missed: u32,
    probe: &mut FeedProbe<'_>,
    mut on_text: impl FnMut(&str),
) -> Result<(), String>
where
    S: futures::Stream<
            Item = Result<
                tokio_tungstenite::tungstenite::Message,
                tokio_tungstenite::tungstenite::Error,
            >,
        > + futures::Sink<
            tokio_tungstenite::tungstenite::Message,
            Error = tokio_tungstenite::tungstenite::Error,
        > + Unpin,
{
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    probe.opened();
    probe.ping(ws).await;
    let result = async {
        let mut missed = 0u32;
        let mut idle_at = tokio::time::Instant::now() + ping_interval;
        loop {
            let ping_at = probe.next_ping();
            let tick_at = probe.tick_at;
            tokio::select! {
                message = ws.next() => {
                    let Some(message) = message else { break };
                    let message = message.map_err(|e| format!("watch stream: {e}"))?;
                    if let Message::Text(text) = &message {
                        if is_feed_pong(text) {
                            probe.pong();
                            continue;
                        }
                        probe.set_arrived();
                    }
                    missed = 0;
                    idle_at = tokio::time::Instant::now() + ping_interval;
                    match message {
                        Message::Text(text) => on_text(&text),
                        Message::Close(_) => break,
                        _ => {}
                    }
                }
                () = tokio::time::sleep_until(idle_at) => {
                    missed += 1;
                    if missed > max_missed {
                        return Err("feed idle: no frame or pong within deadline".to_string());
                    }
                    ws.send(Message::Ping(Vec::new().into()))
                        .await
                        .map_err(|e| format!("feed keepalive ping: {e}"))?;
                    idle_at = tokio::time::Instant::now() + ping_interval;
                }
                () = sleep_until_some(ping_at) => {
                    probe.ping(ws).await;
                }
                () = sleep_until_some(tick_at) => {
                    probe.tick();
                }
                pace = pace_change(probe) => {
                    match pace {
                        Some(pace) => {
                            if probe.paced(pace) {
                                probe.ping(ws).await;
                            }
                        }
                        None => probe.pace_closed = true,
                    }
                }
            }
        }
        Ok(())
    }
    .await;
    probe.lost();
    result
}

async fn stream_window_feed(
    id: &str,
    conn: &DevserverConn,
    snapshot: &Mutex<DevserverWindowSnapshot>,
    state: &Arc<AppState>,
    saw_frame: &AtomicBool,
) -> Result<(), String> {
    let mut ws = connect_gateway_ws(conn, "/api/library/windows/watch").await?;
    let mut rows = ConnectionRows::default();
    let mut announce_face = || {
        if let Some(embedded) = state.embedded() {
            embedded.signal_library_change();
        }
    };
    let mut probe = FeedProbe::new(
        snapshot,
        &SystemClock,
        state.devserver_feed.probe_pace(),
        &mut announce_face,
    );
    feed_pump(
        &mut ws,
        FEED_PING_INTERVAL,
        FEED_MAX_MISSED,
        &mut probe,
        |text| {
            let mut changed = false;
            if !saw_frame.swap(true, Ordering::Relaxed)
                && state.devserver_feed.set_unreachable(id, false)
            {
                changed = true;
            }
            if let Some((windows, tmux_connections)) = decode_window_frame(id, text, &mut rows) {
                if let Some(lib_id) = windows
                    .first()
                    .map(|w| w.library_id.clone())
                    .filter(|lib_id| !lib_id.is_empty())
                    .or_else(|| {
                        tmux_connections
                            .first()
                            .map(|t| t.library_id.clone())
                            .filter(|lib_id| !lib_id.is_empty())
                    })
                {
                    state.devserver_feed.seed_library_id(id.to_string(), lib_id);
                }
                let mut snap = snapshot.lock().unwrap();
                if snap.windows != windows {
                    snap.windows = windows;
                    changed = true;
                }
                if snap.tmux_connections != tmux_connections {
                    snap.tmux_connections = tmux_connections;
                    changed = true;
                }
            }
            if changed {
                if let Some(embedded) = state.embedded() {
                    embedded.signal_library_change();
                }
            }
        },
    )
    .await
}

/// Spawn the `/api/library/windows/watch` WebSocket stream + link health probe
/// for a connected rostered devserver. Stops when `cancel` fires or when `id`
/// is no longer registered with `conn`, and parks while mobile background
/// suspension holds.
pub(crate) fn spawn_rostered_devserver_feed(
    state: Arc<AppState>,
    id: String,
    conn: DevserverConn,
    snapshot: Arc<Mutex<DevserverWindowSnapshot>>,
    cancel: CancellationToken,
) {
    #[cfg(test)]
    let test_scope = crate::devserver::capture_test_wireguard_scope();
    let task = async move {
        let mut last_warn: Option<std::time::Instant> = None;
        let mut ever_saw_frame = false;
        let mut dead_rounds = 0u32;
        let mut reconnect_backoff = RECONNECT_BACKOFF;
        let mut resync = std::pin::pin!(state.devserver_poll_resync.notified());
        resync.as_mut().enable();
        loop {
            if cancel.is_cancelled() || !state.devservers.is_same_conn(&id, &conn) {
                return;
            }
            if crate::is_rostered_devserver_poll_suspended(&state) {
                tokio::select! {
                    _ = cancel.cancelled() => return,
                    _ = &mut resync => {}
                }
                resync.set(state.devserver_poll_resync.notified());
                resync.as_mut().enable();
                continue;
            }
            let suspend_gen = crate::rostered_devserver_poll_suspend_generation(&state);
            #[cfg(test)]
            state
                .feed_connect_starts
                .lock()
                .unwrap()
                .push(tokio::time::Instant::now());
            let saw_frame = AtomicBool::new(false);
            let result = tokio::select! {
                _ = cancel.cancelled() => return,
                r = stream_window_feed(&id, &conn, &snapshot, &state, &saw_frame) => r,
            };
            #[cfg(test)]
            state
                .feed_connect_ends
                .lock()
                .unwrap()
                .push(tokio::time::Instant::now());
            if cancel.is_cancelled() || !state.devservers.is_same_conn(&id, &conn) {
                return;
            }
            if crate::is_rostered_devserver_poll_suspended(&state)
                || crate::rostered_devserver_poll_suspend_generation(&state) != suspend_gen
            {
                continue;
            }
            let received_frame = saw_frame.load(Ordering::Relaxed);
            if received_frame {
                ever_saw_frame = true;
                dead_rounds = 0;
                reconnect_backoff = RECONNECT_BACKOFF;
            } else if ever_saw_frame {
                dead_rounds = dead_rounds.saturating_add(1);
                if dead_rounds >= FEED_UNREACHABLE_AFTER
                    && state.devservers.is_connected(&id)
                    && state.devserver_feed.set_unreachable(&id, true)
                {
                    if let Some(embedded) = state.embedded() {
                        embedded.signal_library_change();
                    }
                }
            }
            if let Err(e) = result {
                if ever_saw_frame && last_warn.is_none_or(|t| t.elapsed() >= WARN_EVERY) {
                    last_warn = Some(std::time::Instant::now());
                    tracing::warn!(
                        host = %conn.host,
                        error = %e,
                        "devserver window feed disconnected; reconnecting",
                    );
                } else {
                    tracing::debug!(
                        host = %conn.host,
                        error = %e,
                        "devserver window feed disconnected; reconnecting",
                    );
                }
            }
            tokio::select! {
                _ = cancel.cancelled() => return,
                _ = &mut resync => {
                    resync.set(state.devserver_poll_resync.notified());
                    resync.as_mut().enable();
                }
                _ = tokio::time::sleep(reconnect_backoff) => {
                    if !received_frame {
                        reconnect_backoff = next_reconnect_backoff(reconnect_backoff);
                    }
                }
            }
        }
    };
    #[cfg(test)]
    if let Some(scope) = test_scope {
        tauri::async_runtime::spawn(scope.run(task));
        return;
    }
    #[cfg(test)]
    {
        tokio::spawn(task);
    }
    #[cfg(not(test))]
    tauri::async_runtime::spawn(task);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connection_health::ProbePacer;

    /// The first `n` reconnect delays: from the end of each attempt to the
    /// start of the next. An attempt's own length stays out of it, since the
    /// paused clock moves on to the test's polling timer whenever the
    /// runtime waits on real I/O, and a loaded machine makes that wait longer.
    fn reconnect_gaps(state: &AppState, n: usize) -> Vec<Duration> {
        let starts = state.feed_connect_starts.lock().unwrap();
        let ends = state.feed_connect_ends.lock().unwrap();
        (0..n).map(|i| starts[i + 1] - ends[i]).collect()
    }

    #[tokio::test(start_paused = true)]
    async fn disconnected_feed_loop_uses_growing_reconnect_delays() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let origin = format!("http://127.0.0.1:{port}");
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(AppState::with_store(store));
        let gateway = crate::devserver::GatewayConn::new(
            origin.clone(),
            format!("{origin}/mobile/v1/devserver/entry"),
            origin,
            "pat-feed".into(),
        );
        gateway.seed_fresh_session_for_test("csrf-feed");
        let conn = DevserverConn {
            https: false,
            host: "127.0.0.1".into(),
            port,
            token: String::new(),
            name: "offline".into(),
            gateway: Some(Box::new(gateway)),
        };
        let id = "gw:offline".to_string();
        state.devservers.set(id.clone(), conn.clone());
        let cancel = CancellationToken::new();
        spawn_rostered_devserver_feed(
            Arc::clone(&state),
            id,
            conn,
            Arc::new(Mutex::new(DevserverWindowSnapshot::default())),
            cancel.clone(),
        );
        tokio::time::timeout(Duration::from_secs(20), async {
            while state.feed_connect_starts.lock().unwrap().len() < 4 {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("three failed feed attempts");
        cancel.cancel();
        let gaps = reconnect_gaps(&state, 3);
        for (actual, expected) in gaps.into_iter().zip([
            Duration::from_secs(2),
            Duration::from_secs(4),
            Duration::from_secs(8),
        ]) {
            assert!(
                actual >= expected && actual <= expected + Duration::from_millis(500),
                "retry gap {actual:?} misses {expected:?}"
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn feed_frame_resets_the_loop_reconnect_delay() {
        use futures::SinkExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let server = tokio::spawn(async move {
            // Two failed connects grow the delay before this one-frame watch
            // opens; the next reconnect must start over at the minimum.
            tokio::time::sleep(Duration::from_secs(5)).await;
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", port))
                .await
                .unwrap();
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            ws.send(tokio_tungstenite::tungstenite::Message::Text(
                r#"{"windows":[],"tmux_connections":[]}"#.into(),
            ))
            .await
            .unwrap();
            ws.close(None).await.unwrap();
        });
        let origin = format!("http://127.0.0.1:{port}");
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(AppState::with_store(store));
        let gateway = crate::devserver::GatewayConn::new(
            origin.clone(),
            format!("{origin}/mobile/v1/devserver/entry"),
            origin,
            "pat-feed".into(),
        );
        gateway.seed_fresh_session_for_test("csrf-feed");
        let conn = DevserverConn {
            https: false,
            host: "127.0.0.1".into(),
            port,
            token: String::new(),
            name: "one-frame".into(),
            gateway: Some(Box::new(gateway)),
        };
        let id = "gw:one-frame".to_string();
        state.devservers.set(id.clone(), conn.clone());
        let snapshot = Arc::new(Mutex::new(DevserverWindowSnapshot::default()));
        state
            .devserver_feed
            .register_windows(id.clone(), Arc::clone(&snapshot));
        let cancel = CancellationToken::new();
        spawn_rostered_devserver_feed(Arc::clone(&state), id, conn, snapshot, cancel.clone());
        tokio::time::timeout(Duration::from_secs(25), async {
            while state.feed_connect_starts.lock().unwrap().len() < 5 {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await
        .expect("two failures, a frame, and two more attempts");
        cancel.cancel();
        server.await.unwrap();
        let gaps = reconnect_gaps(&state, 4);
        for (actual, expected) in gaps.into_iter().zip([
            Duration::from_secs(2),
            Duration::from_secs(4),
            Duration::from_secs(2),
            Duration::from_secs(2),
        ]) {
            assert!(
                actual >= expected && actual <= expected + Duration::from_millis(500),
                "retry gap {actual:?} misses {expected:?}"
            );
        }
    }

    #[test]
    fn reconnect_backoff_grows_and_caps() {
        assert_eq!(
            next_reconnect_backoff(RECONNECT_BACKOFF),
            Duration::from_secs(4)
        );
        assert_eq!(
            next_reconnect_backoff(Duration::from_secs(16)),
            RECONNECT_BACKOFF_MAX
        );
        assert_eq!(
            next_reconnect_backoff(RECONNECT_BACKOFF_MAX),
            RECONNECT_BACKOFF_MAX
        );
    }

    #[tokio::test]
    async fn watch_authenticates_only_the_outer_connect() {
        use axum::extract::ws::WebSocketUpgrade;
        use axum::response::IntoResponse;
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let app = axum::Router::new().route(
            "/watch",
            axum::routing::get(
                |headers: axum::http::HeaderMap, ws: WebSocketUpgrade| async move {
                    if headers.contains_key(axum::http::header::PROXY_AUTHORIZATION) {
                        return axum::http::StatusCode::BAD_REQUEST.into_response();
                    }
                    ws.on_upgrade(|_| async {})
                },
            ),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let fabric = crate::wireguard::Fabric::bind_for_mobile().await.unwrap();
        let proxy = fabric.proxy_client();
        let url = format!("ws://localhost.:{port}/watch");
        crate::devserver::with_test_wireguard_http(proxy, async {
            let error = ws_connect(url.as_str().into_client_request().unwrap())
                .await
                .expect_err("the listener has not been proved")
                .to_string();
            assert!(error.contains("answered 403"));
            assert!(!error.contains(proxy.password()));
            assert!(!error.contains(proxy.authorization()));
            fabric.set_proxy_loopback_allowed(true);
            ws_connect(url.as_str().into_client_request().unwrap())
                .await
                .expect("watch handshake through authenticated CONNECT");
        })
        .await;
        server.abort();
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_watch_handshake_has_its_own_deadline() {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (_socket, _) = listener.accept().await.unwrap();
            std::future::pending::<()>().await;
        });
        let request = format!("ws://127.0.0.1:{port}/watch")
            .into_client_request()
            .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(11), ws_connect(request)).await;
        assert!(matches!(
            result,
            Ok(Err(tokio_tungstenite::tungstenite::Error::Io(error)))
                if error.kind() == std::io::ErrorKind::TimedOut
        ));
        server.abort();
    }

    #[derive(Default)]
    struct FixedClock {
        base_mono: Option<std::time::Instant>,
    }

    impl Clock for FixedClock {
        fn now(&self) -> connection_reading::Stamp {
            let now = tokio::time::Instant::now().into_std();
            let start = self.base_mono.unwrap_or(now);
            let elapsed_ms =
                u64::try_from(now.saturating_duration_since(start).as_millis()).unwrap_or(u64::MAX);
            connection_reading::Stamp {
                mono: now,
                wall_ms: 1_700_000_000_000 + elapsed_ms,
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn feed_pump_pairs_pings_and_pongs_into_snapshot_health() {
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let (client_ws, server_ws) = tokio::join!(
            tokio_tungstenite::client_async("ws://localhost/watch", client_io),
            tokio_tungstenite::accept_async(server_io),
        );
        let mut client = client_ws.unwrap().0;
        let mut server = server_ws.unwrap();

        let pacer = ProbePacer::default();
        let snapshot = Arc::new(Mutex::new(DevserverWindowSnapshot::default()));
        let clock = FixedClock {
            base_mono: Some(tokio::time::Instant::now().into_std()),
        };

        let server_task = tokio::spawn(async move {
            let _ = server.send(Message::Text(r#"{"windows":[]}"#.into())).await;
            for delay_ms in [25u64, 40, 55] {
                let Some(Ok(Message::Text(frame))) = server.next().await else {
                    panic!("expected ping text frame");
                };
                assert_eq!(&*frame, FEED_PING_FRAME);
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                server
                    .send(Message::Text(r#"{"type":"pong"}"#.into()))
                    .await
                    .unwrap();
            }
            let _ = server.close(None).await;
        });

        let mut faces = 0usize;
        let mut on_face = || faces += 1;
        let mut probe = FeedProbe::new(&snapshot, &clock, pacer.subscribe(), &mut on_face);
        let mut sets = 0usize;
        feed_pump(
            &mut client,
            FEED_PING_INTERVAL,
            FEED_MAX_MISSED,
            &mut probe,
            |_| sets += 1,
        )
        .await
        .unwrap();
        server_task.await.unwrap();

        assert_eq!(sets, 1, "pongs never reach the window-set decoder");
        assert!(faces >= 2, "unknown -> healthy -> reconnecting announced");
        let health = snapshot
            .lock()
            .unwrap()
            .health
            .health(clock.now())
            .expect("reading recorded");
        assert_eq!(health.face, chan_server::ConnectionFace::Reconnecting);
        assert_eq!(health.rtt_ms, Some(55));
        assert_eq!(health.samples, vec![Some(25), Some(40), Some(55)]);
    }

    const SET: &str = r#"{"windows":[]}"#;
    const PONG: &str = r#"{"type":"pong"}"#;

    /// The devserver's pong is a `{"type":"pong"}` text frame of at most
    /// 64 bytes, and no other text frame is one.
    #[test]
    fn only_a_short_pong_text_frame_is_the_feeds_pong() {
        assert!(is_feed_pong(PONG));
        assert!(is_feed_pong(r#"{ "type": "pong" }"#));
        let longest = format!("{PONG:>64}");
        assert_eq!(longest.len(), 64, "fixture: a pong padded to 64 bytes");
        assert!(is_feed_pong(&longest), "a 64-byte pong was refused");
        assert!(
            !is_feed_pong(&format!(" {longest}")),
            "a 65-byte pong was taken"
        );
        for text in [
            FEED_PING_FRAME,
            SET,
            r#"{"type":"Pong"}"#,
            r#"{"type":"set"}"#,
            r#"{"kind":"pong"}"#,
            r#""pong""#,
            r#"{"type":"pong""#,
            "pong",
            "",
        ] {
            assert!(!is_feed_pong(text), "{text:?} was taken for a pong");
        }
    }

    type MemWs = tokio_tungstenite::WebSocketStream<tokio::io::DuplexStream>;

    async fn ws_pair() -> (MemWs, MemWs) {
        let (client_io, server_io) = tokio::io::duplex(16 * 1024);
        let (client, server) = tokio::join!(
            tokio_tungstenite::client_async("ws://localhost/watch", client_io),
            tokio_tungstenite::accept_async(server_io),
        );
        (client.unwrap().0, server.unwrap())
    }

    /// How often [`serve_proxy`] sends a WebSocket Pong.
    const PROXY_PONG_EVERY: Duration = Duration::from_millis(500);

    /// A gateway's proxy in front of a devserver that stops answering: the
    /// devserver answers the socket's first ping when `answers_first`, and
    /// after that the socket carries a WebSocket Pong every
    /// [`PROXY_PONG_EVERY`] and nothing of the devserver's but one
    /// `{"type":"pong"}` text frame, `text_pong_after` the socket opened.
    async fn serve_proxy(mut ws: MemWs, answers_first: bool, text_pong_after: Duration) {
        use futures::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let opened = tokio::time::Instant::now();
        if answers_first {
            match ws.next().await {
                Some(Ok(Message::Text(text))) if text.as_str() == FEED_PING_FRAME => {}
                _ => return,
            }
            for frame in [SET, PONG] {
                if ws.send(Message::text(frame)).await.is_err() {
                    return;
                }
            }
        }
        let mut text_pong_at = Some(opened + text_pong_after);
        let mut every = tokio::time::interval_at(opened + PROXY_PONG_EVERY, PROXY_PONG_EVERY);
        loop {
            let at = every.tick().await;
            if text_pong_at.is_some_and(|due| at >= due) {
                text_pong_at = None;
                if ws.send(Message::text(PONG)).await.is_err() {
                    return;
                }
            }
            if ws.send(Message::Pong(Vec::new().into())).await.is_err() {
                return;
            }
        }
    }

    /// The feed's pump on `ws`, reading into `snapshot` with `clock`.
    fn pump_proxied(
        mut ws: MemWs,
        snapshot: &Arc<Mutex<DevserverWindowSnapshot>>,
        clock: &Arc<FixedClock>,
        pace: watch::Receiver<ProbePace>,
    ) -> tokio::task::JoinHandle<Result<(), String>> {
        let snapshot = Arc::clone(snapshot);
        let clock = Arc::clone(clock);
        tokio::spawn(async move {
            let mut on_face = || {};
            let mut probe = FeedProbe::new(&snapshot, &*clock, pace, &mut on_face);
            feed_pump(
                &mut ws,
                FEED_PING_INTERVAL,
                FEED_MAX_MISSED,
                &mut probe,
                |_| {},
            )
            .await
        })
    }

    fn health(
        snapshot: &Mutex<DevserverWindowSnapshot>,
        clock: &FixedClock,
    ) -> chan_server::ConnectionHealth {
        let now = clock.now();
        snapshot
            .lock()
            .unwrap()
            .health
            .health(now)
            .expect("a reading")
    }

    async fn sleep_until(start: tokio::time::Instant, secs: f64) {
        tokio::time::sleep_until(start + Duration::from_secs_f64(secs)).await;
    }

    /// A gateway's proxy can keep a feed socket open with WebSocket Pongs
    /// for a devserver that has stopped answering, so a Pong is no contact
    /// and answers no ping: a fresh feed reads unknown, an answered feed
    /// whose ping waits turns slow and then stalled, and a reopened feed
    /// stays reconnecting, none of them with a new sample. The devserver's
    /// text pong is contact, and times its ping.
    #[tokio::test(start_paused = true)]
    async fn a_proxys_websocket_pong_is_no_contact_and_a_text_pong_is() {
        use chan_server::ConnectionFace;

        // The unfocused cadence, so the second ping goes at 20 s.
        let pacer = ProbePacer::default();
        pacer.set_focused(false);
        let clock = Arc::new(FixedClock {
            base_mono: Some(tokio::time::Instant::now().into_std()),
        });

        // A fresh feed whose devserver never answers.
        let snapshot = Arc::new(Mutex::new(DevserverWindowSnapshot::default()));
        let (client, server) = ws_pair().await;
        let start = tokio::time::Instant::now();
        let wall0 = clock.now().wall_ms;
        tokio::spawn(serve_proxy(server, false, Duration::from_secs(10)));
        let pump = pump_proxied(client, &snapshot, &clock, pacer.subscribe());
        sleep_until(start, 9.75).await;
        let read = health(&snapshot, &clock);
        assert_eq!(read.face, ConnectionFace::Unknown, "a fresh feed's Pongs");
        assert_eq!(read.last_contact, None, "a Pong counted as contact");
        assert!(read.samples.is_empty(), "{:?}", read.samples);
        assert!(
            snapshot.lock().unwrap().feed_open && !pump.is_finished(),
            "fixture: the Pongs kept the socket open"
        );
        sleep_until(start, 10.25).await;
        let read = health(&snapshot, &clock);
        assert_eq!(read.last_contact, Some(wall0 + 10_000), "the text pong");
        assert_eq!(read.samples, [Some(10_000)], "the text pong");
        assert_eq!(read.face, ConnectionFace::Slow, "a 10 s first reply");
        pump.abort();

        // An answered feed: the second ping, at 20 s, waits while only
        // Pongs come.
        let snapshot = Arc::new(Mutex::new(DevserverWindowSnapshot::default()));
        let (client, server) = ws_pair().await;
        let start = tokio::time::Instant::now();
        let wall0 = clock.now().wall_ms;
        tokio::spawn(serve_proxy(server, true, Duration::from_secs(26)));
        let pump = pump_proxied(client, &snapshot, &clock, pacer.subscribe());
        sleep_until(start, 20.75).await;
        let read = health(&snapshot, &clock);
        assert_eq!(read.face, ConnectionFace::Healthy, "fixture: answered");
        assert_eq!(read.samples, [Some(0)], "fixture: answered at once");
        sleep_until(start, 21.25).await;
        let read = health(&snapshot, &clock);
        assert_eq!(
            read.face,
            ConnectionFace::Slow,
            "a Pong answered the waiting ping"
        );
        assert_eq!(read.wait_since, Some(wall0 + 20_000));
        sleep_until(start, 24.25).await;
        let read = health(&snapshot, &clock);
        assert_eq!(
            read.face,
            ConnectionFace::Stalled,
            "a Pong held the stall off"
        );
        assert_eq!(read.since, wall0 + 24_000);
        assert_eq!(read.last_contact, Some(wall0), "a Pong counted as contact");
        assert_eq!(read.samples, [Some(0)], "a Pong left a sample");
        sleep_until(start, 26.25).await;
        let read = health(&snapshot, &clock);
        assert_eq!(read.last_contact, Some(wall0 + 26_000), "the text pong");
        assert_eq!(read.samples, [Some(0), Some(6_000)], "the text pong");
        pump.abort();

        // A reopened feed: the first socket is answered and lost, and the
        // second gets only Pongs.
        let snapshot = Arc::new(Mutex::new(DevserverWindowSnapshot::default()));
        let (client, server) = ws_pair().await;
        let start = tokio::time::Instant::now();
        let wall0 = clock.now().wall_ms;
        let proxy = tokio::spawn(serve_proxy(server, true, Duration::from_secs(3_600)));
        let pump = pump_proxied(client, &snapshot, &clock, pacer.subscribe());
        sleep_until(start, 5.0).await;
        proxy.abort();
        assert!(
            pump.await.unwrap().is_err(),
            "fixture: the first socket ended"
        );
        let (client, server) = ws_pair().await;
        tokio::spawn(serve_proxy(server, false, Duration::from_secs(10)));
        let pump = pump_proxied(client, &snapshot, &clock, pacer.subscribe());
        sleep_until(start, 14.75).await;
        let read = health(&snapshot, &clock);
        assert_eq!(
            read.face,
            ConnectionFace::Reconnecting,
            "a reopened feed's Pongs"
        );
        assert_eq!(read.last_contact, Some(wall0), "a Pong counted as contact");
        assert_eq!(read.samples, [Some(0)], "a Pong left a sample");
        sleep_until(start, 15.25).await;
        let read = health(&snapshot, &clock);
        assert_eq!(read.last_contact, Some(wall0 + 15_000), "the text pong");
        assert_eq!(read.samples, [Some(0), Some(10_000)], "the text pong");
        assert_eq!(read.face, ConnectionFace::Slow, "a 10 s reply");
        pump.abort();
    }
}

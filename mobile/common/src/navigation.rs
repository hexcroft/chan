//! Where `"main"` may go.
//!
//! Native code alone chooses the pages `"main"` shows: the launcher on its
//! proved loopback origin, the devservers it connected, and its own native
//! pages. `"main"` holds the native command grants and the devservers'
//! session cookies, so a page's navigation anywhere else is cancelled. A web,
//! mail or phone link goes to the system opener instead; a loopback address,
//! a link carrying a bearer to one of chan's own origins, the page `"main"`
//! is parked on and any other scheme go nowhere. The WebView asks the filter
//! about native loads as well, so every native target is on its list, and
//! when a connection is retired `"main"` leaves its origin. A page that
//! finishes loading off the list all the same sends `"main"` home.

use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use tauri::Manager;
use url::Url;

use crate::devserver::DevserverConn;
use crate::AppState;

/// The shortest time between two links handed to the system opener. A page
/// that keeps navigating to an outside address, as one that redirects there
/// as it loads does, would otherwise open the browser over and over.
pub(crate) const EXTERNAL_OPEN_INTERVAL: Duration = Duration::from_secs(2);

/// The origin of an http or https `url`, in the form every page check in the
/// crate compares; `None` for any other scheme, which no origin on the list
/// names.
pub(crate) fn http_origin(url: &Url) -> Option<String> {
    matches!(url.scheme(), "http" | "https").then(|| url.origin().ascii_serialization())
}

/// What becomes of one navigation of `"main"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Decision {
    /// The WebView loads it.
    Allow,
    /// The WebView cancels it and nothing else happens.
    Refuse,
    /// The WebView cancels it and the system opener gets the link.
    OpenExternally,
}

/// Whether `url` is one of the pages native code shows with no server behind
/// it: the blank page `"main"` is built on, and the two `data:` pages. Each
/// is matched whole, so no other `data:` page passes.
fn is_native_page(url: &Url) -> bool {
    matches!(url.scheme(), "about" | "data")
        && [
            Url::parse("about:blank").expect("about:blank parses"),
            crate::computers_unavailable_url(),
            crate::webview_cache::starting_url(),
        ]
        .contains(url)
}

/// The host of the YouTube embeds the workspace app frames.
const YOUTUBE_EMBED_HOST: &str = "www.youtube-nocookie.com";
/// The host of the Google Maps embeds the workspace app frames.
const MAPS_EMBED_HOST: &str = "www.google.com";

/// Whether `url` is an iframe source the workspace app's markdown embeds
/// build (`detectEmbed` in `web/packages/workspace-app/src/api/embed.ts`):
/// a YouTube embed of one video id, or a keyless Google Maps embed, over
/// https on the default port with no user info. Anything else on those
/// hosts is an ordinary outside page.
fn is_embed_frame_url(url: &Url) -> bool {
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return false;
    }
    match url.host_str() {
        Some(YOUTUBE_EMBED_HOST) => url
            .path()
            .strip_prefix("/embed/")
            .is_some_and(is_youtube_video_id),
        Some(MAPS_EMBED_HOST) => match url.path() {
            "/maps/embed" => url.query_pairs().any(|(key, _)| key == "pb"),
            "/maps" => url
                .query_pairs()
                .any(|(key, value)| key == "output" && value == "embed"),
            _ => false,
        },
        _ => false,
    }
}

/// A YouTube video id: exactly 11 of `[A-Za-z0-9_-]`.
fn is_youtube_video_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

/// Decide one navigation of `"main"`: a native page, an http(s) page on an
/// origin `origin_allowed` admits, or an embed frame loads; a loopback
/// address is refused; a link the system opener takes goes there; anything
/// else is refused.
pub(crate) fn decide(url: &Url, origin_allowed: impl Fn(&str) -> bool) -> Decision {
    let origin = http_origin(url);
    if is_native_page(url) || origin.as_deref().is_some_and(&origin_allowed) {
        return Decision::Allow;
    }
    // iOS asks this filter about iframe loads too, with nothing to tell them
    // from a navigation of "main", and the workspace app's markdown embeds
    // are iframes on these exact shapes. They hold no native grant.
    if is_embed_frame_url(url) {
        return Decision::Allow;
    }
    // A loopback address is never an outside page, and an unproved launcher
    // URL carries the launcher's bearer in `t`, which the system browser
    // would send to whatever process now holds that port.
    if origin.is_some()
        && url
            .host_str()
            .is_some_and(crate::devserver::is_this_device_host)
    {
        return Decision::Refuse;
    }
    if crate::external_open::is_external_scheme(url) {
        Decision::OpenExternally
    } else {
        Decision::Refuse
    }
}

/// Lets one link through to the system opener per
/// [`EXTERNAL_OPEN_INTERVAL`].
#[derive(Default)]
pub(crate) struct ExternalOpenGate {
    last: Mutex<Option<Instant>>,
}

impl ExternalOpenGate {
    /// Whether a link may go to the system opener at `now`. Only an admitted
    /// link starts a new interval, so a page that keeps trying is let
    /// through once per interval rather than never.
    pub(crate) fn admit(&self, now: Instant) -> bool {
        // The filter runs on the UI thread: a panic elsewhere must not
        // turn every later navigation into one.
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        if last.is_some_and(|prev| now.saturating_duration_since(prev) < EXTERNAL_OPEN_INTERVAL) {
            return false;
        }
        *last = Some(now);
        true
    }
}

/// The launcher's origin at `addr`, while the listener proved it owns that
/// port: an unproved port may be another process's.
fn launcher_origin(addr: SocketAddr, proved: bool) -> Option<String> {
    if !proved {
        return None;
    }
    Url::parse(&format!("http://{addr}/"))
        .ok()
        .as_ref()
        .and_then(http_origin)
}

/// Whether `origin` is the launcher's or one a live connection serves.
fn origin_allowed(launcher: Option<&str>, live: impl Fn(&str) -> bool, origin: &str) -> bool {
    launcher == Some(origin) || live(origin)
}

/// The launcher's origin while its listeners are proved, as boot and the
/// listener recovery prove them: before the first proof, while the app is
/// suspended, and after a check that could not finish, the port may be
/// another process's.
fn proved_launcher_origin(state: &AppState) -> Option<String> {
    let server = state.embedded()?;
    let proved = state.listeners_proved.load(Ordering::Acquire)
        && server.listener_started()
        && !server.origin_unproved();
    launcher_origin(server.addr(), proved)
}

/// Whether `"main"` may show a page on `origin`: the proved launcher origin,
/// or the origin a connected devserver serves. A connection's origin leaves
/// with the connection, and a launcher listener that moves takes its origin
/// along. The process's minted command grants and a gateway's roster are not
/// the list: grants are never taken back, and a rostered devserver native
/// code has not entered has no connection.
pub(crate) fn main_origin_allowed(state: &AppState, origin: &str) -> bool {
    origin_allowed(
        proved_launcher_origin(state).as_deref(),
        |origin| state.devservers.entry_for_origin(origin).is_some(),
        origin,
    )
}

/// Whether `url` is on the origin of the remote page `"main"` was last sent
/// to or recorded on. Once that page's connection leaves, its own reload or
/// a link on it is refused in place: it carries the page's bearer, and the
/// person is on that page, not leaving it.
fn is_parked_origin(state: &AppState, url: &Url) -> bool {
    let Some(origin) = http_origin(url) else {
        return false;
    };
    let (parked, shown) = state.parked_and_committed_origins();
    parked.as_deref() == Some(origin.as_str()) || shown.as_deref() == Some(origin.as_str())
}

/// Whether `url` carries a `t` query parameter to one of chan's own origins:
/// one a connection served in this process, a saved direct devserver's, or
/// one holding a minted grant. Native code hands the launcher and a
/// workspace their bearer in `t`, and a page or link on such an origin keeps
/// it after the connection leaves; the system browser would put it in its
/// history and synced tabs. A `t` on any other site is that site's own, a
/// video's start time or a post's share id. A loopback address never gets
/// this far: [`decide`] refuses it first.
fn carries_own_bearer(state: &AppState, url: &Url) -> bool {
    url.query_pairs().any(|(key, _)| key == "t")
        && http_origin(url).is_some_and(|origin| {
            state.devservers.has_known_origin(&origin)
                || crate::runtime_capability::is_minted_origin(&origin)
        })
}

/// [`decide`] for `"main"` as it stands: a link the system opener would take
/// stays refused when it is on the parked page's origin or carries a bearer
/// to one of chan's own origins.
pub(crate) fn decide_main(state: &AppState, url: &Url) -> Decision {
    match decide(url, |origin| main_origin_allowed(state, origin)) {
        Decision::OpenExternally if is_parked_origin(state, url) => Decision::Refuse,
        Decision::OpenExternally if carries_own_bearer(state, url) => Decision::Refuse,
        decision => decision,
    }
}

/// Log a navigation `"main"` refused, by its scheme and, for http(s), its
/// origin only: a URL can carry a bearer, an address or a page's whole
/// content.
fn warn_refused(url: &Url) {
    let refused = http_origin(url);
    tracing::warn!(
        scheme = url.scheme(),
        origin = refused.as_deref(),
        "main refused a navigation off its list"
    );
}

/// Whether `"main"` may load `url`, for a platform guard that sees loads the
/// filter is not asked about. Only a load the filter allows passes; a URL
/// that does not parse does not.
pub(crate) fn main_url_allowed(state: &AppState, url: &str) -> bool {
    let Ok(url) = Url::parse(url) else {
        tracing::warn!("main refused a navigation that does not parse");
        return false;
    };
    let allowed = decide(&url, |origin| main_origin_allowed(state, origin)) == Decision::Allow;
    if !allowed {
        warn_refused(&url);
    }
    allowed
}

/// Whether `url` is a home page of `"main"`: the launcher on its proved
/// origin, or the native Computers page.
pub(crate) fn main_is_home(state: &AppState, url: &Url) -> bool {
    if *url == crate::computers_unavailable_url() {
        return true;
    }
    proved_launcher_origin(state).is_some()
        && crate::mobile_auth::mobile_launcher_url(state)
            .is_ok_and(|home| crate::same_page(url, &home))
}

/// Whether `"main"` may keep a page that finished loading at `url`: one the
/// filter allows, or one on the origin of the remote page native code last
/// opened, which stays up across a reconnect while its connection is gone.
pub(crate) fn main_may_show(state: &AppState, url: &Url) -> bool {
    decide(url, |origin| main_origin_allowed(state, origin)) == Decision::Allow
        || http_origin(url).is_some_and(|origin| {
            state
                .last_remote_origin_snapshot()
                .is_some_and(|(parked, _)| parked == origin)
        })
}

pub(crate) fn send_main_home_on_ui_thread<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    window: &tauri::WebviewWindow<R>,
    state: &AppState,
) {
    if state.listeners_proved.load(Ordering::Acquire) {
        if let Err(error) = crate::mobile_auth::navigate_main_to_launcher_with_claim(
            app,
            window,
            state,
            crate::state::NavigationClaim::Force,
        ) {
            tracing::warn!(%error, "returning main home failed");
        }
    } else {
        crate::show_computers_unavailable_on_ui_thread(window, state);
        crate::mobile_auth::schedule_listener_recovery(app);
    }
}

/// Send `"main"` home from a page it must not keep: to the launcher when its
/// listener is proved, else to the native Computers page, posted onto the main
/// UI thread under `NavigationClaim::Force` so security and off-list evictions
/// serialize with SPA navigations and are never blocked by a stale ticket.
pub(crate) fn send_main_home<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    window: &tauri::WebviewWindow<R>,
    state: &AppState,
) {
    if let Some(state_arc) = app.try_state::<Arc<AppState>>() {
        let app_for_ui = app.clone();
        let window_for_ui = window.clone();
        let state_for_ui = Arc::clone(state_arc.inner());
        if let Err(error) = app.run_on_main_thread(move || {
            send_main_home_on_ui_thread(&app_for_ui, &window_for_ui, &state_for_ui);
        }) {
            tracing::warn!(%error, "scheduling return home on main thread failed");
            send_main_home_on_ui_thread(app, window, state);
        }
    } else {
        send_main_home_on_ui_thread(app, window, state);
    }
}

/// Retry a deferred eviction on the UI thread. A later dispatch owns the
/// next attempt if it starts before this turn. Fall back to the native page
/// when the launcher itself was the failed successor.
pub(crate) fn retry_deferred_retirement<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    generation: u64,
    launcher_failed: bool,
) {
    let app_for_ui = app.clone();
    if let Err(error) = app.run_on_main_thread(move || {
        let Some(state) = app_for_ui.try_state::<Arc<AppState>>() else {
            return;
        };
        {
            let nav = state
                .navigation_lock
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if nav.deferred_retirement != Some(generation)
                || nav.committed.committed_gen != generation
                || nav.pending.is_some()
            {
                return;
            }
        }
        if let Some(window) = app_for_ui.get_webview_window("main") {
            if launcher_failed {
                crate::show_computers_unavailable_on_ui_thread(&window, &state);
                crate::mobile_auth::schedule_listener_recovery(&app_for_ui);
            } else {
                send_main_home_on_ui_thread(&app_for_ui, &window, &state);
            }
        }
    }) {
        tracing::warn!(%error, "scheduling deferred retirement failed");
    }
}

/// The navigation filter of `"main"`, with the clock and the system opener
/// passed in. Answers whether the WebView loads `url`. Logs name the scheme
/// and, for http(s), the origin only: a URL can carry a bearer, an address
/// or a page's whole content.
pub(crate) fn filter_main_with(
    state: &AppState,
    url: &Url,
    now: Instant,
    gate: &ExternalOpenGate,
    open: impl FnOnce(String),
) -> bool {
    match decide_main(state, url) {
        Decision::Allow => true,
        Decision::Refuse => {
            warn_refused(url);
            false
        }
        Decision::OpenExternally => {
            let origin = http_origin(url);
            let opened = gate.admit(now);
            tracing::warn!(
                scheme = url.scheme(),
                origin = origin.as_deref(),
                opened,
                "main handed a navigation off its list to the system opener"
            );
            if opened {
                open(url.to_string());
            }
            false
        }
    }
}

/// The navigation filter boot installs on `"main"`. It runs on the platform
/// UI thread and answers at once.
pub(crate) fn filter_main<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &AppState,
    gate: &ExternalOpenGate,
    url: &Url,
) -> bool {
    filter_main_with(state, url, Instant::now(), gate, |target| {
        let app = app.clone();
        let scheme = url.scheme().to_string();
        // The opener's plugin call waits on a round trip the Android UI
        // thread must run, and this filter runs on that thread: it goes to
        // a blocking worker.
        tauri::async_runtime::spawn_blocking(move || {
            // The opener's error text can echo the link, bearer included.
            if crate::external_open::open(&app, &target).is_err() {
                tracing::warn!(%scheme, "the system opener did not take a link from main");
            }
        });
    })
}

/// Send `"main"` home (or evict a pending direct navigation) when `id` retires
/// and nothing on the list still serves that origin.
///
/// Resolves the retired origin across `retired`, `committed.last_remote_origin`,
/// and `pending.target_last_remote_origin` under `navigation_lock`. A WireGuard
/// selection is left to [`crate::wireguard::stop_selected`]. On full retirement,
/// clears matching committed `last_remote_origin` and revokes matching pending
/// targets immediately so a racing same-origin commit is rejected as off-list,
/// and serializes the pending identity check, `stop_webview_loading`, and
/// rollback in one UI turn so a successor dispatch can never be stopped.
pub(crate) fn leave_retired_connection<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &AppState,
    id: &str,
    retired: Option<&DevserverConn>,
) {
    let retired_origin = retired.map(crate::devserver::conn_base_origin);
    let (origin, has_selected_wg) = {
        let nav = state
            .navigation_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let origin = retired_origin
            .or_else(|| {
                nav.committed
                    .last_remote_origin
                    .as_ref()
                    .and_then(|(origin, held)| (held == id).then(|| origin.clone()))
            })
            .or_else(|| {
                nav.pending
                    .as_ref()
                    .and_then(|pending| pending.target_last_remote_origin.as_ref())
                    .and_then(|(origin, held)| (held == id).then(|| origin.clone()))
            });
        let Some(origin) = origin else {
            return;
        };
        let has_selected_wg = nav
            .committed
            .selected_wireguard
            .as_ref()
            .is_some_and(|selected| selected.id == id)
            || nav
                .pending
                .as_ref()
                .and_then(|pending| pending.target_selected_wireguard.as_ref())
                .is_some_and(|selected| selected.id == id);
        (origin, has_selected_wg)
    };
    if main_origin_allowed(state, &origin) || has_selected_wg {
        return;
    }

    let (committed_matches, retired_committed_gen, pending_matches, pending_dispatch_id) = {
        let mut nav = state
            .navigation_lock
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let has_selected_wg = nav
            .committed
            .selected_wireguard
            .as_ref()
            .is_some_and(|selected| selected.id == id)
            || nav
                .pending
                .as_ref()
                .and_then(|pending| pending.target_selected_wireguard.as_ref())
                .is_some_and(|selected| selected.id == id);
        if has_selected_wg {
            return;
        }
        let committed_matches = nav.committed.url.as_ref().and_then(http_origin).as_deref()
            == Some(origin.as_str())
            || nav
                .committed
                .last_remote_origin
                .as_ref()
                .is_some_and(|(o, held)| o == &origin && held == id);
        let pending_matches = nav.pending.as_ref().is_some_and(|pending| {
            http_origin(&pending.target_url).as_deref() == Some(origin.as_str())
                || pending
                    .target_last_remote_origin
                    .as_ref()
                    .is_some_and(|(o, held)| o == &origin && held == id)
        });
        if committed_matches
            && nav
                .committed
                .last_remote_origin
                .as_ref()
                .is_some_and(|(o, held)| held == id || o == &origin)
        {
            nav.committed.last_remote_origin = None;
        }
        let pending_dispatch_id = if pending_matches {
            nav.pending.as_mut().map(|pending| {
                pending.target_last_remote_origin = None;
                pending.target_revoked = true;
                pending.dispatch_id
            })
        } else {
            None
        };
        (
            committed_matches,
            nav.committed.committed_gen,
            pending_matches,
            pending_dispatch_id,
        )
    };
    if !committed_matches && !pending_matches {
        return;
    }

    let run_pending_only_ui = |app: &tauri::AppHandle<R>, state: &AppState, dispatch_id: u64| {
        let still_pending = {
            let nav = state
                .navigation_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            nav.pending
                .as_ref()
                .is_some_and(|pending| pending.dispatch_id == dispatch_id)
        };
        if !still_pending {
            return;
        }
        match state
            .platform()
            .and_then(|platform| platform.stop_webview_loading("main"))
        {
            Ok(()) => {
                crate::fail_pending_navigation(app, state, dispatch_id);
            }
            Err(error) => {
                tracing::warn!(
                    dispatch_id,
                    %error,
                    "stopping retired pending WebView load failed; retaining pending ownership"
                );
                let departure_tx = {
                    let mut nav = state
                        .navigation_lock
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    nav.pending.as_mut().and_then(|pending| {
                        (pending.dispatch_id == dispatch_id)
                            .then(|| pending.departure_tx.take())
                            .flatten()
                    })
                };
                if let Some(tx) = departure_tx {
                    let _ = tx.send(false);
                }
            }
        }
    };

    if pending_matches && !committed_matches {
        let Some(dispatch_id) = pending_dispatch_id else {
            return;
        };
        if let Some(state_arc) = app.try_state::<Arc<AppState>>() {
            let app_for_ui = app.clone();
            let state_for_ui = Arc::clone(state_arc.inner());
            let ui_closure = move || {
                run_pending_only_ui(&app_for_ui, &state_for_ui, dispatch_id);
            };
            #[cfg(test)]
            let scheduled = {
                let hook = state.main_thread_dispatch_hook.lock().unwrap().clone();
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
            if let Err(error) = scheduled {
                tracing::warn!(
                    %error,
                    "dispatching retired pending WebView stop onto main thread failed"
                );
            }
        } else {
            run_pending_only_ui(app, state, dispatch_id);
        }
        return;
    }

    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    let run_committed_ui = move |app: &tauri::AppHandle<R>,
                                 window: &tauri::WebviewWindow<R>,
                                 state: &AppState,
                                 origin: &str| {
        if let Some(dispatch_id) = pending_dispatch_id {
            let still_pending = {
                let nav = state
                    .navigation_lock
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                nav.pending
                    .as_ref()
                    .is_some_and(|pending| pending.dispatch_id == dispatch_id)
            };
            if still_pending {
                match state
                    .platform()
                    .and_then(|platform| platform.stop_webview_loading("main"))
                {
                    Ok(()) => {
                        crate::fail_pending_navigation(app, state, dispatch_id);
                    }
                    Err(error) => {
                        tracing::warn!(
                            dispatch_id,
                            %error,
                            "stopping retired pending WebView load failed; retaining pending ownership"
                        );
                    }
                }
            }
        }
        let should_go_home = {
            let mut nav = state
                .navigation_lock
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let still_on_retired_doc = nav.matches_retired_page(retired_committed_gen, origin);
            still_on_retired_doc && !nav.defer_retirement_for_successor()
        };
        if should_go_home {
            send_main_home_on_ui_thread(app, window, state);
        }
    };
    if let Some(state_arc) = app.try_state::<Arc<AppState>>() {
        let app_for_ui = app.clone();
        let window_for_ui = window.clone();
        let state_for_ui = Arc::clone(state_arc.inner());
        let origin_for_ui = origin.clone();
        let ui_closure = move || {
            run_committed_ui(&app_for_ui, &window_for_ui, &state_for_ui, &origin_for_ui);
        };
        #[cfg(test)]
        let scheduled = {
            let hook = state.main_thread_dispatch_hook.lock().unwrap().clone();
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
        if let Err(error) = scheduled {
            tracing::warn!(%error, "scheduling retired connection return home failed");
            run_committed_ui(app, &window, state, &origin);
        }
    } else {
        run_committed_ui(app, &window, state, &origin);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::devserver::{direct_conn, DevserverConn, GatewayConn};

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    fn origin(text: &str) -> Option<String> {
        http_origin(&url(text))
    }

    fn test_state() -> (tempfile::TempDir, Arc<AppState>) {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        (dir, Arc::new(AppState::with_store(store)))
    }

    #[tokio::test]
    async fn failed_launcher_retires_to_native_computers_once() {
        let (_dir, state) = test_state();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let page = url("https://retired.example/notes");
        let main = crate::runtime_capability::tests::window_at(&app, "main", page.as_str());
        state.set_committed_url_for_test(Some(page.clone()));
        state.listeners_proved.store(true, Ordering::Release);
        let generation = state.committed_gen();
        state.navigation_lock.lock().unwrap().deferred_retirement = Some(generation);
        retry_deferred_retirement(app.handle(), generation + 1, true);
        assert_eq!(state.committed_url(), Some(page));
        retry_deferred_retirement(app.handle(), generation, true);
        assert_eq!(
            state.committed_url(),
            Some(crate::computers_unavailable_url())
        );
        assert_eq!(main.url().unwrap(), crate::computers_unavailable_url());
        assert!(state.listener_recovery.lock().unwrap().is_some());
        state.cancel_listener_recovery();
        retry_deferred_retirement(app.handle(), generation, true);
        assert!(state.listener_recovery.lock().unwrap().is_none());
    }

    fn gateway_devserver(proxy_origin: &str) -> DevserverConn {
        let proxy = url(proxy_origin);
        DevserverConn {
            host: proxy.host_str().unwrap().to_string(),
            port: proxy.port_or_known_default().unwrap(),
            https: false,
            token: String::new(),
            name: "gateway devserver".into(),
            gateway: Some(Box::new(GatewayConn::new(
                "https://id.example.test".into(),
                "https://id.example.test/mobile/v1/devserver/entry".into(),
                proxy_origin.into(),
                "pat".into(),
            ))),
        }
    }

    /// Origins compare in the form `ascii_serialization` gives: case, a
    /// default port and an IPv6 spelling fold away; a trailing dot, the
    /// scheme and the port do not.
    #[test]
    fn http_origins_compare_in_their_canonical_form() {
        assert_eq!(
            origin("HTTPS://Box.Example.COM/notes?t=x#y").as_deref(),
            Some("https://box.example.com")
        );
        assert_eq!(
            origin("HTTPS://Box.Example.COM"),
            origin("https://box.example.com")
        );
        assert_eq!(origin("http://x:80/"), origin("http://x/"));
        assert_eq!(origin("https://x:443/"), origin("https://x/"));
        assert_eq!(origin("http://x:80/").as_deref(), Some("http://x"));
        assert_eq!(
            origin("http://[0:0:0:0:0:0:0:1]:8080/"),
            origin("http://[::1]:8080/")
        );
        assert_eq!(
            origin("http://[0:0:0:0:0:0:0:1]:8080/").as_deref(),
            Some("http://[::1]:8080")
        );
        assert_eq!(
            origin("http://B\u{dc}CHER.example/").as_deref(),
            Some("http://xn--bcher-kva.example")
        );
        assert_ne!(
            origin("http://example.com./"),
            origin("http://example.com/")
        );
        assert_ne!(
            origin("http://example.com/"),
            origin("https://example.com/")
        );
        assert_ne!(
            origin("http://example.com:443/"),
            origin("https://example.com/")
        );
        assert_ne!(
            origin("http://example.com:8080/"),
            origin("http://example.com:8081/")
        );
    }

    /// No scheme but http and https has an origin the list can hold.
    #[test]
    fn only_http_and_https_urls_have_an_origin() {
        for text in [
            "about:blank",
            "data:text/html,hello",
            "blob:http://127.0.0.1:8471/0b6f9a52-8a5e-4c3e-9b8f-0d3f0e0e0e0e",
            "file:///etc/passwd",
            "javascript:alert(1)",
            "mailto:a@b.c",
            "tel:+123",
            "ws://127.0.0.1:8471/",
            "wss://box.example.com/",
            "chan-custom://x",
            "intent://x",
        ] {
            assert_eq!(origin(text), None, "{text}");
        }
    }

    const LAUNCHER: &str = "http://127.0.0.1:8471";

    fn decide_with_launcher(text: &str) -> Decision {
        decide(&url(text), |origin| origin == LAUNCHER)
    }

    /// An allowed origin's pages and the exact native pages load; the same
    /// host on another port is another origin.
    #[test]
    fn decide_allows_listed_origins_and_the_exact_native_pages() {
        assert_eq!(
            decide_with_launcher("http://127.0.0.1:8471/?t=tok"),
            Decision::Allow
        );
        assert_eq!(
            decide_with_launcher("http://127.0.0.1:8471/a/b#c"),
            Decision::Allow
        );
        assert_eq!(
            decide_with_launcher("http://127.0.0.1:8472/?t=tok"),
            Decision::Refuse
        );
        let devserver = |text: &str| {
            decide(&url(text), |origin| {
                origin == "https://box.example.com:8443"
            })
        };
        assert_eq!(
            devserver("https://box.example.com:8443/notes"),
            Decision::Allow
        );
        assert_eq!(
            devserver("https://box.example.com:8444/notes"),
            Decision::OpenExternally
        );
        assert_eq!(decide_with_launcher("about:blank"), Decision::Allow);
        for page in [
            crate::computers_unavailable_url(),
            crate::webview_cache::starting_url(),
        ] {
            // The WebView reports a URL string that Tauri parses again.
            assert_eq!(
                decide_with_launcher(page.as_str()),
                Decision::Allow,
                "{page}"
            );
            let changed = format!("{page}%3Cscript%3Ealert(1)%3C%2Fscript%3E");
            assert_eq!(decide_with_launcher(&changed), Decision::Refuse);
        }
        assert_eq!(decide_with_launcher("about:blank#x"), Decision::Refuse);
        assert_eq!(decide_with_launcher("about:srcdoc"), Decision::Refuse);
    }

    /// A web page off the list, a mail address and a phone number go to the
    /// system opener.
    #[test]
    fn decide_hands_web_mail_and_phone_links_to_the_system_opener() {
        for text in [
            "https://example.com/",
            "http://example.com/",
            "mailto:a@b.c",
            "tel:+123",
        ] {
            assert_eq!(
                decide_with_launcher(text),
                Decision::OpenExternally,
                "{text}"
            );
        }
    }

    /// Every other scheme goes nowhere, a page's own `data:` document
    /// included.
    #[test]
    fn decide_refuses_every_other_scheme() {
        for text in [
            "data:text/html,<script>alert(1)</script>",
            "javascript:alert(1)",
            "file:///etc/passwd",
            "chan-custom://x",
            "intent://x",
            "blob:http://127.0.0.1:8471/0b6f9a52-8a5e-4c3e-9b8f-0d3f0e0e0e0e",
        ] {
            assert_eq!(decide_with_launcher(text), Decision::Refuse, "{text}");
        }
    }

    /// The workspace app's embed frames load in place, and nothing else on
    /// their hosts does.
    #[test]
    fn decide_allows_the_exact_embed_frame_shapes() {
        for text in [
            "https://www.youtube-nocookie.com/embed/dQw4w9WgXcQ",
            "https://www.youtube-nocookie.com/embed/dQw4w9WgXcQ?enablejsapi=1",
            "https://www.youtube-nocookie.com/embed/a_b-C1d2E3f?start=5#t",
            "https://WWW.YouTube-NoCookie.com/embed/dQw4w9WgXcQ",
            "https://www.youtube-nocookie.com:443/embed/dQw4w9WgXcQ",
            "https://www.google.com/maps/embed?pb=!1m18!1m12",
            "https://www.google.com/maps/embed?pb=",
            "https://www.google.com/maps/embed?hl=en&pb=x#map",
            "https://www.google.com/maps?q=Lisbon&output=embed",
            "https://www.google.com/maps?q=38.72,-9.14&output=embed",
        ] {
            assert_eq!(decide_with_launcher(text), Decision::Allow, "{text}");
        }
    }

    /// A near miss of an embed shape is an ordinary outside page.
    #[test]
    fn decide_hands_embed_near_misses_to_the_system_opener() {
        for text in [
            "https://www.google.com/search?q=x",
            "https://www.google.com/maps?q=Lisbon",
            "https://www.google.com/maps/embed",
            "https://www.google.com/maps/embed/v1/place?pb=x",
            "https://www.google.com/maps/place?pb=x&output=embed",
            "https://www.youtube-nocookie.com/",
            "https://www.youtube-nocookie.com/embed/",
            "https://www.youtube-nocookie.com/embed/dQw4w9WgXc",
            "https://www.youtube-nocookie.com/embed/dQw4w9WgXcQQ",
            "https://www.youtube-nocookie.com/embed/dQw4w9WgXc!",
            "https://www.youtube-nocookie.com/embed/dQw4w9WgXcQ/",
            "https://www.youtube-nocookie.com/watch?v=dQw4w9WgXcQ",
            "https://www.youtube.com/embed/dQw4w9WgXcQ",
            "https://youtube-nocookie.com/embed/dQw4w9WgXcQ",
            "https://www.youtube-nocookie.com./embed/dQw4w9WgXcQ",
            "https://google.com/maps/embed?pb=x",
            "http://www.youtube-nocookie.com/embed/dQw4w9WgXcQ",
            "http://www.google.com/maps/embed?pb=x",
            "http://www.google.com/maps?q=x&output=embed",
            "https://www.youtube-nocookie.com:8443/embed/dQw4w9WgXcQ",
            "https://www.google.com:8443/maps/embed?pb=x",
            "https://user@www.youtube-nocookie.com/embed/dQw4w9WgXcQ",
            "https://user:pass@www.google.com/maps/embed?pb=x",
        ] {
            assert_eq!(
                decide_with_launcher(text),
                Decision::OpenExternally,
                "{text}"
            );
        }
    }

    /// The embed rule mirrors what the workspace app builds: its frame host
    /// list, the YouTube origin, id pattern and source, and both Maps forms.
    #[test]
    fn the_embed_frame_rule_matches_the_workspace_apps_embeds() {
        const EMBED_TS: &str = include_str!("../../../web/packages/workspace-app/src/api/embed.ts");
        let hosts = EMBED_TS
            .split_once("export const EMBED_IFRAME_HOSTS: readonly string[] = [")
            .expect("embed.ts declares its frame hosts")
            .1;
        let hosts = &hosts[..hosts.find("];").expect("the host list ends")];
        let mut hosts: Vec<&str> = hosts
            .split(',')
            .map(|host| host.trim().trim_matches('"'))
            .filter(|host| !host.is_empty())
            .collect();
        hosts.sort_unstable();
        let mut ours = vec![YOUTUBE_EMBED_HOST, MAPS_EMBED_HOST];
        ours.sort_unstable();
        assert_eq!(hosts, ours);
        for rule in [
            "export const YOUTUBE_EMBED_ORIGIN = \"https://www.youtube-nocookie.com\";",
            "const YT_ID = /^[A-Za-z0-9_-]{11}$/;",
            "src: `${YOUTUBE_EMBED_ORIGIN}/embed/${id}?enablejsapi=1`,",
            "u.pathname === \"/maps/embed\" && u.searchParams.has(\"pb\")",
            "u.hostname = \"www.google.com\";",
            "return `https://www.google.com/maps?q=${encodeURIComponent(q)}&output=embed`;",
            "return `https://www.google.com/maps?q=${at[1]},${at[2]}&output=embed`;",
        ] {
            assert!(EMBED_TS.contains(rule), "embed.ts no longer has: {rule}");
        }
        assert_eq!(
            format!("https://{YOUTUBE_EMBED_HOST}"),
            "https://www.youtube-nocookie.com"
        );
    }

    /// A loopback address off the list goes nowhere: never to the opener.
    #[test]
    fn decide_refuses_loopback_addresses_off_the_list() {
        for text in [
            "http://127.0.0.1:8472/?t=x",
            "http://127.1.2.3:8471/",
            "http://localhost:8080/",
            "https://localhost/",
            "http://app.localhost:8080/",
            "http://[::1]:8080/",
            "http://[::ffff:127.0.0.1]:8080/",
            "http://0.0.0.0:8080/",
        ] {
            assert_eq!(decide_with_launcher(text), Decision::Refuse, "{text}");
        }
        assert_eq!(
            decide_with_launcher("http://127.0.0.1:8471/?t=x"),
            Decision::Allow
        );
        assert_eq!(
            decide_with_launcher("http://192.168.1.20:8080/"),
            Decision::OpenExternally
        );
    }

    /// The gate admits the first link, refuses within the interval, and
    /// admits again once it has passed.
    #[test]
    fn the_external_open_gate_admits_one_link_per_interval() {
        let gate = ExternalOpenGate::default();
        let start = Instant::now();
        assert!(gate.admit(start));
        assert!(!gate.admit(start));
        assert!(!gate.admit(start + EXTERNAL_OPEN_INTERVAL - Duration::from_millis(1)));
        assert!(gate.admit(start + EXTERNAL_OPEN_INTERVAL));
    }

    /// A refused link does not move the interval: only an admitted one does.
    #[test]
    fn a_refused_link_does_not_extend_the_external_open_interval() {
        let gate = ExternalOpenGate::default();
        let start = Instant::now();
        assert!(gate.admit(start));
        assert!(!gate.admit(start + Duration::from_millis(1500)));
        assert!(gate.admit(start + EXTERNAL_OPEN_INTERVAL));
        assert!(!gate.admit(start + EXTERNAL_OPEN_INTERVAL + Duration::from_millis(1)));
    }

    /// The filter cancels an outside link and hands it to the opener once
    /// per interval.
    #[test]
    fn filter_main_opens_an_outside_link_once_per_interval() {
        let (_dir, state) = test_state();
        let gate = ExternalOpenGate::default();
        let link = url("https://example.com/page?q=1");
        let start = Instant::now();
        let mut opened = Vec::new();
        assert!(!filter_main_with(&state, &link, start, &gate, |target| {
            opened.push(target)
        }));
        assert_eq!(opened, ["https://example.com/page?q=1"]);
        assert!(!filter_main_with(
            &state,
            &link,
            start + Duration::from_millis(500),
            &gate,
            |target| opened.push(target)
        ));
        assert_eq!(
            opened.len(),
            1,
            "a second link within the interval stays shut"
        );
        assert!(!filter_main_with(
            &state,
            &url("mailto:a@b.c"),
            start + EXTERNAL_OPEN_INTERVAL,
            &gate,
            |target| opened.push(target)
        ));
        assert_eq!(opened.len(), 2);
        assert_eq!(opened[1], "mailto:a@b.c");
    }

    /// A refused scheme and an allowed page never reach the opener.
    #[test]
    fn filter_main_never_opens_a_refused_or_allowed_navigation() {
        let (_dir, state) = test_state();
        state
            .devservers
            .set("loop".into(), direct_conn("127.0.0.1:7000", "tok").unwrap());
        let gate = ExternalOpenGate::default();
        let start = Instant::now();
        let mut opened = Vec::new();
        for text in [
            "javascript:alert(1)",
            "data:text/html,hi",
            "file:///etc/passwd",
            "http://localhost:8080/",
            "http://[::1]:8080/",
            "http://127.0.0.1:7001/?t=x",
        ] {
            assert!(!filter_main_with(
                &state,
                &url(text),
                start,
                &gate,
                |target| { opened.push(target) }
            ));
        }
        for text in [
            "http://127.0.0.1:7000/api/notes-1/index.html?t=x",
            "about:blank",
        ] {
            assert!(filter_main_with(
                &state,
                &url(text),
                start,
                &gate,
                |target| { opened.push(target) }
            ));
        }
        assert!(opened.is_empty(), "{opened:?}");
        assert!(
            gate.admit(start),
            "neither a refusal nor an allowed page moves the gate"
        );
    }

    /// A direct or gateway connection's origin is on the list while it is
    /// connected and leaves with it.
    #[tokio::test]
    async fn a_connected_devservers_origin_is_allowed_until_it_is_removed() {
        let (_dir, state) = test_state();
        let direct = "https://devbox.tail1234.ts.net";
        let gateway = "https://alice--aaaaaaaaaaaa.p1.proxy.example.test";
        assert!(!main_origin_allowed(&state, direct));
        assert!(!main_origin_allowed(&state, gateway));

        state
            .devservers
            .set("tail".into(), direct_conn(direct, "tok").unwrap());
        state
            .devservers
            .set("gw:1".into(), gateway_devserver(gateway));
        assert!(main_origin_allowed(&state, direct));
        assert!(main_origin_allowed(&state, gateway));
        assert!(!main_origin_allowed(
            &state,
            "http://devbox.tail1234.ts.net"
        ));
        assert!(!main_origin_allowed(
            &state,
            "https://bob--bbbbbbbbbbbb.p1.proxy.example.test"
        ));

        assert!(state.remove_devserver("tail").is_some());
        assert!(!main_origin_allowed(&state, direct));
        assert!(main_origin_allowed(&state, gateway));
        assert!(state.remove_devserver("gw:1").is_some());
        assert!(!main_origin_allowed(&state, gateway));
    }

    /// A minted command grant is not the list: grants are never taken back,
    /// so an origin that holds one but has no connection stays refused.
    #[tokio::test]
    async fn a_minted_origin_with_no_connection_stays_refused() {
        let (_dir, state) = test_state();
        let minted = "https://minted.navigation.example.test";
        let app = crate::runtime_capability::tests::mock_mobile_app();
        crate::runtime_capability::mint_exact_origin_grant(app.handle(), minted).unwrap();
        assert!(!main_origin_allowed(&state, minted));
        assert_eq!(
            decide(&url(&format!("{minted}/page")), |origin| {
                main_origin_allowed(&state, origin)
            }),
            Decision::OpenExternally
        );

        state
            .devservers
            .set("minted".into(), direct_conn(minted, "tok").unwrap());
        assert!(main_origin_allowed(&state, minted));
        state.remove_devserver("minted");
        assert!(!main_origin_allowed(&state, minted));
    }

    /// A gateway's roster is not the list: a rostered devserver native code
    /// never entered stays refused until its connection is committed.
    #[tokio::test]
    async fn a_rostered_devserver_never_connected_stays_refused() {
        let (_dir, state) = test_state();
        let rostered = "https://carol--cccccccccccc.p1.devserver.example.test";
        state.gateway_manager.seed_test_runtime(
            "gw-0a0b0c0d",
            crate::devserver::GatewayDiscovery {
                kind: "chan-gateway".into(),
                api_version: 1,
                identity_origin: "https://id.example.test".into(),
                mobile_authorize_url: "https://id.example.test/mobile/authorize".into(),
                mobile_entry_url: "https://id.example.test/mobile/v1/devserver/entry".into(),
                mobile_roster_url: "https://id.example.test/mobile/v1/devservers".into(),
                devserver_proxy_origin: "https://devserver.example.test".into(),
                devserver_proxy_host_depth: 2,
                wireguard: None,
            },
            vec![crate::gateway::RosterDevserver {
                owner_user_id: uuid::Uuid::from_u128(3),
                owner: "carol".into(),
                devserver_id: "c".repeat(64),
                label: "rostered".into(),
                online: true,
                shared: true,
                proxy_origin: Some(rostered.into()),
            }],
        );
        assert!(!main_origin_allowed(&state, rostered));
        assert!(!main_origin_allowed(&state, "https://id.example.test"));
        assert!(!main_origin_allowed(
            &state,
            "https://devserver.example.test"
        ));

        state
            .devservers
            .set("gw:entered".into(), gateway_devserver(rostered));
        assert!(main_origin_allowed(&state, rostered));
    }

    /// The launcher's origin is on the list only while its port is proved,
    /// and a listener that moves leaves its old origin behind.
    #[test]
    fn the_launcher_origin_is_listed_only_while_proved_and_moves_with_its_port() {
        let old: SocketAddr = "127.0.0.1:8471".parse().unwrap();
        let new: SocketAddr = "127.0.0.1:8472".parse().unwrap();
        let none = |_: &str| false;
        assert_eq!(launcher_origin(old, true).as_deref(), Some(LAUNCHER));
        assert_eq!(launcher_origin(old, false), None);
        assert!(origin_allowed(
            launcher_origin(old, true).as_deref(),
            none,
            LAUNCHER
        ));
        assert!(!origin_allowed(
            launcher_origin(old, false).as_deref(),
            none,
            LAUNCHER
        ));
        assert!(!origin_allowed(
            launcher_origin(new, true).as_deref(),
            none,
            LAUNCHER
        ));
        assert!(origin_allowed(
            launcher_origin(new, true).as_deref(),
            none,
            "http://127.0.0.1:8472"
        ));
        assert!(origin_allowed(None, |origin| origin == LAUNCHER, LAUNCHER));
    }

    /// On the real embedded server, the launcher's own URL loads while its
    /// origin is proved and is refused once the port is retired as unproved.
    #[tokio::test]
    async fn the_real_launcher_origin_is_allowed_only_while_proved() {
        let (dir, state) = test_state();
        let server = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state.embedded.set(server).ok().unwrap();
        state.listeners_proved.store(true, Ordering::Release);
        let server = state.embedded().unwrap();
        let launcher = format!("http://{}", server.addr());
        let home = crate::mobile_auth::mobile_launcher_url(&state).unwrap();
        let gate = ExternalOpenGate::default();
        let now = Instant::now();
        let mut opened = Vec::new();

        assert!(main_origin_allowed(&state, &launcher));
        assert!(filter_main_with(&state, &home, now, &gate, |target| opened.push(target)));

        server.retire_unproved_origin().unwrap();
        assert!(!main_origin_allowed(&state, &launcher));
        assert_eq!(
            decide(&home, |origin| main_origin_allowed(&state, origin)),
            Decision::Refuse
        );
        assert!(!filter_main_with(&state, &home, now, &gate, |target| {
            opened.push(target)
        }));
        assert!(
            opened.is_empty(),
            "an unproved launcher's bearer never reaches the opener"
        );
        assert!(gate.admit(now), "a refusal does not move the gate");

        server.mark_origin_proved();
        assert!(main_origin_allowed(&state, &launcher));
        assert!(filter_main_with(&state, &home, now, &gate, |target| opened.push(target)));
    }

    type MockApp = tauri::App<tauri::test::MockRuntime>;
    type MockWindow = tauri::WebviewWindow<tauri::test::MockRuntime>;

    const DEVSERVER: &str = "https://devbox.tail1234.ts.net";
    const DEVSERVER_PAGE: &str = "https://devbox.tail1234.ts.net/api/notes-1/index.html?t=x";

    /// A mock app whose `"main"` shows `page`, recorded as native code
    /// records it.
    fn app_showing(state: &Arc<AppState>, page: &str) -> (MockApp, MockWindow) {
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(state));
        let main = crate::runtime_capability::tests::window_at(&app, "main", page);
        state.set_committed_url_for_test(Some(url(page)));
        (app, main)
    }

    /// Start a real launcher with proved listeners and answer its URL.
    async fn proved_launcher(dir: &tempfile::TempDir, state: &AppState) -> Url {
        let server = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state.embedded.set(server).ok().unwrap();
        state.listeners_proved.store(true, Ordering::Release);
        crate::mobile_auth::mobile_launcher_url(state).unwrap()
    }

    /// A torn-down connection takes `"main"` off its origin to the launcher.
    #[tokio::test]
    async fn a_torn_down_connection_sends_main_home_from_its_origin() {
        let (dir, state) = test_state();
        let home = proved_launcher(&dir, &state).await;
        state
            .devservers
            .set("tail".into(), direct_conn(DEVSERVER, "tok").unwrap());
        let (app, main) = app_showing(&state, DEVSERVER_PAGE);

        crate::teardown_devserver_connection(app.handle(), &state, "tail").await;
        assert_eq!(main.url().unwrap(), home);
        assert_eq!(state.committed_url(), Some(home));
    }

    /// With the launcher's listeners not proved, `"main"` goes to the native
    /// Computers page instead.
    #[tokio::test]
    async fn a_torn_down_connection_shows_the_unavailable_page_without_a_proved_launcher() {
        let (_dir, state) = test_state();
        state
            .devservers
            .set("tail".into(), direct_conn(DEVSERVER, "tok").unwrap());
        let (app, main) = app_showing(&state, DEVSERVER_PAGE);

        crate::teardown_devserver_connection(app.handle(), &state, "tail").await;
        assert_eq!(main.url().unwrap(), crate::computers_unavailable_url());
        state.cancel_listener_recovery();
    }

    /// A retired origin `"main"` does not show leaves it where it is.
    #[tokio::test]
    async fn a_retired_origin_main_does_not_show_leaves_main_alone() {
        let (dir, state) = test_state();
        proved_launcher(&dir, &state).await;
        let other = "https://other.tail1234.ts.net/api/notes-2/index.html?t=y";
        state
            .devservers
            .set("tail".into(), direct_conn(DEVSERVER, "tok").unwrap());
        state.devservers.set(
            "other".into(),
            direct_conn("https://other.tail1234.ts.net", "tok").unwrap(),
        );
        let (app, main) = app_showing(&state, other);

        crate::teardown_devserver_connection(app.handle(), &state, "tail").await;
        assert_eq!(main.url().unwrap(), url(other));
    }

    /// An origin a second live connection still serves stays on the list,
    /// so `"main"` stays; it leaves once the last one goes.
    #[tokio::test]
    async fn an_origin_another_connection_still_serves_leaves_main_alone() {
        let (dir, state) = test_state();
        let home = proved_launcher(&dir, &state).await;
        for id in ["a", "b"] {
            state
                .devservers
                .set(id.into(), direct_conn(DEVSERVER, "tok").unwrap());
        }
        let (app, main) = app_showing(&state, DEVSERVER_PAGE);

        crate::teardown_devserver_connection(app.handle(), &state, "a").await;
        assert_eq!(main.url().unwrap(), url(DEVSERVER_PAGE));
        crate::teardown_devserver_connection(app.handle(), &state, "b").await;
        assert_eq!(main.url().unwrap(), home);
    }

    /// A reconnect's teardown leaves `"main"` on the page, which recovers in
    /// place once the connection is committed again.
    #[tokio::test]
    async fn a_reconnects_teardown_leaves_main_on_the_page() {
        let (dir, state) = test_state();
        proved_launcher(&dir, &state).await;
        state
            .devservers
            .set("tail".into(), direct_conn(DEVSERVER, "tok").unwrap());
        let (app, main) = app_showing(&state, DEVSERVER_PAGE);

        crate::teardown_devserver_connection_with_page_stop(app.handle(), &state, "tail", false)
            .await;
        assert_eq!(main.url().unwrap(), url(DEVSERVER_PAGE));
    }

    /// Closing a connected devserver's control terminal retires its
    /// connection, and `"main"` leaves its origin.
    #[tokio::test]
    async fn closing_a_connected_control_terminal_sends_main_home() {
        let (dir, state) = test_state();
        let home = proved_launcher(&dir, &state).await;
        state
            .devservers
            .set("tail".into(), direct_conn(DEVSERVER, "tok").unwrap());
        let (app, main) = app_showing(&state, DEVSERVER_PAGE);

        crate::close_devserver_control_terminal(app.handle(), &state, "tail").await;
        assert!(!state.devservers.is_connected("tail"));
        assert_eq!(main.url().unwrap(), home);
    }

    /// A gateway's WireGuard invalidation retires its connections, and
    /// `"main"` leaves the origin of one it shows that has no WireGuard
    /// selection to stop.
    #[tokio::test]
    async fn a_wireguard_invalidation_sends_main_home_from_a_gateway_page() {
        let (dir, state) = test_state();
        let home = proved_launcher(&dir, &state).await;
        let gateway_id = "gw-0a0b0c0d";
        let id = crate::gateway::synthesized_row_id(gateway_id, "carol", &"c".repeat(64));
        let proxy = "https://carol--cccccccccccc.p1.devserver.example.test";
        state.devservers.set(id.clone(), gateway_devserver(proxy));
        state.bump_native_policy_generation(&id);
        let (app, main) = app_showing(&state, &format!("{proxy}/api/notes-3/index.html"));

        crate::wireguard::invalidate_native(
            app.handle(),
            &state,
            gateway_id,
            crate::wireguard::RouteChange::PolicyChanged,
        );
        assert!(!state.devservers.is_connected(&id));
        assert_eq!(main.url().unwrap(), home);
    }

    /// A WireGuard-selected page goes home through its own stop, which also
    /// stops the platform's load: the retired-origin check leaves it.
    #[tokio::test]
    async fn a_wireguard_selected_page_is_left_to_its_own_stop() {
        let (dir, state) = test_state();
        proved_launcher(&dir, &state).await;
        let conn = direct_conn(DEVSERVER, "tok").unwrap();
        let (app, main) = app_showing(&state, DEVSERVER_PAGE);
        crate::wireguard::select_for_test(&state, "tail", DEVSERVER);

        leave_retired_connection(app.handle(), &state, "tail", Some(&conn));
        assert_eq!(main.url().unwrap(), url(DEVSERVER_PAGE));
        assert!(state.selected_wireguard_snapshot().is_some());

        state.clear_selected_wireguard_for_test();
        leave_retired_connection(app.handle(), &state, "tail", Some(&conn));
        assert_ne!(main.url().unwrap(), url(DEVSERVER_PAGE));
    }

    /// A launcher whose listeners were never proved is off the list on the
    /// port it holds, and so is one whose listener never started.
    #[tokio::test]
    async fn a_launcher_is_listed_only_once_its_listeners_are_proved() {
        let (dir, state) = test_state();
        let server = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state.embedded.set(server).ok().unwrap();
        let home = crate::mobile_auth::mobile_launcher_url(&state).unwrap();
        let launcher = http_origin(&home).unwrap();
        assert!(!main_origin_allowed(&state, &launcher));
        assert_eq!(
            decide(&home, |origin| main_origin_allowed(&state, origin)),
            Decision::Refuse
        );
        state.listeners_proved.store(true, Ordering::Release);
        assert!(main_origin_allowed(&state, &launcher));

        let (dir, state) = test_state();
        let server = crate::embedded::EmbeddedServer::for_tests(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state.embedded.set(server).ok().unwrap();
        state.listeners_proved.store(true, Ordering::Release);
        let home = crate::mobile_auth::mobile_launcher_url(&state).unwrap();
        assert!(!main_origin_allowed(&state, &http_origin(&home).unwrap()));
    }

    /// Backgrounding the app takes the launcher's origin off the list until
    /// its listeners are proved again: a page's way back to it is refused in
    /// place, never handed to the system opener.
    #[tokio::test]
    async fn suspending_the_app_refuses_the_launcher_until_it_is_proved_again() {
        let (dir, state) = test_state();
        let home = proved_launcher(&dir, &state).await;
        let launcher = http_origin(&home).unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let gate = ExternalOpenGate::default();
        let now = Instant::now();
        let mut opened = Vec::new();
        assert!(filter_main_with(&state, &home, now, &gate, |target| opened.push(target)));

        crate::mobile_auth::suspend_mobile(app.handle()).unwrap();
        assert!(!main_origin_allowed(&state, &launcher));
        assert_eq!(
            decide(&home, |origin| main_origin_allowed(&state, origin)),
            Decision::Refuse
        );
        assert!(!filter_main_with(&state, &home, now, &gate, |target| {
            opened.push(target)
        }));
        assert!(opened.is_empty(), "{opened:?}");

        state.listeners_proved.store(true, Ordering::Release);
        assert!(main_origin_allowed(&state, &launcher));
        assert!(filter_main_with(&state, &home, now, &gate, |target| opened.push(target)));
        assert!(opened.is_empty(), "{opened:?}");
    }

    /// Once a page's connection left, its reload and any link on its origin
    /// stay cancelled in place, whether the origin is the one native code
    /// opened or the page recorded as shown: the page's bearer never reaches
    /// the system opener. A link elsewhere still goes there.
    #[test]
    fn a_parked_pages_reload_after_its_connection_left_stays_in_place() {
        let (_dir, state) = test_state();
        state.set_committed_url_for_test(Some(url(DEVSERVER_PAGE)));
        crate::mobile_auth::record_last_remote_origin(&state, DEVSERVER, "tail");
        let gate = ExternalOpenGate::default();
        let now = Instant::now();
        let mut opened = Vec::new();
        for text in [
            "https://devbox.tail1234.ts.net/api/notes-1/index.html?t=s3cr3t&w=w-1",
            "https://devbox.tail1234.ts.net/api/notes-1/index.html",
            "https://devbox.tail1234.ts.net/other",
        ] {
            assert!(
                !filter_main_with(&state, &url(text), now, &gate, |target| opened.push(target)),
                "{text}"
            );
        }
        assert!(opened.is_empty(), "{opened:?}");

        state.set_committed_last_remote_origin(None);
        let gateway_page = "https://carol--cccccccccccc.p1.devserver.example.test/notes/index.html";
        state.set_committed_url_for_test(Some(url(gateway_page)));
        assert!(!filter_main_with(
            &state,
            &url(gateway_page),
            now,
            &gate,
            |target| opened.push(target)
        ));
        assert!(opened.is_empty(), "{opened:?}");
        assert!(gate.admit(now), "a refusal does not move the gate");

        assert!(!filter_main_with(
            &state,
            &url("https://example.com/"),
            now + EXTERNAL_OPEN_INTERVAL,
            &gate,
            |target| opened.push(target)
        ));
        assert_eq!(opened, ["https://example.com/"]);
    }

    /// A `t` on a site chan never connected to is that site's own parameter,
    /// a video's start time or a post's share id: the link reaches the system
    /// opener whole, with a devserver connected and a page parked.
    #[test]
    fn a_t_parameter_on_an_outside_site_reaches_the_system_opener() {
        let (_dir, state) = test_state();
        state
            .devservers
            .set("tail".into(), direct_conn(DEVSERVER, "tok").unwrap());
        state.set_committed_url_for_test(Some(url(DEVSERVER_PAGE)));
        crate::mobile_auth::record_last_remote_origin(&state, DEVSERVER, "tail");
        let links = [
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ&t=42s",
            "https://youtu.be/dQw4w9WgXcQ?t=42",
            "https://x.com/rustlang/status/123456789?s=20&t=AbCdEfGhIj",
            "https://www.twitch.tv/videos/123456?t=01h02m03s",
            "mailto:friend@example.com?t=1",
        ];
        let gate = ExternalOpenGate::default();
        let start = Instant::now();
        let mut opened = Vec::new();
        for (n, text) in (0u32..).zip(links) {
            assert_eq!(
                decide_with_launcher(text),
                Decision::OpenExternally,
                "{text}"
            );
            let now = start + EXTERNAL_OPEN_INTERVAL * n;
            assert!(
                !filter_main_with(&state, &url(text), now, &gate, |target| opened.push(target)),
                "{text}"
            );
        }
        assert_eq!(opened, links);
    }

    /// A link with a `t` query parameter to one of chan's own origins, the
    /// way native code hands a page its bearer, is refused rather than handed
    /// to the system opener: the parked page's, a loopback address, an
    /// origin a connection served before it left, and one holding a minted
    /// grant. A link there without `t` is not one, and goes to the opener
    /// unless the page is parked on its origin.
    #[tokio::test]
    async fn a_link_carrying_a_bearer_to_chans_own_origin_is_refused_not_opened() {
        let (_dir, state) = test_state();
        let parked = "https://parked.tail1234.ts.net";
        let retired = "https://retired.tail1234.ts.net";
        let gateway = "https://dave--dddddddddddd.p1.devserver.example.test";
        let minted = "https://minted-bearer.navigation.example.test";
        crate::mobile_auth::record_last_remote_origin(&state, parked, "parked");
        state
            .devservers
            .set("retired".into(), direct_conn(retired, "tok").unwrap());
        state
            .devservers
            .set("gw:dave".into(), gateway_devserver(gateway));
        assert!(state.remove_devserver("retired").is_some());
        assert!(state.remove_devserver("gw:dave").is_some());
        let app = crate::runtime_capability::tests::mock_mobile_app();
        crate::runtime_capability::mint_exact_origin_grant(app.handle(), minted).unwrap();

        let gate = ExternalOpenGate::default();
        let now = Instant::now();
        let mut opened = Vec::new();
        for origin in [parked, retired, gateway, minted, "http://127.0.0.1:8472"] {
            for text in [
                format!("{origin}/?t=s3cr3t"),
                format!("{origin}/api/notes-1/index.html?w=w-1&t=s3cr3t"),
                format!("{origin}/?t="),
            ] {
                assert_eq!(decide_main(&state, &url(&text)), Decision::Refuse, "{text}");
                assert!(
                    !filter_main_with(&state, &url(&text), now, &gate, |target| opened
                        .push(target)),
                    "{text}"
                );
            }
        }
        assert!(opened.is_empty(), "{opened:?}");
        assert!(gate.admit(now), "a refusal does not move the gate");

        for origin in [retired, gateway, minted] {
            for text in [
                format!("{origin}/?tt=1"),
                format!("{origin}/#t=1"),
                format!("{origin}/t?x=t"),
            ] {
                assert_eq!(
                    decide_main(&state, &url(&text)),
                    Decision::OpenExternally,
                    "{text}"
                );
            }
        }
    }

    /// A direct http devserver on the local network earns no grant. Once its
    /// row is deleted or disconnected and `"main"` went home, forgetting the
    /// page it showed, a link carrying its bearer is still refused.
    #[tokio::test]
    async fn a_bearer_link_to_a_deleted_or_disconnected_direct_devserver_is_refused_after_main_went_home(
    ) {
        use chan_server::DevserverRegistry;
        let (dir, state) = test_state();
        let home = proved_launcher(&dir, &state).await;
        let deleted = "http://192.168.1.20:8080";
        let disconnected = "http://192.168.1.21:8080";
        let (app, main) = app_showing(&state, &format!("{deleted}/api/notes-1/index.html?t=x"));
        let finished = Arc::new(tokio::sync::Notify::new());
        let registry = boot_wired_registry(&app, &state, None, Arc::clone(&finished));
        let id = registry.add(address(deleted)).unwrap().id;
        state
            .devservers
            .set(id.clone(), direct_conn(deleted, "tok").unwrap());
        crate::mobile_auth::record_last_remote_origin(&state, deleted, &id);

        assert!(registry.remove(&id).unwrap());
        tokio::time::timeout(Duration::from_secs(3), finished.notified())
            .await
            .expect("the rest of the teardown ran");
        assert_eq!(main.url().unwrap(), home);

        state
            .devservers
            .set("lan".into(), direct_conn(disconnected, "tok").unwrap());
        main.navigate(url(&format!("{disconnected}/api/notes-2/index.html?t=y")))
            .unwrap();
        state.set_committed_url_for_test(Some(main.url().unwrap()));
        crate::mobile_auth::record_last_remote_origin(&state, disconnected, "lan");
        crate::disconnect_devserver(app.handle(), &state, "lan").await;
        assert_eq!(main.url().unwrap(), home);
        assert_eq!(state.committed_url(), Some(home));
        assert!(state.last_remote_origin_snapshot().is_none());

        let gate = ExternalOpenGate::default();
        let now = Instant::now();
        let mut opened = Vec::new();
        for text in [
            format!("{deleted}/api/notes-1/index.html?t=s3cr3t"),
            format!("{disconnected}/api/notes-2/index.html?w=w-2&t=s3cr3t"),
        ] {
            assert_eq!(decide_main(&state, &url(&text)), Decision::Refuse, "{text}");
            assert!(
                !filter_main_with(&state, &url(&text), now, &gate, |target| opened
                    .push(target)),
                "{text}"
            );
        }
        assert!(opened.is_empty(), "{opened:?}");
    }

    /// A reconnect's teardown leaves `"main"` on a direct page; when the row
    /// is then disconnected for good, `"main"` leaves that origin for the
    /// launcher, though no connection was left to retire.
    #[tokio::test]
    async fn a_final_disconnect_after_a_reconnects_teardown_sends_main_home_from_a_direct_page() {
        let (dir, state) = test_state();
        let home = proved_launcher(&dir, &state).await;
        state
            .devservers
            .set("tail".into(), direct_conn(DEVSERVER, "tok").unwrap());
        let (app, main) = app_showing(&state, DEVSERVER_PAGE);
        crate::mobile_auth::record_last_remote_origin(&state, DEVSERVER, "tail");

        crate::teardown_devserver_connection_with_page_stop(app.handle(), &state, "tail", false)
            .await;
        assert_eq!(main.url().unwrap(), url(DEVSERVER_PAGE));
        crate::disconnect_devserver(app.handle(), &state, "tail").await;
        assert_eq!(main.url().unwrap(), home);
        assert_eq!(state.committed_url(), Some(home));
        assert!(state.last_remote_origin_snapshot().is_none());
    }

    /// The same for a gateway page with no WireGuard selection, retired by
    /// the gateway's teardown.
    #[tokio::test]
    async fn a_final_teardown_after_a_reconnects_teardown_sends_main_home_from_a_gateway_page() {
        let (dir, state) = test_state();
        let home = proved_launcher(&dir, &state).await;
        let proxy = "https://carol--cccccccccccc.p1.devserver.example.test";
        state
            .devservers
            .set("gw:carol".into(), gateway_devserver(proxy));
        let (app, main) = app_showing(&state, &format!("{proxy}/api/notes-3/index.html"));
        crate::mobile_auth::record_last_remote_origin(&state, proxy, "gw:carol");

        crate::teardown_devserver_connection_with_page_stop(
            app.handle(),
            &state,
            "gw:carol",
            false,
        )
        .await;
        assert_ne!(main.url().unwrap(), home);
        crate::teardown_devserver_connection(app.handle(), &state, "gw:carol").await;
        assert_eq!(main.url().unwrap(), home);
        assert_eq!(state.committed_url(), Some(home));
        assert!(state.last_remote_origin_snapshot().is_none());
    }

    /// Without a proved launcher, the final disconnect after a reconnect's
    /// teardown shows the native Computers page, recorded as shown.
    #[tokio::test]
    async fn a_final_disconnect_after_a_reconnects_teardown_shows_the_computers_page_from_a_direct_page(
    ) {
        let (_dir, state) = test_state();
        state
            .devservers
            .set("tail".into(), direct_conn(DEVSERVER, "tok").unwrap());
        let (app, main) = app_showing(&state, DEVSERVER_PAGE);
        crate::mobile_auth::record_last_remote_origin(&state, DEVSERVER, "tail");

        crate::teardown_devserver_connection_with_page_stop(app.handle(), &state, "tail", false)
            .await;
        assert_eq!(main.url().unwrap(), url(DEVSERVER_PAGE));
        crate::disconnect_devserver(app.handle(), &state, "tail").await;
        let computers = crate::computers_unavailable_url();
        assert_eq!(main.url().unwrap(), computers);
        assert_eq!(state.committed_url(), Some(computers));
        assert!(state.last_remote_origin_snapshot().is_none());
        state.cancel_listener_recovery();
    }

    /// The same for a gateway page with no WireGuard selection.
    #[tokio::test]
    async fn a_final_teardown_after_a_reconnects_teardown_shows_the_computers_page_from_a_gateway_page(
    ) {
        let (_dir, state) = test_state();
        let proxy = "https://carol--cccccccccccc.p1.devserver.example.test";
        let page = format!("{proxy}/api/notes-3/index.html");
        state
            .devservers
            .set("gw:carol".into(), gateway_devserver(proxy));
        let (app, main) = app_showing(&state, &page);
        crate::mobile_auth::record_last_remote_origin(&state, proxy, "gw:carol");

        crate::teardown_devserver_connection_with_page_stop(
            app.handle(),
            &state,
            "gw:carol",
            false,
        )
        .await;
        assert_eq!(main.url().unwrap(), url(&page));
        crate::teardown_devserver_connection(app.handle(), &state, "gw:carol").await;
        let computers = crate::computers_unavailable_url();
        assert_eq!(main.url().unwrap(), computers);
        assert_eq!(state.committed_url(), Some(computers));
        assert!(state.last_remote_origin_snapshot().is_none());
        state.cancel_listener_recovery();
    }

    /// After a reconnect's teardown, disconnecting another row leaves the
    /// parked page; only its own row's final disconnect takes `"main"` off.
    #[tokio::test]
    async fn only_the_parked_rows_final_disconnect_takes_main_off_its_page() {
        let (dir, state) = test_state();
        let home = proved_launcher(&dir, &state).await;
        state
            .devservers
            .set("tail".into(), direct_conn(DEVSERVER, "tok").unwrap());
        state.devservers.set(
            "other".into(),
            direct_conn("https://other.tail1234.ts.net", "tok").unwrap(),
        );
        let (app, main) = app_showing(&state, DEVSERVER_PAGE);
        crate::mobile_auth::record_last_remote_origin(&state, DEVSERVER, "tail");

        crate::teardown_devserver_connection_with_page_stop(app.handle(), &state, "tail", false)
            .await;
        crate::disconnect_devserver(app.handle(), &state, "other").await;
        assert_eq!(main.url().unwrap(), url(DEVSERVER_PAGE));
        crate::disconnect_devserver(app.handle(), &state, "tail").await;
        assert_eq!(main.url().unwrap(), home);
    }

    /// A parked page whose origin a second live connection still serves
    /// stays when its own row is disconnected for good, and leaves with the
    /// last connection on that origin.
    #[tokio::test]
    async fn a_parked_page_another_connection_serves_stays_until_that_one_leaves() {
        let (dir, state) = test_state();
        let home = proved_launcher(&dir, &state).await;
        for id in ["a", "b"] {
            state
                .devservers
                .set(id.into(), direct_conn(DEVSERVER, "tok").unwrap());
        }
        let (app, main) = app_showing(&state, DEVSERVER_PAGE);
        crate::mobile_auth::record_last_remote_origin(&state, DEVSERVER, "a");

        crate::teardown_devserver_connection_with_page_stop(app.handle(), &state, "a", false).await;
        crate::disconnect_devserver(app.handle(), &state, "a").await;
        assert_eq!(main.url().unwrap(), url(DEVSERVER_PAGE));
        crate::disconnect_devserver(app.handle(), &state, "b").await;
        assert_eq!(main.url().unwrap(), home);
    }

    /// The Computers page `"main"` falls back to without a proved launcher
    /// is recorded as shown, and the remote origin it left is forgotten.
    #[tokio::test]
    async fn a_torn_down_connection_records_the_computers_page_it_shows() {
        let (_dir, state) = test_state();
        state
            .devservers
            .set("tail".into(), direct_conn(DEVSERVER, "tok").unwrap());
        let (app, main) = app_showing(&state, DEVSERVER_PAGE);
        crate::mobile_auth::record_last_remote_origin(&state, DEVSERVER, "tail");

        crate::teardown_devserver_connection(app.handle(), &state, "tail").await;
        let computers = crate::computers_unavailable_url();
        assert_eq!(main.url().unwrap(), computers);
        assert_eq!(state.committed_url(), Some(computers));
        assert!(state.last_remote_origin_snapshot().is_none());
        state.cancel_listener_recovery();
    }

    /// A page off the list that finished loading all the same, by a load
    /// no filter was asked about, is not recorded and `"main"` goes home. A
    /// page on the origin of the remote page native code opened stays, its
    /// connection gone through a reconnect or not.
    #[tokio::test]
    async fn a_page_off_the_list_that_finishes_loading_sends_main_home() {
        let (dir, state) = test_state();
        let home = proved_launcher(&dir, &state).await;
        let off = url("https://elsewhere.example/landing?q=1");
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main = crate::runtime_capability::tests::window_at(&app, "main", off.as_str());
        state.set_committed_url_for_test(Some(home.clone()));

        crate::on_main_page_load(main.as_ref(), tauri::webview::PageLoadEvent::Finished, &off);
        assert_eq!(state.committed_url(), Some(home.clone()));
        assert_eq!(main.url().unwrap(), home);

        crate::mobile_auth::record_last_remote_origin(&state, DEVSERVER, "tail");
        main.navigate(url(DEVSERVER_PAGE)).unwrap();
        crate::on_main_page_load(
            main.as_ref(),
            tauri::webview::PageLoadEvent::Finished,
            &url(DEVSERVER_PAGE),
        );
        assert_eq!(state.committed_url(), Some(url(DEVSERVER_PAGE)));
        assert_eq!(main.url().unwrap(), url(DEVSERVER_PAGE));
    }

    /// Without a proved launcher, such a page sends `"main"` to the native
    /// Computers page instead, recorded as shown.
    #[tokio::test]
    async fn a_page_off_the_list_that_finishes_loading_without_a_proved_launcher_shows_the_computers_page(
    ) {
        let (_dir, state) = test_state();
        let off = url("https://elsewhere.example/landing");
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        let main = crate::runtime_capability::tests::window_at(&app, "main", off.as_str());

        crate::on_main_page_load(main.as_ref(), tauri::webview::PageLoadEvent::Finished, &off);
        let computers = crate::computers_unavailable_url();
        assert_eq!(main.url().unwrap(), computers);
        assert_eq!(state.committed_url(), Some(computers));
        state.cancel_listener_recovery();
    }

    /// The filter's logs name a link it stops by its scheme and, for
    /// http(s), its origin: never its bearer, user info, path, query or
    /// fragment, nor the payload of a mail, data or file link.
    #[test]
    fn the_filter_logs_only_the_scheme_and_origin_of_a_link_it_stops() {
        let (_dir, state) = test_state();
        let gate = ExternalOpenGate::default();
        let now = Instant::now();
        let mut opened = Vec::new();
        let lines = crate::devserver::log_capture::Lines::default();
        let capture = lines.install();
        for text in [
            "https://alice:hunter2@example.com/s3cr3t-path?q=s3cr3t#s3cr3t-frag",
            "http://127.0.0.1:9/s3cr3t-path?t=s3cr3t#s3cr3t-frag",
            "mailto:s3cr3t@example.com?subject=s3cr3t",
            "data:text/html,s3cr3t",
            "file:///s3cr3t/path",
            "javascript:s3cr3t()",
        ] {
            assert!(
                !filter_main_with(&state, &url(text), now, &gate, |target| opened.push(target)),
                "{text}"
            );
        }
        drop(capture);
        let warnings = lines.warnings();
        assert_eq!(warnings.len(), 6, "{warnings:#?}");
        for line in &warnings {
            for secret in ["s3cr3t", "alice", "hunter2"] {
                assert!(!line.contains(secret), "{secret} in {line}");
            }
        }
        assert!(
            warnings[0].contains("https://example.com"),
            "{}",
            warnings[0]
        );
        assert!(warnings[0].contains("system opener"), "{}", warnings[0]);
        assert!(
            warnings[1].contains("http://127.0.0.1:9"),
            "{}",
            warnings[1]
        );
        assert!(warnings[1].contains("refused"), "{}", warnings[1]);
        for (line, scheme) in warnings[2..]
            .iter()
            .zip(["mailto", "data", "file", "javascript"])
        {
            assert!(line.contains(scheme), "{scheme} not in {line}");
        }
        assert_eq!(opened.len(), 1, "one link per interval: {opened:?}");
    }

    /// A registry wired as boot wires it, with `"main"` shown on `page`:
    /// the remove hook disconnects at the call and spawns the rest, after
    /// `release` when one is given. `finished` fires once the rest ran.
    fn boot_wired_registry(
        app: &MockApp,
        state: &Arc<AppState>,
        release: Option<Arc<tokio::sync::Notify>>,
        finished: Arc<tokio::sync::Notify>,
    ) -> crate::config::DevserverConfigRegistry {
        let app_for_hook = app.handle().clone();
        state
            .devserver_remove_hook
            .set(Arc::new(move |id: &str| {
                let state = Arc::clone(&app_for_hook.state::<Arc<AppState>>());
                let teardown = crate::disconnect_devserver(&app_for_hook, &state, id);
                let release = release.clone();
                let finished = Arc::clone(&finished);
                tauri::async_runtime::spawn(async move {
                    if let Some(release) = release {
                        release.notified().await;
                    }
                    teardown.await;
                    finished.notify_one();
                })
            }))
            .ok()
            .unwrap();
        crate::config::DevserverConfigRegistry::new(
            Arc::clone(&state.store),
            Arc::clone(&state.devserver_remove_hook),
            Arc::clone(&state.devservers),
            Arc::clone(&state.devserver_connecting),
            Arc::clone(&state.devserver_feed),
            Arc::clone(&state.gateway_manager),
        )
    }

    fn address(text: &str) -> chan_server::DevserverInput {
        chan_server::DevserverInput {
            url: Some(text.into()),
            ..Default::default()
        }
    }

    /// An edit that moves a connected row's address retires its connection
    /// before the edit answers: the answer reads disconnected for the new
    /// address, any connect then in flight is stopped, and `"main"` has left
    /// the old origin.
    #[tokio::test]
    async fn an_address_edit_retires_the_connection_before_it_answers() {
        use chan_server::DevserverRegistry;
        let (dir, state) = test_state();
        let home = proved_launcher(&dir, &state).await;
        let (app, main) = app_showing(&state, DEVSERVER_PAGE);
        let finished = Arc::new(tokio::sync::Notify::new());
        let registry = boot_wired_registry(&app, &state, None, Arc::clone(&finished));
        let id = registry.add(address(DEVSERVER)).unwrap().id;
        state
            .devservers
            .set(id.clone(), direct_conn(DEVSERVER, "tok").unwrap());
        let before = state.native_policy_generation(&id);

        let entry = registry
            .update(&id, address("https://moved.tail1234.ts.net"))
            .unwrap()
            .unwrap();
        assert_eq!(entry.host, "moved.tail1234.ts.net");
        assert_eq!(entry.status, chan_server::DevserverStatus::Disconnected);
        assert!(!state.devservers.is_connected(&id));
        assert!(state.native_policy_generation(&id) > before);
        assert_eq!(main.url().unwrap(), home);
        tokio::time::timeout(Duration::from_secs(3), finished.notified())
            .await
            .expect("the rest of the teardown ran");
        assert_eq!(main.url().unwrap(), home);
    }

    /// The rest of an address edit's teardown, finishing after a Connect on
    /// the edited row began and committed, leaves that Connect and its
    /// connection alone.
    #[tokio::test]
    async fn a_connect_after_an_address_edit_outlives_the_edits_teardown() {
        use chan_server::DevserverRegistry;
        let (_dir, state) = test_state();
        let (app, _main) = app_showing(&state, "about:blank");
        let release = Arc::new(tokio::sync::Notify::new());
        let finished = Arc::new(tokio::sync::Notify::new());
        let registry = boot_wired_registry(
            &app,
            &state,
            Some(Arc::clone(&release)),
            Arc::clone(&finished),
        );
        let id = registry
            .add(address("https://one.example.test"))
            .unwrap()
            .id;
        assert!(!state.devservers.is_connected(&id));

        registry
            .update(&id, address("https://two.example.test"))
            .unwrap()
            .unwrap();
        let generation = state.native_policy_generation(&id);
        let attempt = state
            .begin_devserver_connect(&id, generation)
            .unwrap()
            .expect("a Connect begins on the edited row");
        assert!(state
            .at_native_policy_generation(&id, generation, || {
                state.devservers.set(
                    id.clone(),
                    direct_conn("https://two.example.test", "tok").unwrap(),
                )
            })
            .is_some());
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(3), finished.notified())
            .await
            .expect("the rest of the teardown ran");
        assert!(
            !attempt.is_cancelled(),
            "the edit's teardown cancelled the Connect after it"
        );
        assert!(
            state.devservers.is_connected(&id),
            "the edit's teardown retired the connection after it"
        );
    }

    /// The platform guard passes what the filter allows and nothing else: a
    /// link the filter would hand to the opener or refuse is blocked, with
    /// no opener involved, and so is a page whose connection left. Its log
    /// names the scheme and origin only.
    #[tokio::test]
    async fn the_platform_guard_passes_only_what_the_filter_allows() {
        let (dir, state) = test_state();
        let home = proved_launcher(&dir, &state).await;
        state
            .devservers
            .set("tail".into(), direct_conn(DEVSERVER, "tok").unwrap());
        let computers = crate::computers_unavailable_url();
        for text in [
            home.as_str(),
            DEVSERVER_PAGE,
            "about:blank",
            computers.as_str(),
            "https://www.youtube-nocookie.com/embed/dQw4w9WgXcQ",
        ] {
            assert!(main_url_allowed(&state, text), "{text}");
        }
        let lines = crate::devserver::log_capture::Lines::default();
        let capture = lines.install();
        for text in [
            "https://alice:hunter2@example.com/s3cr3t-path?q=s3cr3t#s3cr3t-frag",
            "mailto:s3cr3t@example.com",
            "http://127.0.0.1:9/s3cr3t?t=s3cr3t",
            "data:text/html,s3cr3t",
            "not a URL s3cr3t",
        ] {
            assert!(!main_url_allowed(&state, text), "{text}");
        }
        drop(capture);
        let warnings = lines.warnings();
        assert_eq!(warnings.len(), 5, "{warnings:#?}");
        for line in &warnings {
            for secret in ["s3cr3t", "alice", "hunter2"] {
                assert!(!line.contains(secret), "{secret} in {line}");
            }
        }
        assert!(
            warnings[0].contains("https://example.com"),
            "{}",
            warnings[0]
        );

        state.remove_devserver("tail");
        assert!(!main_url_allowed(&state, DEVSERVER_PAGE));
    }

    /// Home is the launcher on its proved origin, its bearer or not, and
    /// the native Computers page; no other page, and not the launcher once
    /// its listeners are unproved.
    #[tokio::test]
    async fn home_is_the_proved_launcher_or_the_computers_page() {
        let (dir, state) = test_state();
        let home = proved_launcher(&dir, &state).await;
        let computers = crate::computers_unavailable_url();
        let mut bare = home.clone();
        bare.set_query(None);
        for page in [&home, &bare, &computers] {
            assert!(main_is_home(&state, page), "{page}");
        }
        let elsewhere = url(&format!(
            "http://{}/other",
            state.embedded().unwrap().addr()
        ));
        for page in [
            url(DEVSERVER_PAGE),
            url("about:blank"),
            crate::webview_cache::starting_url(),
            elsewhere,
        ] {
            assert!(!main_is_home(&state, &page), "{page}");
        }
        state.listeners_proved.store(false, Ordering::Release);
        assert!(!main_is_home(&state, &home));
        assert!(main_is_home(&state, &computers));
    }

    /// An edit that moves a connected row's address answers for the row
    /// after the teardown hook retired its connection: disconnected, not the
    /// old connection reported for the new address.
    #[test]
    fn registry_update_answers_for_the_row_after_its_hook_retires_the_connection() {
        use chan_server::DevserverRegistry;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let conns = Arc::new(crate::devserver::DevserverConns::default());
        let hook_cell: Arc<std::sync::OnceLock<crate::config::DevserverRemoveHook>> =
            Arc::new(std::sync::OnceLock::new());
        let conns_for_hook = Arc::clone(&conns);
        hook_cell
            .set(Arc::new(move |id: &str| {
                conns_for_hook.remove(id);
                tauri::async_runtime::spawn(async {})
            }))
            .ok();
        let reg = crate::config::DevserverConfigRegistry::new(
            Arc::clone(&store),
            Arc::clone(&hook_cell),
            Arc::clone(&conns),
            Arc::new(Mutex::new(std::collections::HashSet::new())),
            Arc::new(crate::DevserverFeed::default()),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        let input = |port: u16| chan_server::DevserverInput {
            host: "127.0.0.1".into(),
            port,
            ..Default::default()
        };
        let id = reg.add(input(8787)).expect("add").id;
        conns.set(
            id.clone(),
            crate::devserver::direct_conn("http://127.0.0.1:8787", "tok").unwrap(),
        );
        let entry = reg
            .update(&id, input(8788))
            .expect("update")
            .expect("the row");
        assert_eq!(entry.port, 8788);
        assert_eq!(entry.status, chan_server::DevserverStatus::Disconnected);
        assert!(!conns.is_connected(&id));
    }

    /// An edit that keeps the row's origin, and one whose save fails, leave
    /// the connection alone and fire no teardown.
    #[test]
    fn registry_update_keeps_the_connection_on_a_same_origin_edit_or_a_failed_save() {
        use chan_server::DevserverRegistry;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let conns = Arc::new(crate::devserver::DevserverConns::default());
        let fired: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let hook_cell: Arc<std::sync::OnceLock<crate::config::DevserverRemoveHook>> =
            Arc::new(std::sync::OnceLock::new());
        let (conns_for_hook, fired_for_hook) = (Arc::clone(&conns), Arc::clone(&fired));
        hook_cell
            .set(Arc::new(move |id: &str| {
                fired_for_hook.lock().unwrap().push(id.to_string());
                conns_for_hook.remove(id);
                tauri::async_runtime::spawn(async {})
            }))
            .ok();
        let reg = crate::config::DevserverConfigRegistry::new(
            Arc::clone(&store),
            Arc::clone(&hook_cell),
            Arc::clone(&conns),
            Arc::new(Mutex::new(std::collections::HashSet::new())),
            Arc::new(crate::DevserverFeed::default()),
            Arc::new(crate::gateway::GatewayManager::default()),
        );
        let input = |port: u16, label: &str| chan_server::DevserverInput {
            host: "127.0.0.1".into(),
            port,
            label: Some(label.into()),
            ..Default::default()
        };
        let id = reg.add(input(8787, "one")).expect("add").id;
        conns.set(
            id.clone(),
            crate::devserver::direct_conn("http://127.0.0.1:8787", "tok").unwrap(),
        );
        let entry = reg
            .update(&id, input(8787, "two"))
            .expect("update")
            .expect("the row");
        assert_eq!(entry.status, chan_server::DevserverStatus::Connected);
        store.lock().unwrap().fail_save_for_test(false, 0);
        assert!(reg.update(&id, input(8788, "three")).is_err());
        assert!(fired.lock().unwrap().is_empty());
        assert!(conns.is_connected(&id));
        let rows = store.lock().unwrap().get().unwrap().devservers;
        assert_eq!(rows.len(), 1);
        assert!(rows[0].url.contains(":8787"), "{}", rows[0].url);
    }

    #[tokio::test]
    async fn pending_direct_destination_removed_before_commit_fails_pending_stops_load_and_rejects_late_commit(
    ) {
        let (dir, state) = test_state();
        let home = proved_launcher(&dir, &state).await;
        let fake = Arc::new(crate::platform::FakePlatform::default());
        let _ = state.platform.set(Arc::clone(&fake) as _);
        let origin_b = "https://direct-b.tail1234.ts.net";
        let page_b = url(&format!("{origin_b}/notes/index.html?w=w-b"));
        let conn_b = direct_conn(origin_b, "tok-b").unwrap();
        state.devservers.set("direct-b".into(), conn_b.clone());

        let (app, main) = app_showing(&state, home.as_str());
        state.set_defer_mock_commit_for_test(true);

        // Stage a pending direct navigation to B without committing yet.
        let (dep_tx, dep_rx) = tokio::sync::oneshot::channel();
        let staged = crate::close_preflight::stage_pending_navigation_core(
            &state,
            page_b.clone(),
            crate::state::NavigationClaim::Force,
            crate::state::StagedNavigationMeta {
                target_last_remote_origin: Some((origin_b.into(), "direct-b".into())),
                departure_tx: Some(dep_tx),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(state.has_pending_navigation());
        let _ = staged;

        // Full teardown while B is still pending clears nav.pending, stops the
        // WebView load, and signals departure_tx(false) without disturbing home.
        crate::teardown_devserver_connection(app.handle(), &state, "direct-b").await;
        assert!(!state.has_pending_navigation());
        assert!(!dep_rx.await.unwrap());
        assert!(
            fake.calls.lock().unwrap().iter().any(|c| c == "stop:main"),
            "full teardown of a pending direct destination must invoke stop:main"
        );
        assert_eq!(state.committed_url(), Some(home.clone()));
        assert_eq!(state.last_remote_origin_snapshot(), None);

        // Even if a late commit for B races after dev-b is removed while a
        // pending ticket still pointed to B, commit treats B as off_list,
        // refuses to promote target_last_remote_origin, and sends main home.
        let (late_tx, late_rx) = tokio::sync::oneshot::channel();
        let _late_staged = crate::close_preflight::stage_pending_navigation_core(
            &state,
            page_b.clone(),
            crate::state::NavigationClaim::Force,
            crate::state::StagedNavigationMeta {
                target_last_remote_origin: Some((origin_b.into(), "direct-b".into())),
                departure_tx: Some(late_tx),
                ..Default::default()
            },
        )
        .unwrap();
        let res = crate::close_preflight::apply_commit_navigation_core(&state, &page_b, None);
        assert!(res.off_list, "removed direct destination must be off_list");
        assert!(!late_rx.await.unwrap());
        assert_ne!(
            state.last_remote_origin_snapshot(),
            Some((origin_b.into(), "direct-b".into()))
        );

        // Drive the full commit_navigation wrapper so send_main_home runs.
        state.set_defer_mock_commit_for_test(false);
        let _late_staged2 = crate::close_preflight::stage_pending_navigation_core(
            &state,
            page_b.clone(),
            crate::state::NavigationClaim::Force,
            crate::state::StagedNavigationMeta {
                target_last_remote_origin: Some((origin_b.into(), "direct-b".into())),
                ..Default::default()
            },
        )
        .unwrap();
        crate::commit_navigation(app.handle(), &state, &page_b, None);
        assert_eq!(main.url().unwrap(), home);
        assert_eq!(state.committed_url(), Some(home));
        assert_eq!(state.last_remote_origin_snapshot(), None);
    }

    #[tokio::test]
    async fn reconnect_in_place_keeps_committed_direct_origin_parked_and_commits_reconnect() {
        let (dir, state) = test_state();
        proved_launcher(&dir, &state).await;
        let conn = direct_conn(DEVSERVER, "tok-1").unwrap();
        state.devservers.set("tail".into(), conn);
        let (app, main) = app_showing(&state, DEVSERVER_PAGE);
        crate::mobile_auth::record_last_remote_origin(&state, DEVSERVER, "tail");

        // Reconnect teardown (stop_wireguard_page = false) removes the live
        // connection while keeping committed parked on (DEVSERVER, "tail").
        crate::teardown_devserver_connection_with_page_stop(app.handle(), &state, "tail", false)
            .await;
        assert!(!state.devservers.is_connected("tail"));
        assert_eq!(main.url().unwrap(), url(DEVSERVER_PAGE));
        assert_eq!(
            state.last_remote_origin_snapshot(),
            Some((DEVSERVER.into(), "tail".into()))
        );

        // Even before devservers is repopulated, a pending reload/reconnect
        // targeting the already-parked (DEVSERVER, "tail") is allowed in place.
        let (dep_tx, dep_rx) = tokio::sync::oneshot::channel();
        let _staged = crate::close_preflight::stage_pending_navigation_core(
            &state,
            url(DEVSERVER_PAGE),
            crate::state::NavigationClaim::Force,
            crate::state::StagedNavigationMeta {
                target_last_remote_origin: Some((DEVSERVER.into(), "tail".into())),
                departure_tx: Some(dep_tx),
                ..Default::default()
            },
        )
        .unwrap();
        let res = crate::close_preflight::apply_commit_navigation_core(
            &state,
            &url(DEVSERVER_PAGE),
            None,
        );
        assert!(res.committed && !res.off_list);
        assert!(dep_rx.await.unwrap());
        assert_eq!(state.committed_url(), Some(url(DEVSERVER_PAGE)));
        assert_eq!(
            state.last_remote_origin_snapshot(),
            Some((DEVSERVER.into(), "tail".into()))
        );

        // Re-registering the fresh connection and navigating in place succeeds.
        let fresh = direct_conn(DEVSERVER, "tok-2").unwrap();
        state.devservers.set("tail".into(), fresh.clone());
        crate::wireguard::navigate(
            app.handle(),
            &state,
            "tail",
            &fresh,
            main.clone(),
            url(DEVSERVER_PAGE),
            None,
        )
        .await
        .unwrap();
        assert_eq!(main.url().unwrap(), url(DEVSERVER_PAGE));
        assert_eq!(
            state.last_remote_origin_snapshot(),
            Some((DEVSERVER.into(), "tail".into()))
        );
    }
}

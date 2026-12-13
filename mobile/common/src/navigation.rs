//! Where `"main"` may go.
//!
//! Native code alone chooses the pages `"main"` shows: the launcher on its
//! proved loopback origin, the devservers it connected, and its own native
//! pages. `"main"` holds the native command grants and the devservers'
//! session cookies, so a page's navigation anywhere else is cancelled. A web,
//! mail or phone link goes to the system opener instead; a loopback address
//! and any other scheme go nowhere. The WebView asks the filter about native
//! loads as well, so every native target is on its list, and when a
//! connection is retired `"main"` leaves its origin.

use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::{Mutex, PoisonError};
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

/// Whether `"main"` may show a page on `origin`: the proved launcher origin,
/// or the origin a connected devserver serves. A connection's origin leaves
/// with the connection, and a launcher listener that moves takes its origin
/// along. The process's minted command grants and a gateway's roster are not
/// the list: grants are never taken back, and a rostered devserver native
/// code has not entered has no connection.
pub(crate) fn main_origin_allowed(state: &AppState, origin: &str) -> bool {
    let launcher = state
        .embedded()
        .and_then(|server| launcher_origin(server.addr(), !server.origin_unproved()));
    origin_allowed(
        launcher.as_deref(),
        |origin| state.devservers.entry_for_origin(origin).is_some(),
        origin,
    )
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
    match decide(url, |origin| main_origin_allowed(state, origin)) {
        Decision::Allow => true,
        Decision::Refuse => {
            let origin = http_origin(url);
            tracing::warn!(
                scheme = url.scheme(),
                origin = origin.as_deref(),
                "main refused a navigation off its list"
            );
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

/// Send `"main"` home when it shows a page of `retired`, the connection `id`
/// just lost, and nothing on the list still serves that origin: to the
/// launcher when its listener is proved, else to the native Computers page.
/// The origin is off the list now, so the page could no longer move within
/// it. The shown page comes from the recorded URL, never the WebView's
/// getter, so this may run on any thread. A WireGuard-selected page is left
/// to [`crate::wireguard::stop_selected`], which also stops the platform's
/// load.
pub(crate) fn leave_retired_connection<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &AppState,
    id: &str,
    retired: Option<&DevserverConn>,
) {
    let Some(retired) = retired else {
        return;
    };
    let origin = crate::devserver::conn_base_origin(retired);
    if main_origin_allowed(state, &origin) {
        return;
    }
    let shown = state
        .main_url
        .lock()
        .unwrap()
        .as_ref()
        .and_then(http_origin);
    if shown.as_deref() != Some(origin.as_str()) {
        return;
    }
    if state
        .selected_wireguard
        .lock()
        .unwrap()
        .as_ref()
        .is_some_and(|selected| selected.id == id)
    {
        return;
    }
    let Some(window) = app.get_webview_window("main") else {
        return;
    };
    if state.listeners_proved.load(Ordering::Acquire) {
        if let Err(error) = crate::mobile_auth::navigate_main_to_launcher(&window, state) {
            tracing::warn!(%error, "returning main home from a retired devserver failed");
        }
    } else {
        crate::show_computers_unavailable(&window, state);
        crate::mobile_auth::schedule_listener_recovery(app);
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
        *state.main_url.lock().unwrap() = Some(url(page));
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
        assert_eq!(*state.main_url.lock().unwrap(), Some(home));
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

        crate::wireguard::invalidate_native(app.handle(), &state, gateway_id);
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
        assert!(state.selected_wireguard.lock().unwrap().is_some());

        state.selected_wireguard.lock().unwrap().take();
        leave_retired_connection(app.handle(), &state, "tail", Some(&conn));
        assert_ne!(main.url().unwrap(), url(DEVSERVER_PAGE));
    }
}

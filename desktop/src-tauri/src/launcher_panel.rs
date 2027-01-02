//! The launcher panel: the Computers launcher shown inside a chan window.
//!
//! Every window that hosts the SPA (a watcher-opened `local::*` or `lib-*`
//! window, a `control-terminal-*` window) can toggle the launcher over its
//! whole content area, keeping its own title bar. The launcher is a second
//! webview inside the same native window, which chan-desktop builds with wry
//! directly rather than through Tauri: on macOS it is a subview of the
//! window's content view laid over the window's own webview, on Windows a
//! child of the window over it, and on Linux a GTK overlay keeps both views
//! in the window's content area, on X11 and Wayland alike. It is
//! built on the first toggle, kept hidden on toggle-off so the next show is
//! instant, and dropped with its host, which removes its native view.
//!
//! Built outside Tauri because Tauri's own multi-webview windows need its
//! `unstable` feature, which changes the webview kind of every window and
//! stops a window holding two webviews from resolving as a `WebviewWindow`.
//! Outside Tauri the launcher webview has no Tauri IPC, so launcher_ipc.js
//! gives the page the calls its desktop module makes, and this module
//! answers exactly the commands in `LauncherCommand`, delivers the events in
//! `FORWARDED_EVENTS` directly into every launcher (alongside the Tauri event
//! bus) through `emit_event`, and sends one host's launcher alone the card
//! event, `SHOW_CARD_EVENT`.
//!
//! Off macOS a window wears the launcher menubar while its launcher shows,
//! except on Windows a window whose title bar holds its page's tab bar
//! (`titlebar_tabs.rs`), which has no room for one. There the page's bar
//! draws the menubar's menus, and the launcher's key bridge carries the
//! chords the menubar's accelerators would (`MENU_CHORD_ITEMS`): the desktop
//! tells the bridge so (`sync_menu_chords`) and runs each chord's item as a
//! click on it does.
//!
//! The toggle animates each page in its own webview (launcher_transition.js)
//! with a shared start time: the host slides right as the launcher enters
//! from the left; hiding reverses both cards. While a launcher shows, its
//! host page carries `data-launcher-shown` on its root (`hostCovered`), so
//! the page's terminal leaves the keyboard with the launcher when the window
//! comes back from another application; `hostUncovered` clears it before
//! the hide refocuses the host's own webview, when a host hidden in place
//! drops its launcher, and after a show that gave the launcher no keyboard.
//!
//! A shown launcher owns the window's keyboard, and a focus change in the
//! host page takes it: a host that reloaded boots without the mark and
//! focuses its terminal, and a tab opened from `cs` focuses a fresh element.
//! The desktop therefore hands the keyboard back to a shown launcher when
//! its window regains focus and when its host page finishes a load, which
//! also re-marks the host (`reclaim_keyboard`, `host_page_loaded`).
//!
//! A wry webview is not `Send`, so every launcher lives in a main-thread map
//! and every touch of one runs on the main thread.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Deserialize;
use tauri::{AppHandle, Emitter, Manager, WebviewWindow, WindowEvent};

use crate::{serve, window_ops, AppState, ZoomAction};

/// The toggle's transition stages, evaluated into the host and the launcher.
pub(crate) const TRANSITION_JS: &str = include_str!("launcher_transition.js");

/// The launcher page's stand-in for Tauri's global API, over wry's message
/// channel.
pub(crate) const LAUNCHER_IPC_JS: &str = include_str!("launcher_ipc.js");

/// The launcher's key bridge: zoom, reload, and the Ctrl+Shift+P toggle. On macOS
/// the menubar's Cmd+P accelerator pre-empts the page, so the bridge claims
/// only the Ctrl+Shift form. Where its window wears no menubar it also claims
/// the chords of [`MENU_CHORD_ITEMS`].
pub(crate) const LAUNCHER_BRIDGE_JS: &str = include_str!("launcher_bridge.js");

/// The launcher menubar items whose chords the key bridge carries where the
/// window wears no menubar, by menu item id: New Standalone Terminal
/// (Ctrl+Shift+T), Close Window (Ctrl+Alt+W) and Quit (Ctrl+Q), the chords
/// only the menubar serves on the Computers screen. The bridge invokes the id
/// and the desktop runs the item (`crate::run_menu_item`).
pub(crate) const MENU_CHORD_ITEMS: [&str; 3] =
    ["app-new-terminal", "app-close-window", "chan-quit"];

/// The global the key bridge reads to claim [`MENU_CHORD_ITEMS`]' chords.
#[cfg(any(windows, test))]
const MENU_CHORDS_GLOBAL: &str = "window.__chanLauncherMenuChords";

/// The events the launcher subscribes to (web-launcher App.svelte), delivered
/// directly into every launcher by [`emit_event`] alongside the Tauri event bus.
pub(crate) const FORWARDED_EVENTS: [&str; 7] = [
    "devserver-control-attention",
    "devserver-control-restored",
    crate::DESKTOP_UPDATE_READY_EVENT,
    crate::privacy::EVENT,
    "auth-error",
    "auth-changed",
    crate::gateway::LAUNCHER_NOTICE,
];

/// The event that brings one card of the Computers screen to the front
/// (web-launcher App.svelte). Unlike [`FORWARDED_EVENTS`] it goes to one
/// host's launcher alone ([`show_card`]), since each launcher keeps its own
/// deck position and another window's must not move.
pub(crate) const SHOW_CARD_EVENT: &str = "launcher-show-devserver-card";

/// How long [`show_card`] waits for a toggle already running on its host: a
/// hang guard, not a measure. A toggle's waits on its pages are bounded, a
/// first show's page load by `FIRST_LOAD_TIMEOUT`, each stage by
/// `PRIME_TIMEOUT` and the slide by `START_DELAY_MS + SLIDE_MS`, which ends
/// even a first show within about 6 s. Its hops to the main thread (building,
/// showing and hiding the launcher, setting its focus colour) have no bound
/// of their own and wait on nothing, so a toggle still running past this has
/// hung.
const CARD_SHOW_WAIT: Duration = Duration::from_secs(10);

/// Both cards slide together for this long in launcher_transition.js.
pub(crate) const SLIDE_MS: u64 = 320;
/// Give both webview script queues time to receive the shared start time.
const START_DELAY_MS: u64 = 40;
/// How long the first show waits for the launcher page to finish loading, so
/// it never shows an unpainted webview; it shows anyway after this.
const FIRST_LOAD_TIMEOUT: Duration = Duration::from_secs(3);
/// How long a show waits for the launcher's start frame to be applied.
const PRIME_TIMEOUT: Duration = Duration::from_millis(250);

thread_local! {
    /// Each host's launcher webview, by host label. Main thread only.
    static LAUNCHERS: RefCell<HashMap<String, wry::WebView>> = RefCell::new(HashMap::new());
    /// The panel's zoom is independent of the host pane and lives with its view.
    static ZOOM_LEVELS: RefCell<HashMap<String, f64>> = RefCell::new(HashMap::new());
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    static GTK_LAYERS: RefCell<HashMap<String, GtkLayers>> = RefCell::new(HashMap::new());
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
struct GtkLayers {
    overlay: gtk::Overlay,
    panel: gtk::Box,
    host: gtk::Widget,
    parent: gtk::Box,
    position: i32,
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
impl Drop for GtkLayers {
    fn drop(&mut self) {
        use gtk::prelude::*;
        self.overlay.remove(&self.host);
        self.parent.remove(&self.overlay);
        self.parent.pack_start(&self.host, true, true, 0);
        self.parent.reorder_child(&self.host, self.position);
        self.host.show();
    }
}

/// The hosts whose launcher is showing; readable from any thread.
static VISIBLE: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
/// The hosts whose resize events already re-fit their launcher. A host hidden
/// in place keeps its window, and with it the hook, across a launcher rebuild;
/// only the host's destruction drops the entry.
static SYNC_HOOKED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
/// One transition per host at a time: a second toggle while one runs is
/// dropped, so the stages can never interleave on a page.
static IN_FLIGHT: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
/// The hosts whose launcher document has finished loading since its last load
/// started. The transition stages answer in any document, the one still
/// loading too, so only a finished load says the launcher page's own scripts
/// finished evaluating.
static READY: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
/// Events that a launcher document must subscribe to under the same document
/// token before checked update-abort replay delivery can proceed.
const UPDATE_REPLAY_REQUIRED_EVENTS: [&str; 2] = [
    crate::DESKTOP_UPDATE_READY_EVENT,
    crate::gateway::LAUNCHER_NOTICE,
];

#[derive(Debug, Clone, PartialEq, Eq)]
struct UpdateReplayListeners {
    doc_token: String,
    subscribed: HashSet<&'static str>,
}

impl UpdateReplayListeners {
    fn is_ready(&self) -> bool {
        UPDATE_REPLAY_REQUIRED_EVENTS
            .iter()
            .all(|&event| self.subscribed.contains(event))
    }
}

/// Live update-replay listener subscriptions per host launcher. Ready only once
/// every event in `UPDATE_REPLAY_REQUIRED_EVENTS` is subscribed under the same
/// document token. Cleared on navigation start, panel rebuild, matching
/// unsubscribe, and close.
static UPDATE_LISTENER: OnceLock<Mutex<HashMap<String, UpdateReplayListeners>>> = OnceLock::new();

fn set(cell: &'static OnceLock<Mutex<HashSet<String>>>) -> &'static Mutex<HashSet<String>> {
    cell.get_or_init(Default::default)
}

fn update_listeners() -> &'static Mutex<HashMap<String, UpdateReplayListeners>> {
    UPDATE_LISTENER.get_or_init(Default::default)
}

fn tracked_update_replay_event(event: &str) -> Option<&'static str> {
    UPDATE_REPLAY_REQUIRED_EVENTS
        .iter()
        .copied()
        .find(|&tracked| tracked == event)
}

/// The active document token for `host` once every required update-replay event
/// is subscribed under the same document. Any thread.
fn update_listener_token(host: &str) -> Option<String> {
    update_listeners()
        .lock()
        .unwrap()
        .get(host)
        .filter(|entry| entry.is_ready())
        .map(|entry| entry.doc_token.clone())
}

fn clear_update_listener(host: &str) {
    update_listeners().lock().unwrap().remove(host);
}

fn register_update_listener_event(host: &str, doc_token: &str, event: &str) -> bool {
    if doc_token.is_empty() {
        return false;
    }
    let Some(tracked) = tracked_update_replay_event(event) else {
        return false;
    };
    let mut map = update_listeners().lock().unwrap();
    let entry = map
        .entry(host.to_string())
        .or_insert_with(|| UpdateReplayListeners {
            doc_token: doc_token.to_string(),
            subscribed: HashSet::with_capacity(UPDATE_REPLAY_REQUIRED_EVENTS.len()),
        });
    if entry.doc_token != doc_token {
        entry.doc_token.clear();
        entry.doc_token.push_str(doc_token);
        entry.subscribed.clear();
    }
    entry.subscribed.insert(tracked);
    true
}

fn unregister_update_listener_event(host: &str, doc_token: &str, event: &str) -> bool {
    if doc_token.is_empty() {
        return false;
    }
    let Some(tracked) = tracked_update_replay_event(event) else {
        return false;
    };
    let mut map = update_listeners().lock().unwrap();
    let (removed, empty) = {
        let Some(entry) = map.get_mut(host) else {
            return false;
        };
        if entry.doc_token != doc_token {
            return false;
        }
        let removed = entry.subscribed.remove(tracked);
        (removed, entry.subscribed.is_empty())
    };
    if empty {
        map.remove(host);
    }
    removed
}

#[cfg(test)]
fn register_update_listener(host: &str, doc_token: &str) -> bool {
    UPDATE_REPLAY_REQUIRED_EVENTS
        .iter()
        .all(|event| register_update_listener_event(host, doc_token, event))
}

/// The windows that host a launcher: every window that shows the SPA, which
/// is the watcher-opened local and devserver windows and the control
/// terminals.
pub(crate) fn can_host_panel(label: &str) -> bool {
    serve::is_workspace_webview_label(label) || label.starts_with("control-terminal-")
}

pub(crate) fn panel_is_visible(host: &str) -> bool {
    set(&VISIBLE).lock().unwrap().contains(host)
}

/// Whether `host`'s launcher document has finished loading. Any thread.
fn document_ready(host: &str) -> bool {
    set(&READY).lock().unwrap().contains(host)
}

/// Whether a transition, or another holder of the host's guard, has `host`.
fn transition_running(host: &str) -> bool {
    set(&IN_FLIGHT).lock().unwrap().contains(host)
}

/// Whether `host`'s launcher is visible, loaded, actively subscribed to every
/// required update-replay event under one document, and not running a
/// transition. Any thread.
fn launcher_ready_for_update(host: &str) -> bool {
    panel_is_visible(host)
        && document_ready(host)
        && update_listener_token(host).is_some()
        && !transition_running(host)
}

/// Record that `host`'s launcher page started loading a document, or finished
/// loading it. Answers, for a finished load, whether its launcher shows with
/// no transition running. A navigation start also clears any prior update
/// listener token so stale tokens from an outgoing document cannot match.
/// Any thread.
fn launcher_page_load(host: &str, finished: bool) -> bool {
    {
        let mut ready = set(&READY).lock().unwrap();
        if !finished {
            ready.remove(host);
            drop(ready);
            clear_update_listener(host);
            return false;
        }
        ready.insert(host.to_string());
    }
    panel_is_visible(host) && !transition_running(host)
}

/// A launcher page load event on `steps`' host, on the main thread where page
/// loads land. A finished load under a launcher that shows with no transition
/// running and an active update listener hands a latched update notice to the
/// page now listening, in this turn. One that finishes while another holds the
/// host's guard leaves the notice to that holder, which hands it over once it
/// lets the host go. Answers whether a finished load's launcher shows settled.
fn launcher_load_event(steps: &impl HostSteps, finished: bool) -> bool {
    let settled = launcher_page_load(steps.host(), finished);
    if settled && update_listener_token(steps.host()).is_some() {
        let _ = steps.replay_update_ui();
    }
    settled
}

/// Hand a latched update notice to `steps`' launcher when it shows with no
/// transition running, its document has loaded, and its required update-replay
/// listeners are registered, answering whether delivery succeeded (or no replay
/// was pending while ready). Main thread.
#[cfg_attr(not(test), allow(dead_code))]
fn hand_over_update_ui(steps: &impl HostSteps) -> bool {
    if !launcher_ready_for_update(steps.host()) {
        return false;
    }
    steps.replay_update_ui()
}

/// What the toggle does for the focused window.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum ToggleTarget {
    /// The focused window hosts a launcher: show or hide it.
    TogglePanelOf(String),
    /// Nothing that can host a launcher is focused: open a standalone terminal.
    OpenTerminal,
}

pub(crate) fn toggle_target(focused: Option<&str>) -> ToggleTarget {
    match focused {
        Some(label) if can_host_panel(label) => ToggleTarget::TogglePanelOf(label.to_string()),
        _ => ToggleTarget::OpenTerminal,
    }
}

#[cfg(test)]
struct TestLauncherSink(Arc<dyn Fn(&str) + Send + Sync>);

#[cfg(test)]
type UpdateDeliverySinkFn = dyn Fn(&str, &str) -> Result<bool, String> + Send + Sync;

#[cfg(test)]
struct TestUpdateDeliverySink(Arc<UpdateDeliverySinkFn>);

/// Bounded wait for the launcher webview's `deliver(...)` acknowledgment.
const UPDATE_DELIVERY_TIMEOUT: Duration = Duration::from_millis(500);

fn checked_update_replay_js(doc_token: &str, update_json: &str, notice_json: &str) -> String {
    let encoded_token = serde_json::to_string(doc_token).unwrap_or_else(|_| "\"\"".to_string());
    let update_event = serde_json::json!(crate::DESKTOP_UPDATE_READY_EVENT);
    let notice_event = serde_json::json!(crate::gateway::LAUNCHER_NOTICE);
    format!(
        "Boolean(window.__chanLauncherHost&&window.__chanLauncherHost.deliver({encoded_token},[{{\"event\":{update_event},\"payload\":{update_json}}},{{\"event\":{notice_event},\"payload\":{notice_json}}}]))"
    )
}

fn emit_update_replay_on_tauri_bus<R: tauri::Runtime>(
    app: &AppHandle<R>,
    update_json: String,
    notice_json: String,
) {
    let _ = app.emit_str(crate::DESKTOP_UPDATE_READY_EVENT, update_json);
    let _ = app.emit_str(crate::gateway::LAUNCHER_NOTICE, notice_json);
}

enum CheckedDeliveryStart {
    NotDelivered,
    Delivered,
    Pending(tokio::sync::oneshot::Receiver<bool>),
}

/// Start checked delivery of any latched update-abort replay to `host`'s
/// launcher on the main thread.
///
/// The latch is acknowledged and cleared ONLY after `window.__chanLauncherHost.deliver`
/// confirms matching `docToken` and at least one live handler for every event
/// in the replay batch. Any readiness, borrow, evaluation, timeout, or
/// zero-subscriber failure drops `PendingUpdateDelivery` and retains the exact
/// replay.
fn start_checked_update_delivery_on_main<R: tauri::Runtime>(
    app: &AppHandle<R>,
    host: &str,
) -> CheckedDeliveryStart {
    if !launcher_ready_for_update(host) {
        return CheckedDeliveryStart::NotDelivered;
    }
    let Some(doc_token) = update_listener_token(host) else {
        return CheckedDeliveryStart::NotDelivered;
    };
    let Some(state) = app.try_state::<Arc<AppState>>() else {
        return CheckedDeliveryStart::NotDelivered;
    };
    if !state.has_pending_update_ui_replay() {
        return CheckedDeliveryStart::Delivered;
    }
    let Some(delivery) = crate::PendingUpdateDelivery::begin(state.inner()) else {
        return CheckedDeliveryStart::NotDelivered;
    };
    #[derive(serde::Serialize)]
    struct UpdateReadyPayload<'a> {
        version: &'a str,
        installed: bool,
    }
    let update_json = match serde_json::to_string(&UpdateReadyPayload {
        version: &delivery.replay().version,
        installed: delivery.replay().installed,
    }) {
        Ok(json) => json,
        Err(err) => {
            tracing::warn!(host, error = %err, "serializing update-ready replay failed");
            return CheckedDeliveryStart::NotDelivered;
        }
    };
    let notice_json = match crate::gateway::build_notice_json(
        "warning",
        "desktop",
        "desktop",
        "chan-desktop",
        &delivery.replay().notice_title,
        &delivery.replay().notice_body,
    ) {
        Ok(json) => json,
        Err(err) => {
            tracing::warn!(host, error = %err, "serializing update-postponed notice failed");
            return CheckedDeliveryStart::NotDelivered;
        }
    };
    let js = checked_update_replay_js(&doc_token, &update_json, &notice_json);

    LAUNCHERS.with(|launchers| {
        let Ok(launchers) = launchers.try_borrow() else {
            tracing::warn!(host, "launcher map busy; retaining pending update replay");
            return CheckedDeliveryStart::NotDelivered;
        };

        #[cfg(test)]
        if let Some(sink) = app.try_state::<TestUpdateDeliverySink>() {
            return match (sink.0)(host, &js) {
                Ok(true) => {
                    delivery.ack();
                    emit_update_replay_on_tauri_bus(app, update_json, notice_json);
                    CheckedDeliveryStart::Delivered
                }
                Ok(false) => CheckedDeliveryStart::NotDelivered,
                Err(err) => {
                    tracing::warn!(host, error = %err, "launcher update replay sink failed");
                    CheckedDeliveryStart::NotDelivered
                }
            };
        }

        let Some(webview) = launchers.get(host) else {
            return CheckedDeliveryStart::NotDelivered;
        };
        let (eval_tx, eval_rx) = tokio::sync::oneshot::channel::<String>();
        let eval_tx = Mutex::new(Some(eval_tx));
        if let Err(err) = webview.evaluate_script_with_callback(&js, move |val| {
            if let Some(tx) = eval_tx.lock().unwrap().take() {
                let _ = tx.send(val);
            }
        }) {
            tracing::warn!(host, error = %err, "evaluating launcher update replay script failed");
            return CheckedDeliveryStart::NotDelivered;
        }
        let (done_tx, done_rx) = tokio::sync::oneshot::channel::<bool>();
        let app_for_wait = app.clone();
        let host_for_wait = host.to_string();
        tauri::async_runtime::spawn(async move {
            let acknowledged = matches!(
                tokio::time::timeout(UPDATE_DELIVERY_TIMEOUT, eval_rx).await,
                Ok(Ok(val)) if val.trim() == "true"
            );
            if acknowledged {
                delivery.ack();
                emit_update_replay_on_tauri_bus(&app_for_wait, update_json, notice_json);
            } else {
                tracing::warn!(
                    host = %host_for_wait,
                    "launcher update replay was not acknowledged; retaining pending replay"
                );
                drop(delivery);
            }
            let _ = done_tx.send(acknowledged);
        });
        CheckedDeliveryStart::Pending(done_rx)
    })
}

fn forwarded_event_js(event: &str, payload_json: &str) -> String {
    let payload = match payload_json.trim() {
        "" => "null",
        trimmed => trimmed,
    };
    format!(
        "window.__chanLauncherHost&&window.__chanLauncherHost.emit({},{payload});",
        serde_json::json!(event)
    )
}

fn deliver_js<R: tauri::Runtime>(app: &AppHandle<R>, js: String) {
    #[cfg(test)]
    let app_for_main = app.clone();
    let _ = app.run_on_main_thread(move || {
        #[cfg(test)]
        if let Some(sink) = app_for_main.try_state::<TestLauncherSink>() {
            (sink.0)(&js);
        }
        LAUNCHERS.with(|launchers| {
            if let Ok(launchers) = launchers.try_borrow() {
                for webview in launchers.values() {
                    let _ = webview.evaluate_script(&js);
                }
            }
        });
    });
}

/// Deliver a launcher-subscribed event directly into every live launcher
/// webview and emit it on the Tauri event bus.
///
/// Direct delivery avoids subscribing to Tauri's event bus with a listener
/// callback, so launcher updates cannot park behind another thread holding
/// Tauri's listener mutex.
pub(crate) fn emit_event<R: tauri::Runtime, S: serde::Serialize + ?Sized>(
    app: &AppHandle<R>,
    event: &str,
    payload: &S,
) -> tauri::Result<()> {
    debug_assert!(
        FORWARDED_EVENTS.contains(&event),
        "{event} is not in FORWARDED_EVENTS"
    );
    let payload_json = serde_json::to_string(payload)?;
    let js = forwarded_event_js(event, &payload_json);
    deliver_js(app, js);
    app.emit_str(event, payload_json)
}

/// Route the menu's Computers item: for the window a title bar menu was
/// popped up for (`invoked_for`), where the launcher holds the keyboard and no
/// window reports the focus, else for the focused window, as from a menubar.
pub(crate) fn toggle_for_menu(app: &AppHandle, invoked_for: Option<&str>) {
    if app.state::<Arc<AppState>>().is_shutdown_admission_sealed() {
        return;
    }
    let focused = app
        .webview_windows()
        .into_iter()
        .find(|(_, w)| w.is_focused().unwrap_or(false))
        .map(|(label, _)| label);
    match toggle_target(crate::menu_window(invoked_for, focused.as_deref())) {
        ToggleTarget::TogglePanelOf(host) => toggle(app, &host),
        ToggleTarget::OpenTerminal => crate::spawn_terminal_window(app),
    }
}

/// The toggle chord from a host window's key bridge (Ctrl+Shift+P).
#[tauri::command]
pub(crate) async fn toggle_launcher_panel(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<(), String> {
    match toggle_target(Some(window.label())) {
        ToggleTarget::TogglePanelOf(host) => {
            toggle(&app, &host);
            Ok(())
        }
        ToggleTarget::OpenTerminal => Err(format!("{} cannot host the launcher", window.label())),
    }
}

/// Show the launcher where the user is looking, on the focused host, else on
/// the first visible one, and return once it is shown, reporting whether an
/// event sent next reaches a page that has loaded and subscribed
/// ([`crate::LauncherPresentation::Listening`]). A toggle already running on
/// that host is left to finish and reported as contention. Only the update
/// notices call it, so it is absent where no updater runs.
#[cfg(any(target_os = "macos", target_os = "linux", windows))]
pub(crate) async fn show_for_attention<R: LauncherRuntime>(
    app: &AppHandle<R>,
) -> crate::LauncherPresentation {
    let hosts: Vec<WebviewWindow<R>> = app
        .webview_windows()
        .into_values()
        .filter(|w| can_host_panel(w.label()) && w.is_visible().unwrap_or(false))
        .collect();
    let host = hosts
        .iter()
        .find(|w| w.is_focused().unwrap_or(false))
        .or_else(|| hosts.first())
        .map(|w| w.label().to_string());
    let Some(host) = host else {
        return crate::LauncherPresentation::NoHost;
    };
    let steps = TauriHost {
        app: app.clone(),
        host,
    };
    attend(claim_attention_host(&steps.host), &steps).await
}

/// Show a launcher for attention through `steps` from its host's claim
/// `start`, and answer what that established. A non-listening result
/// (`Contended`, `NotReady`, `NotShown`, `ShowFailed`) returns immediately
/// without running `hand_over`, retaining any latched update replay. Only a
/// `Listening` result runs `hand_over`, returning `Listening` iff delivery was
/// acknowledged (or no replay was pending while settled and listening).
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", windows)),
    allow(dead_code)
)]
async fn attend(start: AttentionStart, steps: &impl HostSteps) -> crate::LauncherPresentation {
    let (guard, presentation) = match start {
        AttentionStart::Contended => return crate::LauncherPresentation::Contended,
        AttentionStart::NotReady => return crate::LauncherPresentation::NotShown,
        AttentionStart::Shown(guard) => (guard, crate::LauncherPresentation::Listening),
        AttentionStart::Show(guard) => {
            let shown = steps.show().await;
            if let Err(e) = &shown {
                tracing::warn!(host = %steps.host(), error = %e, "showing the launcher for attention failed");
            }
            let presentation = match shown {
                Ok(ShowEnd::AwaitingListener)
                    if panel_is_visible(steps.host())
                        && document_ready(steps.host())
                        && update_listener_token(steps.host()).is_some() =>
                {
                    crate::LauncherPresentation::Listening
                }
                other => presentation_after_show(other),
            };
            (guard, presentation)
        }
    };
    drop(guard);
    if presentation != crate::LauncherPresentation::Listening {
        return presentation;
    }
    if steps.hand_over().await {
        crate::LauncherPresentation::Listening
    } else {
        crate::LauncherPresentation::NotShown
    }
}

/// Where a show for attention stands before it shows anything.
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", windows)),
    allow(dead_code)
)]
enum AttentionStart {
    /// Another transition holds the host.
    Contended,
    /// The host's launcher is already visible, but its document has not
    /// finished loading or its update listener has not subscribed yet. Holds
    /// no transition guard so the load/subscription event delivers directly.
    NotReady,
    /// The host's launcher shows with no transition running and its document
    /// and update listener are ready, claimed under its transition guard.
    Shown(TransitionGuard),
    /// The host's launcher is hidden, claimed for the show under its
    /// transition guard.
    Show(TransitionGuard),
}

/// Claim `host` for a show for attention. Another transition on it is
/// contention, whatever the launcher's visibility mid-move. A visible launcher
/// whose document has not finished loading or whose update listener has not
/// subscribed returns `NotReady` without holding the transition guard so the
/// pending load/subscription event delivers directly when it arrives.
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", windows)),
    allow(dead_code)
)]
fn claim_attention_host(host: &str) -> AttentionStart {
    let Some(guard) = TransitionGuard::take(host) else {
        return AttentionStart::Contended;
    };
    if panel_is_visible(host) {
        if document_ready(host) && update_listener_token(host).is_some() {
            return AttentionStart::Shown(guard);
        }
        drop(guard);
        // Re-check after releasing the guard: if load and subscription both
        // finished while `IN_FLIGHT` was briefly held, their callbacks saw
        // `transition_running(host)` and deferred delivery.
        if panel_is_visible(host) && document_ready(host) && update_listener_token(host).is_some() {
            return match TransitionGuard::take(host) {
                Some(guard) => AttentionStart::Shown(guard),
                None => AttentionStart::Contended,
            };
        }
        return AttentionStart::NotReady;
    }
    AttentionStart::Show(guard)
}

/// How a show ended on a host that could take the launcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShowEnd {
    /// The launcher took the keyboard, its page answered the shown stage, its
    /// document finished loading, and its update listener subscribed.
    Answered,
    /// The launcher took the keyboard and its page answered the shown stage,
    /// but its document had not finished loading or its update listener had
    /// not subscribed yet.
    AwaitingListener,
    /// The launcher took the keyboard, but its page did not answer the shown
    /// stage within its bound.
    NotAnswered,
    /// No launcher took the keyboard.
    NotTaken,
}

/// What a show for attention established, from how the show ended.
#[cfg_attr(
    not(any(target_os = "macos", target_os = "linux", windows)),
    allow(dead_code)
)]
fn presentation_after_show(shown: Result<ShowEnd, String>) -> crate::LauncherPresentation {
    match shown {
        Ok(ShowEnd::Answered) => crate::LauncherPresentation::Listening,
        Ok(ShowEnd::AwaitingListener) | Ok(ShowEnd::NotAnswered) | Ok(ShowEnd::NotTaken) => {
            crate::LauncherPresentation::NotShown
        }
        Err(_) => crate::LauncherPresentation::ShowFailed,
    }
}

/// Show `host`'s launcher, or keep it shown, and bring the card of the
/// devserver `devserver_id` to the front of its Computers screen with the
/// keyboard on it; `None` brings the screen's first card. The card goes once
/// the show has returned, as `show_for_attention`'s event does, so a
/// launcher the show had to build has loaded and subscribed, and it goes to
/// this host's launcher alone. A toggle already running on the host is waited
/// for, so the screen ends shown whichever way that toggle was going.
pub(crate) async fn show_card(
    app: &AppHandle,
    host: &str,
    devserver_id: Option<&str>,
) -> Result<(), String> {
    let steps = TauriHost {
        app: app.clone(),
        host: host.to_string(),
    };
    show_card_with(&steps, devserver_id).await
}

/// [`show_card`] through `steps`. A load that finished, or a notice latched
/// by a show that found the host contended, while the card held the host was
/// left to it, so it hands a latched notice over once it lets the host go.
async fn show_card_with(steps: &impl HostSteps, devserver_id: Option<&str>) -> Result<(), String> {
    let host = steps.host();
    let deadline = tokio::time::Instant::now() + CARD_SHOW_WAIT;
    let guard = loop {
        if let Some(guard) = TransitionGuard::take(host) {
            break guard;
        }
        if tokio::time::Instant::now() >= deadline {
            return Err("the Computers screen is still moving over this window".into());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    };
    let brought = bring_card_forward(steps, devserver_id).await;
    drop(guard);
    steps.hand_over().await;
    brought
}

/// Show `steps`' launcher if it is hidden, then bring the card forward in it.
/// Runs under the host's transition guard.
async fn bring_card_forward(
    steps: &impl HostSteps,
    devserver_id: Option<&str>,
) -> Result<(), String> {
    let host = steps.host();
    if !panel_is_visible(host) {
        steps.show().await?;
        if !panel_is_visible(host) {
            return Err("the Computers screen did not show over this window".into());
        }
    }
    steps.bring_card(show_card_js(devserver_id)).await
}

/// The script that hands a launcher page [`SHOW_CARD_EVENT`], naming the
/// devserver whose card goes in front, or `null` for the screen's first card.
fn show_card_js(devserver_id: Option<&str>) -> String {
    format!(
        "window.__chanLauncherHost&&window.__chanLauncherHost.emit({},{});",
        serde_json::json!(SHOW_CARD_EVENT),
        serde_json::json!({ "devserverId": devserver_id }),
    )
}

pub(crate) fn toggle(app: &AppHandle, host: &str) {
    spawn_transition(app, host, !panel_is_visible(host));
}

pub(crate) fn hide(app: &AppHandle, host: &str) {
    spawn_transition(app, host, false);
}

/// Immediately hide `host`'s launcher on the main thread if it is currently
/// showing, without waiting for an animated slide transition.
pub(crate) fn hide_for_host_on_main(app: &AppHandle, host: &str) {
    if !panel_is_visible(host) {
        return;
    }
    let host_window = app.get_webview_window(host);
    hide_now(app, host, host_window.as_ref());
}

/// Immediately hide any covering launcher panel on `host` so an in-page close
/// prompt or raised window is not occluded by the Computers overlay.
pub(crate) fn hide_for_host(app: &AppHandle, host: &str) {
    if !panel_is_visible(host) {
        return;
    }
    let app_for_main = app.clone();
    let host = host.to_string();
    let _ = app.run_on_main_thread(move || {
        hide_for_host_on_main(&app_for_main, &host);
    });
}

/// Drop a host's launcher, giving the host its own webview back first. Runs
/// where the host is hidden in place, so a host shown again shows itself.
pub(crate) fn close_for_host<R: tauri::Runtime>(app: &AppHandle<R>, host: &str) {
    let was_visible = set(&VISIBLE).lock().unwrap().remove(host);
    set(&READY).lock().unwrap().remove(host);
    clear_update_listener(host);
    let host = host.to_string();
    let app_for_main = app.clone();
    let _ = app.run_on_main_thread(move || {
        if was_visible {
            if let Some(window) = app_for_main.get_webview_window(&host) {
                // The page stays alive while its window is hidden in place;
                // left marked, its terminal would skip every resume refocus
                // after the window is shown again.
                let _ = window.eval(stage_js("hostUncovered", 0));
                restore_host(&window);
                crate::titlebar_tabs::launcher_visibility_changed(&window);
            }
        }
        LAUNCHERS.with(|launchers| {
            if let Ok(mut launchers) = launchers.try_borrow_mut() {
                launchers.remove(&host);
                ZOOM_LEVELS.with(|levels| levels.borrow_mut().remove(&host));
            }
        });
        // A launcher dropped with the keyboard reports no loss of it.
        app_for_main
            .state::<Arc<AppState>>()
            .devserver_feed
            .screen_focus(&host, false);
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        GTK_LAYERS.with(|layers| {
            layers.borrow_mut().remove(&host);
        });
    });
}

/// Close every live launcher panel from the main thread by delegating to
/// [`close_for_host`] so title bar and visibility bookkeeping stay in sync.
/// On Windows, defensively registers every live launcher WebView2 instance
/// under the launcher User Data Folder first so flush verification tracks its
/// browser process.
pub(crate) fn close_all_on_main<R: tauri::Runtime>(app: &AppHandle<R>) {
    #[cfg(windows)]
    {
        let tracker = Arc::clone(&app.state::<Arc<AppState>>().close_preflight.webview2);
        LAUNCHERS.with(|launchers| {
            if let Ok(launchers) = launchers.try_borrow() {
                for webview in launchers.values() {
                    crate::close_preflight::webview2_windows::register_wry_webview(
                        &tracker,
                        crate::close_preflight::WebView2Udf::Launcher,
                        webview,
                    );
                }
            }
        });
    }
    let mut hosts: HashSet<String> = LAUNCHERS.with(|launchers| {
        launchers
            .try_borrow()
            .map(|map| map.keys().cloned().collect())
            .unwrap_or_default()
    });
    hosts.extend(set(&VISIBLE).lock().unwrap().iter().cloned());
    for host in hosts {
        close_for_host(app, &host);
    }
}

/// Forget a destroyed host: its launcher goes with it, and a later window that
/// reuses the label hooks its own events afresh.
pub(crate) fn forget_host<R: tauri::Runtime>(app: &AppHandle<R>, host: &str) {
    close_for_host(app, host);
    set(&SYNC_HOOKED).lock().unwrap().remove(host);
}

struct TransitionGuard(String);

impl TransitionGuard {
    fn take(host: &str) -> Option<Self> {
        set(&IN_FLIGHT)
            .lock()
            .unwrap()
            .insert(host.to_string())
            .then(|| Self(host.to_string()))
    }
}

impl Drop for TransitionGuard {
    fn drop(&mut self) {
        set(&IN_FLIGHT).lock().unwrap().remove(&self.0);
    }
}

fn spawn_transition<R: LauncherRuntime>(app: &AppHandle<R>, host: &str, show: bool) {
    let Some(guard) = TransitionGuard::take(host) else {
        tracing::debug!(host, "launcher toggle dropped: a transition is running");
        return;
    };
    let steps = TauriHost {
        app: app.clone(),
        host: host.to_string(),
    };
    tauri::async_runtime::spawn(async move {
        let result = if show {
            steps.show().await.map(|_| ())
        } else {
            <R as LauncherRuntime>::hide(&steps.app, &steps.host).await
        };
        // A load that finished, or a notice latched by a show that found the
        // host contended, during the toggle was left to it.
        drop(guard);
        steps.hand_over().await;
        if let Err(e) = result {
            tracing::warn!(host = %steps.host, show, error = %e, "launcher toggle failed");
        }
    });
}

fn stage_js(stage: &str, start_at: u64) -> String {
    format!("{TRANSITION_JS}\nwindow.__chanLauncherTransition.{stage}({start_at});")
}

async fn eval_host(window: &WebviewWindow, stage: &str, start_at: u64) -> Option<String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let tx = Mutex::new(Some(tx));
    if let Err(e) = window.eval_with_callback(stage_js(stage, start_at), move |value| {
        if let Some(tx) = tx.lock().unwrap().take() {
            let _ = tx.send(value);
        }
    }) {
        tracing::debug!(label = window.label(), stage, error = %e, "transition stage eval failed");
        return None;
    }
    tokio::time::timeout(PRIME_TIMEOUT, rx).await.ok()?.ok()
}

fn valid_focus_color(color: &str) -> bool {
    color.len() == 7
        && color.starts_with('#')
        && color.as_bytes()[1..].iter().all(u8::is_ascii_hexdigit)
}

/// The caller may recolour only the panel belonging to its own host window.
#[tauri::command]
pub(crate) async fn set_launcher_focus_color(
    app: AppHandle,
    window: WebviewWindow,
    color: String,
) -> Result<(), String> {
    if !can_host_panel(window.label()) || !valid_focus_color(&color) {
        return Err("invalid launcher focus colour".into());
    }
    apply_focus_color(&app, window.label(), &color).await
}

/// Whether `host` has its launcher built. Main thread. Compiled everywhere so
/// every platform's build checks it; only the macOS wake repaint calls it.
#[cfg_attr(
    not(target_os = "macos"),
    expect(dead_code, reason = "only the macOS wake repaint reads it")
)]
pub(crate) fn has_launcher(host: &str) -> bool {
    LAUNCHERS.with(|launchers| {
        launchers
            .try_borrow()
            .is_ok_and(|launchers| launchers.contains_key(host))
    })
}

/// Evaluate `script` in `host`'s launcher, when it has one. Main thread.
pub(crate) fn evaluate_in_launcher(host: &str, script: &str) {
    LAUNCHERS.with(|launchers| {
        if let Ok(launchers) = launchers.try_borrow() {
            if let Some(webview) = launchers.get(host) {
                if let Err(e) = webview.evaluate_script(script) {
                    tracing::warn!(host, error = %e, "evaluating a script in the launcher failed");
                }
            }
        }
    });
}

async fn apply_focus_color(app: &AppHandle, host: &str, color: &str) -> Result<(), String> {
    let host = host.to_string();
    let js = format!(
        "document.documentElement.style.setProperty('--launcher-focus-color', {});",
        serde_json::json!(color)
    );
    window_ops::on_main(app, move || {
        LAUNCHERS.with(|launchers| {
            if let Some(webview) = launchers.borrow().get(&host) {
                let _ = webview.evaluate_script(&js);
            }
        });
    })
    .await
}

async fn sync_focus_color(app: &AppHandle, host: &WebviewWindow) {
    if let Some(value) = eval_host(host, "hostFocusColor", 0).await {
        if let Ok(color) = serde_json::from_str::<String>(&value) {
            if valid_focus_color(&color) {
                let _ = apply_focus_color(app, host.label(), &color).await;
            }
        }
    }
}

/// Evaluate a stage in a host's launcher and wait for the page to have run it,
/// bounded by `PRIME_TIMEOUT`.
async fn eval_launcher(app: &AppHandle, host: &str, stage: &str, start_at: u64) -> Option<String> {
    let (tx, rx) = tokio::sync::oneshot::channel::<String>();
    let tx = Mutex::new(Some(tx));
    let js = stage_js(stage, start_at);
    let host = host.to_string();
    let scheduled = app.run_on_main_thread(move || {
        LAUNCHERS.with(|launchers| {
            let Ok(launchers) = launchers.try_borrow() else {
                return;
            };
            if let Some(webview) = launchers.get(&host) {
                let _ = webview.evaluate_script_with_callback(&js, move |value| {
                    if let Some(tx) = tx.lock().unwrap().take() {
                        let _ = tx.send(value);
                    }
                });
            }
        });
    });
    if scheduled.is_ok() {
        return tokio::time::timeout(PRIME_TIMEOUT, rx).await.ok()?.ok();
    }
    None
}

async fn slide_together(app: &AppHandle, host: &WebviewWindow, show: bool) {
    let start_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
        + START_DELAY_MS;
    let deadline = tokio::time::Instant::now() + Duration::from_millis(START_DELAY_MS + SLIDE_MS);
    tokio::join!(
        eval_host(host, if show { "hostOut" } else { "hostIn" }, start_at),
        eval_launcher(
            app,
            host.label(),
            if show { "launcherIn" } else { "launcherOut" },
            start_at
        ),
    );
    tokio::time::sleep_until(deadline).await;
}

async fn show_async(app: &AppHandle, host: &str) -> Result<ShowEnd, String> {
    let host_window = app
        .get_webview_window(host)
        .ok_or_else(|| format!("{host} isn't open"))?;
    show_with(&TauriShow { app, host_window }).await
}

/// The platform's share of one launcher show on its host: the webviews'
/// stages and the main-thread show. [`show_with`] owns their order and what
/// the show answers, so a test stands in for the webviews.
trait ShowSteps {
    /// The host's label.
    fn host(&self) -> &str;
    /// Build the host's launcher if it has none, waiting a bounded while on
    /// a first build's page load.
    async fn ensure_panel(&self) -> Result<(), String>;
    /// Give the launcher the host page's focus colour.
    async fn sync_focus_color(&self);
    /// Run a transition stage in the launcher page and wait, bounded, for its
    /// answer.
    async fn launcher_stage(&self, stage: &str) -> Option<String>;
    /// Run a transition stage in the host page and wait, bounded, for its
    /// answer.
    async fn host_stage(&self, stage: &str) -> Option<String>;
    /// Show the launcher over the host and give it the keyboard; `false` when
    /// the host has no launcher to show.
    async fn show_now(&self) -> Result<bool, String>;
    /// Slide the host out and the launcher in together.
    async fn slide_in(&self);
}

/// The platform's share of what holds a host's transition guard, and of what
/// a launcher page load reports: the show, a card brought forward, and the
/// hand-over of a latched update notice. [`attend`], [`show_card_with`] and
/// [`launcher_load_event`] own the guard and the order, so a test stands in
/// for the webviews.
trait HostSteps {
    /// The host's label.
    fn host(&self) -> &str;
    /// Show the host's launcher through [`show_with`].
    async fn show(&self) -> Result<ShowEnd, String>;
    /// Give the shown launcher the keyboard and evaluate `script` in it.
    async fn bring_card(&self, script: String) -> Result<(), String>;
    /// Run [`hand_over_update_ui`] for the host on the main thread and
    /// answer what it answered; `false` when it could not run there.
    async fn hand_over(&self) -> bool;
    /// Take the latched update notice and emit it to the launchers,
    /// answering whether one was latched. Main thread.
    fn replay_update_ui(&self) -> bool;
}

/// What a host's launcher needs from its runtime beyond Tauri's own surface:
/// the launcher webview a show builds and moves, a hide puts away and a card
/// is evaluated in. The rest of a host's steps is generic over the runtime,
/// so tests run the hand-over of an update notice on the mock runtime.
pub(crate) trait LauncherRuntime: tauri::Runtime {
    /// Show `host`'s launcher through [`show_with`].
    fn show(
        app: &AppHandle<Self>,
        host: &str,
    ) -> impl Future<Output = Result<ShowEnd, String>> + Send;

    /// Hide `host`'s launcher.
    fn hide(app: &AppHandle<Self>, host: &str) -> impl Future<Output = Result<(), String>> + Send;

    /// Give `host`'s shown launcher the keyboard and evaluate `script` in it.
    fn bring_card(
        app: &AppHandle<Self>,
        host: &str,
        script: String,
    ) -> impl Future<Output = Result<(), String>> + Send;
}

impl LauncherRuntime for tauri::Wry {
    fn show(app: &AppHandle, host: &str) -> impl Future<Output = Result<ShowEnd, String>> + Send {
        show_async(app, host)
    }

    fn hide(app: &AppHandle, host: &str) -> impl Future<Output = Result<(), String>> + Send {
        hide_async(app, host)
    }

    fn bring_card(
        app: &AppHandle,
        host: &str,
        script: String,
    ) -> impl Future<Output = Result<(), String>> + Send {
        let host = host.to_string();
        // A screen that was already shown may have lost the keyboard to its
        // host page; the card's focus is only the launcher page's own.
        window_ops::on_main(app, move || {
            reclaim_keyboard(&host);
            evaluate_in_launcher(&host, &script);
        })
    }
}

/// The mock runtime builds no launcher webview, so nothing shows, hides or
/// takes a card on it.
#[cfg(test)]
impl LauncherRuntime for tauri::test::MockRuntime {
    async fn show(_app: &AppHandle<Self>, _host: &str) -> Result<ShowEnd, String> {
        Err("the mock runtime shows no launcher".to_string())
    }

    async fn hide(_app: &AppHandle<Self>, _host: &str) -> Result<(), String> {
        Err("the mock runtime hides no launcher".to_string())
    }

    async fn bring_card(
        _app: &AppHandle<Self>,
        _host: &str,
        _script: String,
    ) -> Result<(), String> {
        Err("the mock runtime has no launcher for a card".to_string())
    }
}

/// [`HostSteps`] on a Tauri host window's launcher.
struct TauriHost<R: tauri::Runtime> {
    app: AppHandle<R>,
    host: String,
}

impl<R: tauri::Runtime> Clone for TauriHost<R> {
    fn clone(&self) -> Self {
        Self {
            app: self.app.clone(),
            host: self.host.clone(),
        }
    }
}

impl<R: LauncherRuntime> HostSteps for TauriHost<R> {
    fn host(&self) -> &str {
        &self.host
    }

    async fn show(&self) -> Result<ShowEnd, String> {
        <R as LauncherRuntime>::show(&self.app, &self.host).await
    }

    async fn bring_card(&self, script: String) -> Result<(), String> {
        R::bring_card(&self.app, &self.host, script).await
    }

    async fn hand_over(&self) -> bool {
        let app = self.app.clone();
        let host = self.host.clone();
        match window_ops::on_main(&self.app, move || {
            start_checked_update_delivery_on_main(&app, &host)
        })
        .await
        {
            Ok(CheckedDeliveryStart::Delivered) => true,
            Ok(CheckedDeliveryStart::NotDelivered) => false,
            Ok(CheckedDeliveryStart::Pending(rx)) => rx.await.unwrap_or(false),
            Err(e) => {
                tracing::debug!(host = %self.host, error = %e, "handing the update notice to the launcher failed");
                false
            }
        }
    }

    fn replay_update_ui(&self) -> bool {
        !matches!(
            start_checked_update_delivery_on_main(&self.app, &self.host),
            CheckedDeliveryStart::NotDelivered
        )
    }
}

/// [`ShowSteps`] on a Tauri host window and its launcher webview.
struct TauriShow<'a> {
    app: &'a AppHandle,
    host_window: WebviewWindow,
}

impl ShowSteps for TauriShow<'_> {
    fn host(&self) -> &str {
        self.host_window.label()
    }

    async fn ensure_panel(&self) -> Result<(), String> {
        ensure_panel(self.app, &self.host_window).await
    }

    async fn sync_focus_color(&self) {
        sync_focus_color(self.app, &self.host_window).await;
    }

    async fn launcher_stage(&self, stage: &str) -> Option<String> {
        eval_launcher(self.app, self.host(), stage, 0).await
    }

    async fn host_stage(&self, stage: &str) -> Option<String> {
        eval_host(&self.host_window, stage, 0).await
    }

    async fn show_now(&self) -> Result<bool, String> {
        let app = self.app.clone();
        let host_window = self.host_window.clone();
        window_ops::on_main(self.app, move || show_now(&app, &host_window)).await
    }

    async fn slide_in(&self) {
        slide_together(self.app, &self.host_window, true).await;
    }
}

/// One launcher show on its host through `steps`, and how it ended.
async fn show_with(steps: &impl ShowSteps) -> Result<ShowEnd, String> {
    steps.ensure_panel().await?;
    steps.sync_focus_color().await;
    steps.launcher_stage("launcherSuspended").await;
    let motion = steps.launcher_stage("motionEnabled").await.as_deref() == Some("true");
    if motion {
        tokio::join!(
            steps.host_stage("hostPrimeOut"),
            steps.launcher_stage("launcherPrimeIn"),
        );
    }
    // Marked before the launcher takes the keyboard, so a host resume between
    // the two cannot hand it back.
    steps.host_stage("hostCovered").await;
    let shown = steps.show_now().await;
    if !matches!(shown, Ok(true)) {
        // No launcher took the keyboard, so nothing covers the host. Priming
        // took the host's pointer, which only the resets give back.
        steps.host_stage("hostUncovered").await;
        if motion {
            steps.launcher_stage("launcherReset").await;
            steps.host_stage("hostReset").await;
        }
        return shown.map(|_| ShowEnd::NotTaken);
    }
    if motion {
        steps.slide_in().await;
        // Make the launcher opaque before restoring the covered host.
        steps.launcher_stage("launcherReset").await;
        steps.host_stage("hostReset").await;
    }
    let answered = steps.launcher_stage("launcherShown").await.is_some();
    if !answered {
        return Ok(ShowEnd::NotAnswered);
    }
    // Read after the answer, so a load and listener subscription that finished
    // during the show count. A latched notice goes from the show's holder once
    // it lets the host go.
    if panel_is_visible(steps.host())
        && document_ready(steps.host())
        && update_listener_token(steps.host()).is_some()
    {
        Ok(ShowEnd::Answered)
    } else {
        Ok(ShowEnd::AwaitingListener)
    }
}

async fn hide_async(app: &AppHandle, host: &str) -> Result<(), String> {
    if !panel_is_visible(host) {
        return Ok(());
    }
    eval_launcher(app, host, "launcherSuspended", 0).await;
    let host_window = app.get_webview_window(host);
    let motion = eval_launcher(app, host, "motionEnabled", 0)
        .await
        .as_deref()
        == Some("true");
    if motion {
        if let Some(host_window) = &host_window {
            // The host must be offscreen before Computers becomes transparent.
            eval_host(host_window, "hostPrimeIn", 0).await;
            eval_launcher(app, host, "launcherPrimeOut", 0).await;
            slide_together(app, host_window, false).await;
        }
    }
    // Unmarked before the hide gives the host's webview the keyboard, so the
    // host's own focus event refocuses its terminal as on any resume.
    if let Some(host_window) = &host_window {
        eval_host(host_window, "hostUncovered", 0).await;
    }
    let app_for_main = app.clone();
    let host_label = host.to_string();
    let host_for_main = host_window.clone();
    window_ops::on_main(app, move || {
        hide_now(&app_for_main, &host_label, host_for_main.as_ref())
    })
    .await?;
    if let Some(host_window) = &host_window {
        eval_host(host_window, "hostReset", 0).await;
    }
    eval_launcher(app, host, "launcherReset", 0).await;
    Ok(())
}

/// Apply visibility to `host`'s launcher webview, focusing only when
/// `set_visible` succeeds. On failure, logs a warning and invokes `revert`
/// (restoring GTK overlay visibility on Linux/FreeBSD), leaving `VISIBLE`
/// unchanged when `show_now` returns `false`.
fn apply_show_visibility<E: std::fmt::Display>(
    host: &str,
    set_visible: impl FnOnce() -> Result<(), E>,
    revert: impl FnOnce(),
    focus: impl FnOnce(),
) -> bool {
    if let Err(err) = set_visible() {
        tracing::warn!(host, error = %err, "showing the launcher webview failed");
        revert();
        return false;
    }
    focus();
    true
}

/// Show a host's launcher over its content and give it the keyboard; `false`
/// when the host has no launcher to show or showing its webview fails. Main
/// thread.
fn show_now(app: &AppHandle, host: &WebviewWindow) -> bool {
    if app.state::<Arc<AppState>>().is_shutdown_admission_sealed() {
        return false;
    }
    let label = host.label().to_string();
    let shown = LAUNCHERS.with(|launchers| {
        let Ok(launchers) = launchers.try_borrow() else {
            return false;
        };
        let Some(webview) = launchers.get(&label) else {
            return false;
        };
        #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
        fit(host, webview);
        #[cfg(any(target_os = "linux", target_os = "freebsd"))]
        swap_gtk(host, webview, true);
        apply_show_visibility(
            &label,
            || webview.set_visible(true),
            || {
                #[cfg(any(target_os = "linux", target_os = "freebsd"))]
                swap_gtk(host, webview, false);
            },
            || {
                let _ = webview.focus();
            },
        )
    });
    if !shown {
        return false;
    }
    set(&VISIBLE).lock().unwrap().insert(label);
    crate::titlebar_tabs::launcher_visibility_changed(host);
    #[cfg(not(target_os = "macos"))]
    sync_launcher_menu(app, host);
    app.state::<Arc<AppState>>().devserver_feed.ping_now();
    true
}

/// Off macOS the launcher carries the only menubar, so the host wears it
/// while its launcher shows, unless the host's title bar holds its page's tab
/// bar (`titlebar_tabs.rs`). That window is frameless: tao answers its
/// `WM_NCCALCSIZE` itself with a client area over the whole frame, never
/// leaving the menubar the room `DefWindowProc` would, so an attached bar
/// would not show. The launcher keeps its own key bridge for the toggle,
/// reload and zoom and there takes the menubar's chords too
/// (`sync_menu_chords`), and the page's bar stays in view above it with the
/// window controls and the menubar's menus. Main thread.
#[cfg(not(target_os = "macos"))]
fn sync_launcher_menu(app: &AppHandle, host: &WebviewWindow) {
    #[cfg(windows)]
    sync_menu_chords(host);
    let wears = panel_is_visible(host.label()) && !crate::titlebar_tabs::in_mode(host);
    if wears == host.menu().is_some() {
        return;
    }
    if wears {
        match crate::build_launcher_menu(app) {
            Ok(menu) => {
                if let Err(e) = host.set_menu(menu) {
                    tracing::warn!(error = %e, "attaching the launcher menu failed");
                }
            }
            Err(e) => tracing::warn!(error = %e, "building the launcher menu failed"),
        }
    } else {
        let _ = host.remove_menu();
    }
    crate::rebuild_window_menu(app);
}

/// Whether the launcher's key bridge carries the menubar's chords
/// ([`MENU_CHORD_ITEMS`]) for its host: only on Windows, for a host whose
/// title bar holds its page's tab bar, which wears no menubar while its
/// launcher shows. Everywhere else the menubar's own accelerators serve them,
/// so the bridge leaves them alone and the desktop refuses them.
fn bridge_serves_menu_chords(windows: bool, in_mode: bool) -> bool {
    windows && in_mode
}

/// [`bridge_serves_menu_chords`] for `host`, read when called.
fn serves_menu_chords(host: &WebviewWindow) -> bool {
    bridge_serves_menu_chords(cfg!(windows), crate::titlebar_tabs::in_mode(host))
}

/// The script that tells a launcher page whether its key bridge claims the
/// menubar's chords.
#[cfg(any(windows, test))]
fn menu_chords_js(serves: bool) -> String {
    format!("{MENU_CHORDS_GLOBAL} = {serves};")
}

/// Tell `host`'s launcher whether its key bridge claims the menubar's chords,
/// on every menubar decision and on every launcher page load, since a reload
/// clears the page's globals. Main thread.
#[cfg(windows)]
fn sync_menu_chords(host: &WebviewWindow) {
    let js = menu_chords_js(serves_menu_chords(host));
    LAUNCHERS.with(|launchers| {
        if let Ok(launchers) = launchers.try_borrow() {
            if let Some(webview) = launchers.get(host.label()) {
                let _ = webview.evaluate_script(&js);
            }
        }
    });
}

/// Hide a host's launcher and hand the keyboard back to the host's own
/// webview. Main thread.
fn hide_now(app: &AppHandle, host: &str, host_window: Option<&WebviewWindow>) {
    set(&VISIBLE).lock().unwrap().remove(host);
    if let Some(host_window) = host_window {
        crate::titlebar_tabs::launcher_visibility_changed(host_window);
    }
    // hide_async uncovered the host before this; a host page load that
    // finished in between re-marked it (host_page_loaded), so uncover again
    // now that the launcher no longer reads as shown.
    if let Some(host_window) = host_window {
        let _ = host_window.eval(stage_js("hostUncovered", 0));
    }
    LAUNCHERS.with(|launchers| {
        if let Ok(launchers) = launchers.try_borrow() {
            if let Some(webview) = launchers.get(host) {
                let _ = webview.set_visible(false);
                #[cfg(target_os = "macos")]
                if let Some(host_window) = host_window {
                    park(host_window, webview);
                }
            }
        }
    });
    // A hidden launcher holds no keyboard, whatever its webview reports.
    app.state::<Arc<AppState>>()
        .devserver_feed
        .screen_focus(host, false);
    let Some(host_window) = host_window else {
        return;
    };
    restore_host(host_window);
    #[cfg(not(target_os = "macos"))]
    {
        let _ = host_window.remove_menu();
        crate::rebuild_window_menu(app);
    }
}

/// Hide the launcher overlay and return keyboard focus to the host.
fn restore_host<R: tauri::Runtime>(host: &WebviewWindow<R>) {
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    LAUNCHERS.with(|launchers| {
        if let Ok(launchers) = launchers.try_borrow() {
            if let Some(webview) = launchers.get(host.label()) {
                swap_gtk(host, webview, false);
            }
        }
    });
    let webview: &tauri::Webview<R> = host.as_ref();
    let _ = webview.set_focus();
}

/// The host's content area as a wry rect, in logical points: from the content
/// area's origin, or from below the band of a window whose title bar hosts
/// its page's tab bar (`titlebar_tabs.rs`). There the content runs under the
/// title bar, and the launcher keeps the bar and the window controls in view
/// as it keeps a normal title bar.
#[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
fn content_bounds(host: &WebviewWindow) -> Option<wry::Rect> {
    let size = host.inner_size().ok()?;
    let scale = host.scale_factor().ok()?;
    #[cfg(any(target_os = "macos", windows))]
    let top = crate::titlebar_tabs::launcher_top_inset(host);
    #[cfg(not(any(target_os = "macos", windows)))]
    let top = 0.0;
    Some(content_rect(size, scale, top))
}

/// The content area below `top` points.
#[cfg(any(not(any(target_os = "linux", target_os = "freebsd")), test))]
fn content_rect(size: tauri::PhysicalSize<u32>, scale: f64, top: f64) -> wry::Rect {
    let logical = size.to_logical::<f64>(scale);
    let top = top.clamp(0.0, logical.height);
    wry::Rect {
        position: wry::dpi::LogicalPosition::new(0.0, top).into(),
        size: wry::dpi::LogicalSize::new(logical.width, logical.height - top).into(),
    }
}

/// The content area below `top` points, placed wholly left of it: the frame a
/// hidden launcher keeps, so no point of the content area is over it whatever
/// size the window takes later, and the launcher page keeps its layout size.
#[cfg(any(target_os = "macos", test))]
fn parked_rect(size: tauri::PhysicalSize<u32>, scale: f64, top: f64) -> wry::Rect {
    let shown = content_rect(size, scale, top);
    let logical = size.to_logical::<f64>(scale);
    wry::Rect {
        position: wry::dpi::LogicalPosition::new(-logical.width, top.clamp(0.0, logical.height))
            .into(),
        size: shown.size,
    }
}

#[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
fn fit(host: &WebviewWindow, webview: &wry::WebView) {
    if let Some(bounds) = content_bounds(host) {
        if let Err(e) = webview.set_bounds(bounds) {
            tracing::warn!(host = host.label(), error = %e, "sizing the launcher failed");
        }
    }
}

/// Move a hidden launcher off the host's content area. On macOS a hidden
/// launcher left over the host's webview takes every drag in the window, so
/// the host's page sees no dragenter or dragover and shows no drop target
/// until the window is rebuilt. `fit` brings it back on show.
#[cfg(target_os = "macos")]
fn park(host: &WebviewWindow, webview: &wry::WebView) {
    let top = crate::titlebar_tabs::launcher_top_inset(host);
    let Some(bounds) = host
        .inner_size()
        .ok()
        .zip(host.scale_factor().ok())
        .map(|(size, scale)| parked_rect(size, scale, top))
    else {
        return;
    };
    if let Err(e) = webview.set_bounds(bounds) {
        tracing::warn!(host = host.label(), error = %e, "parking the launcher failed");
    }
}

/// GTK desktops (Linux and FreeBSD) keep the host beneath the transparent
/// launcher in a GTK overlay.
/// Hide the overlay's box too, so it cannot intercept input while inactive.
#[cfg(any(target_os = "linux", target_os = "freebsd"))]
fn swap_gtk<R: tauri::Runtime>(
    host: &WebviewWindow<R>,
    launcher: &wry::WebView,
    show_launcher: bool,
) {
    use gtk::prelude::*;
    let _ = launcher;
    GTK_LAYERS.with(|layers| {
        if let Some(layer) = layers.borrow().get(host.label()) {
            layer.panel.set_visible(show_launcher);
            if !show_launcher {
                layer.host.grab_focus();
            }
        }
    });
}

/// Re-fit a host's launcher to the host's content area; on macOS a hidden
/// one stays parked off it. Main thread. Besides the host's resize events,
/// the title bar switch (`title_bar_switched`) and a page zoom change call
/// it for a window whose launcher sits below its page's band.
pub(crate) fn sync_for_host(host: &WebviewWindow) {
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    LAUNCHERS.with(|launchers| {
        if let Ok(launchers) = launchers.try_borrow() {
            if let Some(webview) = launchers.get(host.label()) {
                #[cfg(target_os = "macos")]
                if !panel_is_visible(host.label()) {
                    park(host, webview);
                    return;
                }
                fit(host, webview);
            }
        }
    });
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    let _ = host;
}

/// The host's title bar switched to or from hosting its page's tab bar
/// (`titlebar_tabs.rs`): the launcher re-fits, since the content area changes
/// size inside a window frame that does not, and on Windows a shown
/// launcher's menubar goes or comes back with the frame. Main thread.
#[cfg(any(target_os = "macos", windows))]
pub(crate) fn title_bar_switched(host: &WebviewWindow) {
    sync_for_host(host);
    #[cfg(windows)]
    sync_launcher_menu(host.app_handle(), host);
}

/// Give a host's shown launcher the keyboard again. A focus change in the
/// host page makes the host's own webview the window's first responder and
/// leaves the launcher deaf until the next toggle; the window regaining
/// focus and a host page load are the moments to take it back, and so is a
/// title bar menu about to open over it (`titlebar_tabs.rs`). Main thread.
pub(crate) fn reclaim_keyboard(host: &str) {
    if !panel_is_visible(host) {
        return;
    }
    LAUNCHERS.with(|launchers| {
        if let Ok(launchers) = launchers.try_borrow() {
            if let Some(webview) = launchers.get(host) {
                let _ = webview.focus();
            }
        }
    });
}

/// A host page finished loading under a shown launcher: a reload, or the
/// connecting page reaching its live page. The new document carries no mark
/// and its terminal focuses itself on load, so re-mark it and take the
/// keyboard back. Any thread.
pub(crate) fn host_page_loaded(webview: &tauri::Webview) {
    let host = webview.label().to_string();
    if !can_host_panel(&host) {
        return;
    }
    let app = webview.app_handle().clone();
    if let Some(state) = app.try_state::<Arc<AppState>>() {
        if state.has_pending_update_ui_replay() {
            crate::trigger_pending_update_ui_on_visible_host(&app, state.inner());
        }
    }
    if !panel_is_visible(&host) {
        return;
    }
    let _ = webview.eval(stage_js("hostCovered", 0));
    let _ = app.run_on_main_thread(move || reclaim_keyboard(&host));
}

/// The loopback launcher URL and the origin its pages may come from.
fn launcher_target(app: &AppHandle) -> Result<(String, String), String> {
    let state = app.state::<Arc<AppState>>();
    let embedded = state
        .embedded()
        .ok_or_else(|| "embedded local server is unavailable".to_string())?;
    let origin = format!("http://{}", embedded.addr());
    let url = format!("{origin}/?t={}", embedded.launcher_token());
    Ok((url, origin))
}

/// Build the host's launcher if it has none, waiting on the first build for
/// the page to finish loading (bounded by `FIRST_LOAD_TIMEOUT`) so the show
/// never paints an empty webview. A build that times out shows anyway; whether
/// a document has loaded is [`document_ready`]'s answer, not this wait's.
async fn ensure_panel(app: &AppHandle, host: &WebviewWindow) -> Result<(), String> {
    let (url, origin) = launcher_target(app)?;
    let (loaded_tx, loaded_rx) = tokio::sync::oneshot::channel::<()>();
    let loaded_tx = Arc::new(Mutex::new(Some(loaded_tx)));
    let app_for_build = app.clone();
    let host_for_build = host.clone();
    let built = window_ops::on_main(app, move || {
        build_panel(&app_for_build, &host_for_build, url, origin, loaded_tx)
    })
    .await??;
    if built
        && tokio::time::timeout(FIRST_LOAD_TIMEOUT, loaded_rx)
            .await
            .is_err()
    {
        tracing::warn!(
            host = host.label(),
            "launcher page load timed out; showing it anyway"
        );
    }
    Ok(())
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct LauncherHost<'a> {
    window_id: &'a str,
    library_id: Option<&'a str>,
}

fn launcher_host(label: &str) -> LauncherHost<'_> {
    match label.split_once("::") {
        Some((library, window)) => LauncherHost {
            window_id: window,
            library_id: Some(library),
        },
        // Control terminals use their native label as their registry id. Their
        // library changes from the pending devserver id when connection succeeds.
        None => LauncherHost {
            window_id: label,
            library_id: None,
        },
    }
}

/// Build a host's launcher hidden, on the main thread. `false` when the host
/// already has one.
fn build_panel(
    app: &AppHandle,
    host: &WebviewWindow,
    url: String,
    origin: String,
    loaded_tx: Arc<Mutex<Option<tokio::sync::oneshot::Sender<()>>>>,
) -> Result<bool, String> {
    if app.state::<Arc<AppState>>().is_shutdown_admission_sealed() {
        return Err("chan-desktop is shutting down".to_string());
    }
    let label = host.label().to_string();
    let exists = LAUNCHERS.with(|launchers| {
        launchers
            .try_borrow()
            .map(|launchers| launchers.contains_key(&label))
            .unwrap_or(true)
    });
    if exists {
        return Ok(false);
    }
    // A label reused by a new host starts with no loaded launcher document or
    // active update listener.
    set(&READY).lock().unwrap().remove(&label);
    clear_update_listener(&label);
    let page_origin = format!("{origin}/");
    let app_for_ipc = app.clone();
    let host_for_ipc = label.clone();
    let origin_for_ipc = page_origin.clone();
    let app_for_nav = app.clone();
    let origin_for_nav = page_origin.clone();
    let app_for_new = app.clone();
    let app_for_load = app.clone();
    let host_for_load = label.clone();
    let steps_for_load = TauriHost {
        app: app.clone(),
        host: label.clone(),
    };
    // The launcher takes the WireGuard proxy every window takes: on Windows
    // the first webview's proxy is the process's, so every webview must
    // agree, and on Linux the proxy carries the loopback launcher page too.
    let builder = crate::wireguard::with_launcher_proxy(wry::WebViewBuilder::new())
        .with_url(url)
        .with_visible(false)
        .with_transparent(true)
        .with_focused(false)
        .with_devtools(true)
        .with_initialization_script(LAUNCHER_IPC_JS)
        .with_initialization_script(crate::privacy::BRIDGE)
        .with_initialization_script(LAUNCHER_BRIDGE_JS)
        .with_initialization_script(format!(
            "window.__chanLauncherSettled = false; window.__chanLauncherGpuAvailable = {}; window.__CHAN_LAUNCHER_WINDOW__ = {};",
            crate::linux_gui_stack::gpu_available(),
            serde_json::to_string(&launcher_host(&label)).map_err(|e| e.to_string())?
        ))
        .with_ipc_handler(move |request: wry::http::Request<String>| {
            // Only the launcher page itself may speak for the launcher.
            if !request.uri().to_string().starts_with(&origin_for_ipc) {
                tracing::warn!(uri = %request.uri(), "launcher IPC from a foreign page refused");
                return;
            }
            handle_ipc(&app_for_ipc, &host_for_ipc, request.body());
        })
        .with_navigation_handler(move |target: String| {
            if target.starts_with(&origin_for_nav) {
                return true;
            }
            open_externally(&app_for_nav, &target);
            false
        })
        .with_new_window_req_handler(move |target: String, _features| {
            open_externally(&app_for_new, &target);
            wry::NewWindowResponse::Deny
        })
        .with_on_page_load_handler(move |event, _url| {
            // Page load events arrive on the main thread.
            let finished = matches!(event, wry::PageLoadEvent::Finished);
            let settled = launcher_load_event(&steps_for_load, finished);
            if finished {
                if let Some(tx) = loaded_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                // A reload of an already settled panel must resume its wave.
                // During a toggle, show_async owns that handoff instead.
                if settled {
                    let app = app_for_load.clone();
                    let host = host_for_load.clone();
                    tauri::async_runtime::spawn(async move {
                        if let Some(window) = app.get_webview_window(&host) {
                            sync_focus_color(&app, &window).await;
                        }
                        eval_launcher(&app, &host, "launcherShown", 0).await;
                    });
                }
                // A load clears the page's globals, the chord flag with them.
                #[cfg(windows)]
                {
                    let app = app_for_load.clone();
                    let host = host_for_load.clone();
                    let _ = app_for_load.run_on_main_thread(move || {
                        if let Some(window) = app.get_webview_window(&host) {
                            sync_menu_chords(&window);
                        }
                    });
                }
                // The migration summary waits for the first launcher page:
                // its notice has no replay. It is one-shot by construction.
                let state = Arc::clone(&app_for_load.state::<Arc<AppState>>());
                crate::narrate_parked_migration(&app_for_load, &state);
            }
        });
    #[cfg(not(any(target_os = "linux", target_os = "freebsd")))]
    let webview = {
        let bounds =
            content_bounds(host).ok_or_else(|| format!("reading {label}'s content size failed"))?;
        let webview = builder
            .with_bounds(bounds)
            .build_as_child(host)
            .map_err(|e| format!("building the launcher for {label}: {e}"))?;
        // Built hidden, so parked until its first show fits it.
        #[cfg(target_os = "macos")]
        park(host, &webview);
        #[cfg(windows)]
        report_focus(app, &label, &webview);
        #[cfg(windows)]
        crate::close_preflight::webview2_windows::register_wry_webview(
            &app.state::<Arc<AppState>>().close_preflight.webview2,
            crate::close_preflight::WebView2Udf::Launcher,
            &webview,
        );
        webview
    };
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    let webview = {
        use gtk::prelude::*;
        use wry::WebViewBuilderExtUnix;
        let vbox = host
            .default_vbox()
            .map_err(|e| format!("reading {label}'s GTK box: {e}"))?;
        let (position, host_widget) = vbox
            .children()
            .into_iter()
            .enumerate()
            .find(|(_, child)| child.type_().name() == "WebKitWebView")
            .ok_or_else(|| format!("finding {label}'s GTK webview failed"))?;
        let panel = gtk::Box::new(gtk::Orientation::Vertical, 0);
        panel.set_hexpand(true);
        panel.set_vexpand(true);
        let webview = builder
            .build_gtk(&panel)
            .map_err(|e| format!("building the launcher for {label}: {e}"))?;
        let overlay = gtk::Overlay::new();
        overlay.set_hexpand(true);
        overlay.set_vexpand(true);
        vbox.remove(&host_widget);
        overlay.add(&host_widget);
        overlay.add_overlay(&panel);
        vbox.pack_start(&overlay, true, true, 0);
        vbox.reorder_child(&overlay, position as i32);
        overlay.show();
        // Keep tao's window.show() (gtk_widget_show_all) from re-showing a
        // hidden launcher panel over the host page and its dialogs.
        panel.set_no_show_all(true);
        panel.hide();
        GTK_LAYERS.with(|layers| {
            layers.borrow_mut().insert(
                label.clone(),
                GtkLayers {
                    overlay,
                    panel,
                    host: host_widget,
                    parent: vbox,
                    position: position as i32,
                },
            );
        });
        webview
    };
    LAUNCHERS.with(|launchers| {
        launchers.borrow_mut().insert(label.clone(), webview);
    });
    if set(&SYNC_HOOKED).lock().unwrap().insert(label) {
        let host_for_events = host.clone();
        host.on_window_event(move |event| match event {
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                sync_for_host(&host_for_events)
            }
            // The window came back from another application or desktop:
            // whatever its page did meanwhile, a shown launcher keeps the
            // keyboard.
            WindowEvent::Focused(true) => reclaim_keyboard(host_for_events.label()),
            _ => {}
        });
    }
    Ok(true)
}

/// Report the focus of `host`'s launcher to the devserver feeds' pacer, which
/// paces them faster while a window of the desktop has the focus. On Windows
/// tauri-runtime-wry reads a window's focus from its own webview's WebView2
/// controller alone, so the launcher taking the keyboard reads as the window
/// losing the focus, and no gain follows while the launcher holds it: the
/// launcher's controller reports for itself. A hidden or dropped launcher
/// holds no focus (`hide_now`, `close_for_host`). Main thread.
#[cfg(windows)]
fn report_focus(app: &AppHandle, host: &str, webview: &wry::WebView) {
    use webview2_com::FocusChangedEventHandler;
    use wry::WebViewExtWindows;

    let controller = webview.controller();
    for gained in [true, false] {
        let app = app.clone();
        let host_for_event = host.to_string();
        let handler = FocusChangedEventHandler::create(Box::new(move |_, _| {
            app.state::<Arc<AppState>>()
                .devserver_feed
                .screen_focus(&host_for_event, gained);
            Ok(())
        }));
        // The controller holds the handler until it closes with the
        // launcher, so the token that would remove it early is not kept.
        let mut token: i64 = 0;
        // SAFETY: a COM call on the launcher's live controller, on the main
        // thread that created it, with a handler it keeps a reference to.
        let attached = unsafe {
            if gained {
                controller.add_GotFocus(&handler, &mut token)
            } else {
                controller.add_LostFocus(&handler, &mut token)
            }
        };
        if let Err(e) = attached {
            tracing::warn!(host, gained, error = %e, "watching the launcher's focus failed");
        }
    }
}

fn open_externally(app: &AppHandle, target: &str) {
    if target.starts_with("https://") || target.starts_with("http://") {
        if let Err(e) = crate::external_open::open(app, target) {
            tracing::warn!(url = %target, error = %e, "opening a launcher link failed");
        }
    }
}

/// A command the launcher page's desktop module or key bridge may invoke.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LauncherCommand {
    PrivacySettings,
    RequestAppQuit,
    RestartAfterUpdate,
    TogglePanel,
    Reload,
    Zoom(ZoomAction),
    /// A launcher menubar item, by id, from its chord in the key bridge.
    MenuItem(&'static str),
}

impl LauncherCommand {
    pub(crate) fn parse(cmd: &str) -> Option<Self> {
        match cmd {
            "privacy_settings" => Some(Self::PrivacySettings),
            "request_app_quit" => Some(Self::RequestAppQuit),
            "restart_desktop_after_update" => Some(Self::RestartAfterUpdate),
            "toggle_launcher_panel" => Some(Self::TogglePanel),
            "reload_window" => Some(Self::Reload),
            "zoom_in" => Some(Self::Zoom(ZoomAction::In)),
            "zoom_out" => Some(Self::Zoom(ZoomAction::Out)),
            "zoom_reset" => Some(Self::Zoom(ZoomAction::Reset)),
            _ => MENU_CHORD_ITEMS
                .into_iter()
                .find(|item| *item == cmd)
                .map(Self::MenuItem),
        }
    }
}

#[derive(Deserialize)]
struct IpcMessage {
    #[serde(default)]
    id: u64,
    #[serde(default, rename = "docToken")]
    doc_token: String,
    cmd: String,
    #[serde(default)]
    event: Option<String>,
}

fn settle_ipc_js(doc_token: &str, id: u64, ok: bool, value_json: &str) -> String {
    let encoded_token = serde_json::to_string(doc_token).unwrap_or_else(|_| "\"\"".to_string());
    format!(
        "window.__chanLauncherHost&&window.__chanLauncherHost.settle({encoded_token},{id},{ok},{value_json});"
    )
}

fn deliver_settle_on_main<R: tauri::Runtime>(app: &AppHandle<R>, host: &str, js: &str) {
    #[cfg(test)]
    if let Some(sink) = app.try_state::<TestLauncherSink>() {
        (sink.0)(js);
    }
    #[cfg(not(test))]
    let _ = app;
    LAUNCHERS.with(|launchers| {
        if let Ok(launchers) = launchers.try_borrow() {
            if let Some(webview) = launchers.get(host) {
                let _ = webview.evaluate_script(js);
            }
        }
    });
}

/// Guarantees an asynchronous launcher RPC settles exact-once on its originating
/// document token, defaulting to `cancelled` if the task drops or unwinds early.
struct LauncherReplyGuard<R: tauri::Runtime = tauri::Wry> {
    app: AppHandle<R>,
    host_label: String,
    doc_token: String,
    id: u64,
    settled: bool,
}

impl<R: tauri::Runtime> LauncherReplyGuard<R> {
    fn new(app: AppHandle<R>, host_label: String, doc_token: String, id: u64) -> Self {
        Self {
            app,
            host_label,
            doc_token,
            id,
            settled: false,
        }
    }

    fn settle(&mut self, outcome: crate::close_preflight::UpdateRestartOutcome) {
        if self.settled {
            return;
        }
        self.settled = true;
        let value_json = serde_json::to_string(&outcome)
            .unwrap_or_else(|_| "{\"outcome\":\"cancelled\"}".to_string());
        let js = settle_ipc_js(&self.doc_token, self.id, true, &value_json);
        let app_for_main = self.app.clone();
        let host_label = self.host_label.clone();
        let _ = self.app.run_on_main_thread(move || {
            deliver_settle_on_main(&app_for_main, &host_label, &js);
        });
    }
}

impl<R: tauri::Runtime> Drop for LauncherReplyGuard<R> {
    fn drop(&mut self) {
        if !self.settled {
            self.settle(crate::close_preflight::UpdateRestartOutcome::Cancelled);
        }
    }
}

/// Check synchronous preconditions before spawning the async update-restart
/// shutdown preflight, leaving any staged Windows update untouched until
/// shutdown commits.
fn check_update_restart_preconditions(app: &AppHandle) -> Result<(), String> {
    #[cfg(windows)]
    {
        if let Some(message) = crate::windows_devserver_daemon_refusal(
            chan::self_managed_devserver_pid(),
            &chan::self_managed_live_shim_scan(),
        ) {
            return Err(message);
        }
        let state = app.state::<Arc<AppState>>();
        if state.pending_update.lock().unwrap().is_none() {
            return Err(
                "no downloaded update is staged; relaunch chan-desktop to check again".to_string(),
            );
        }
        Ok(())
    }
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        let _ = app;
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux", windows)))]
    {
        let _ = app;
        Err(format!(
            "desktop self-upgrade is not supported on {}",
            std::env::consts::OS
        ))
    }
}

fn zoom_panel(host: &str, action: ZoomAction) -> Result<(), String> {
    LAUNCHERS.with(|launchers| {
        let launchers = launchers
            .try_borrow()
            .map_err(|e| format!("accessing launcher for zoom: {e}"))?;
        let webview = launchers.get(host).ok_or("launcher is not open")?;
        ZOOM_LEVELS.with(|levels| {
            let mut levels = levels.borrow_mut();
            let next = action.next(levels.get(host).copied().unwrap_or(1.0));
            webview
                .zoom(next)
                .map_err(|e| format!("setting launcher zoom: {e}"))?;
            levels.insert(host.to_string(), next);
            Ok(())
        })
    })
}

/// Handle launcher event-listener lifecycle notifications sent by
/// `launcher_ipc.js` before command dispatch. Returns `true` when `message`
/// was a subscription control message (which carries `id: 0` and expects no
/// `settle` reply). Main thread.
fn handle_event_subscription_ipc<R: tauri::Runtime>(
    app: &AppHandle<R>,
    host: &str,
    message: &IpcMessage,
) -> bool {
    match message.cmd.as_str() {
        "__chan_launcher_event_subscribed" => {
            if message.event.as_deref().is_some_and(|event| {
                register_update_listener_event(host, &message.doc_token, event)
            }) && launcher_ready_for_update(host)
            {
                let _ = start_checked_update_delivery_on_main(app, host);
            }
            true
        }
        "__chan_launcher_event_unsubscribed" => {
            if let Some(event) = message.event.as_deref() {
                unregister_update_listener_event(host, &message.doc_token, event);
            }
            true
        }
        _ => false,
    }
}

/// Answer one launcher invoke. Main thread (wry calls the IPC handler there).
fn handle_ipc(app: &AppHandle, host: &str, body: &str) {
    let Ok(message) = serde_json::from_str::<IpcMessage>(body) else {
        tracing::warn!(host, "unreadable launcher IPC message");
        return;
    };
    if handle_event_subscription_ipc(app, host, &message) {
        return;
    }
    let result = match LauncherCommand::parse(&message.cmd) {
        Some(LauncherCommand::PrivacySettings) => {
            let state = app.state::<std::sync::Arc<crate::AppState>>();
            let result = crate::privacy::read(&state.store);
            let (ok, value) = match result {
                Ok(settings) => (true, serde_json::json!(settings)),
                Err(error) => (false, serde_json::json!(error)),
            };
            let js = settle_ipc_js(&message.doc_token, message.id, ok, &value.to_string());
            deliver_settle_on_main(app, host, &js);
            return;
        }
        Some(LauncherCommand::RequestAppQuit) => {
            crate::request_quit(app);
            Ok(())
        }
        Some(LauncherCommand::RestartAfterUpdate) => {
            if let Err(error) = check_update_restart_preconditions(app) {
                Err(error)
            } else {
                let mut guard = LauncherReplyGuard::new(
                    app.clone(),
                    host.to_string(),
                    message.doc_token,
                    message.id,
                );
                let app_for_restart = app.clone();
                let (reply_tx, reply_rx) =
                    tokio::sync::oneshot::channel::<crate::close_preflight::UpdateRestartOutcome>();
                tauri::async_runtime::spawn(async move {
                    crate::request_update_restart_from_launcher(app_for_restart, reply_tx);
                    let outcome = reply_rx
                        .await
                        .unwrap_or(crate::close_preflight::UpdateRestartOutcome::Cancelled);
                    guard.settle(outcome);
                });
                return;
            }
        }
        Some(LauncherCommand::TogglePanel) => {
            hide(app, host);
            Ok(())
        }
        Some(LauncherCommand::Reload) => LAUNCHERS.with(|launchers| {
            launchers
                .try_borrow()
                .ok()
                .and_then(|launchers| launchers.get(host).map(|webview| webview.reload()))
                .unwrap_or(Ok(()))
                .map_err(|e| e.to_string())
        }),
        Some(LauncherCommand::Zoom(action)) => zoom_panel(host, action),
        // A chord the menubar's accelerator serves wherever the window wears
        // one; only a window without runs the item for the bridge, so a chord
        // never runs twice.
        Some(LauncherCommand::MenuItem(id)) => {
            if app
                .get_webview_window(host)
                .is_some_and(|window| serves_menu_chords(&window))
            {
                crate::run_menu_item(app, id, Some(host));
                Ok(())
            } else {
                Err(format!("the menubar carries {id} for {host}"))
            }
        }
        None => Err(format!("{} is not available in the launcher", message.cmd)),
    };
    let (ok, value) = match result {
        Ok(()) => (true, serde_json::Value::Null),
        Err(e) => (false, serde_json::Value::String(e)),
    };
    let js = settle_ipc_js(&message.doc_token, message.id, ok, &value.to_string());
    deliver_settle_on_main(app, host, &js);
}

#[cfg(test)]
mod tests {
    #[test]
    fn launcher_focus_color_accepts_only_canonical_hex() {
        for color in ["#388bfd", "#22C55E", "#ff5fb7"] {
            assert!(super::valid_focus_color(color));
        }
        for color in ["", "red", "#abc", "#1234567", "#12zz56", "';alert(1)"] {
            assert!(!super::valid_focus_color(color));
        }
    }

    use super::*;

    #[test]
    fn launcher_host_identifies_registry_windows_across_libraries() {
        for (label, library, window) in [
            ("local::w-1", Some("local"), "w-1"),
            ("lib-ab12::w-1", Some("lib-ab12"), "w-1"),
            ("control-terminal-ds-1", None, "control-terminal-ds-1"),
        ] {
            assert_eq!(
                serde_json::to_value(launcher_host(label)).unwrap(),
                serde_json::json!({ "windowId": window, "libraryId": library })
            );
        }
    }

    #[test]
    fn every_spa_window_hosts_a_launcher() {
        for host in ["local::w-1", "lib-ab12::w-7", "control-terminal-ds-1"] {
            assert!(can_host_panel(host));
            assert_eq!(
                toggle_target(Some(host)),
                ToggleTarget::TogglePanelOf(host.into())
            );
        }
        assert!(!can_host_panel("about"));
        assert_eq!(toggle_target(Some("about")), ToggleTarget::OpenTerminal);
        assert_eq!(toggle_target(None), ToggleTarget::OpenTerminal);
    }

    #[test]
    fn content_rect_is_in_points_on_every_scale() {
        let rect = content_rect(tauri::PhysicalSize::new(2400, 1600), 2.0, 0.0);
        assert_eq!(rect.size, wry::dpi::LogicalSize::new(1200.0, 800.0).into());
        assert_eq!(
            rect.position,
            wry::dpi::LogicalPosition::new(0.0, 0.0).into()
        );
        let rect = content_rect(tauri::PhysicalSize::new(1280, 720), 1.0, 0.0);
        assert_eq!(rect.size, wry::dpi::LogicalSize::new(1280.0, 720.0).into());
    }

    /// A window whose title bar hosts its page's tab bar keeps that band in
    /// view: the launcher starts below it and fills the rest.
    #[test]
    fn the_launcher_sits_below_a_title_bar_band() {
        let rect = content_rect(tauri::PhysicalSize::new(2400, 1600), 2.0, 38.0);
        assert_eq!(
            rect.position,
            wry::dpi::LogicalPosition::new(0.0, 38.0).into()
        );
        assert_eq!(rect.size, wry::dpi::LogicalSize::new(1200.0, 762.0).into());
        // A band taller than the window leaves an empty launcher, never a
        // negative one.
        let rect = content_rect(tauri::PhysicalSize::new(400, 300), 1.0, 500.0);
        assert_eq!(rect.size, wry::dpi::LogicalSize::new(400.0, 0.0).into());
    }

    #[test]
    fn a_parked_launcher_keeps_its_size_and_never_overlaps_the_content() {
        for (size, scale, top) in [
            (tauri::PhysicalSize::new(2400, 1600), 2.0, 0.0),
            (tauri::PhysicalSize::new(1280, 720), 1.0, 0.0),
            (tauri::PhysicalSize::new(2400, 1600), 2.0, 38.0),
        ] {
            let content = content_rect(size, scale, top);
            let parked = parked_rect(size, scale, top);
            assert_eq!(parked.size, content.size);
            let logical = size.to_logical::<f64>(scale);
            assert_eq!(
                parked.position,
                wry::dpi::LogicalPosition::new(-logical.width, top).into()
            );
            // Its right edge is the content's left edge, so a window of any
            // later width still has no point over it.
            let wry::dpi::Position::Logical(at) = parked.position else {
                panic!("parked position is logical");
            };
            assert_eq!(at.x + logical.width, 0.0);
        }
    }

    #[test]
    fn stage_budgets_match_the_transition_script() {
        // The Rust side sleeps these between stages; the script's literals
        // are the animation lengths they cover.
        assert!(TRANSITION_JS.contains(&format!("const SLIDE_MS = {SLIDE_MS};")));
        for stage in [
            "hostCovered",
            "hostUncovered",
            "hostOut",
            "hostPrimeOut",
            "hostReset",
            "hostPrimeIn",
            "hostIn",
            "launcherPrimeIn",
            "launcherPrimeOut",
            "launcherIn",
            "launcherOut",
            "launcherReset",
        ] {
            assert!(
                TRANSITION_JS.contains(&format!("    {stage}(")),
                "launcher_transition.js must define {stage}"
            );
        }
    }

    #[test]
    fn transition_selectors_are_the_pages_own() {
        // Both cards use their mount node; pages without one use body.
        const WORKSPACE_HTML: &str = include_str!("../../../web/packages/workspace-app/index.html");
        const LAUNCHER_HTML: &str = include_str!("../../../web/packages/launcher/index.html");
        assert!(TRANSITION_JS.contains("getElementById('app')"));
        assert!(WORKSPACE_HTML.contains("<div id=\"app\"></div>"));
        assert!(LAUNCHER_HTML.contains("<div id=\"app\"></div>"));
    }

    #[test]
    fn the_covered_marker_is_the_one_the_terminal_reads() {
        // The host page's terminal skips its resume refocus on this root
        // attribute, and the window tab bar hides its contents on it, both
        // through the page's keyboard owner module; both sides spell it from
        // one constant each.
        const KEYBOARD_OWNER: &str =
            include_str!("../../../web/packages/workspace-app/src/state/keyboardOwner.svelte.ts");
        const TERMINAL_TAB: &str =
            include_str!("../../../web/packages/workspace-app/src/components/TerminalTab.svelte");
        const WINDOW_TAB_BAR: &str =
            include_str!("../../../web/packages/workspace-app/src/components/WindowTabBar.svelte");
        assert!(TRANSITION_JS.contains("const COVERED = 'data-launcher-shown';"));
        assert!(TRANSITION_JS
            .contains("hostCovered() { document.documentElement.setAttribute(COVERED, ''); }"));
        assert!(TRANSITION_JS
            .contains("hostUncovered() { document.documentElement.removeAttribute(COVERED); }"));
        assert!(
            KEYBOARD_OWNER.contains("export const LAUNCHER_SHOWN_ATTR = \"data-launcher-shown\";")
        );
        assert!(
            KEYBOARD_OWNER.contains("document.documentElement.hasAttribute(LAUNCHER_SHOWN_ATTR)")
        );
        assert!(TERMINAL_TAB.contains("from \"../state/keyboardOwner.svelte\";"));
        assert!(TERMINAL_TAB.contains("if (launcherShownOverWindow()) return;"));
        assert!(KEYBOARD_OWNER.contains("attributeFilter: [LAUNCHER_SHOWN_ATTR]"));
        assert!(WINDOW_TAB_BAR.contains("$derived(launcherCovers())"));
    }

    #[test]
    fn every_end_of_a_shown_launcher_uncovers_its_host() {
        // A host left marked skips its terminal's resume refocus with no
        // launcher over it, until the next toggle. The marker goes with the
        // hide, with a launcher dropped while its host is hidden in place,
        // and with a show that gave the launcher no keyboard.
        const SOURCE: &str = include_str!("launcher_panel.rs");
        let body = |head: &str| {
            let (_, rest) = SOURCE.split_once(head).expect("the function exists");
            rest.split_once("\n}\n")
                .expect("it ends at a column-0 brace")
                .0
        };
        let hide = body("\nasync fn hide_async(");
        assert!(hide.contains("eval_host(host_window, \"hostUncovered\", 0)"));
        let close = body("\npub(crate) fn close_for_host<");
        assert!(close.contains("stage_js(\"hostUncovered\", 0)"));
        let show = body("\nasync fn show_with(");
        let covered = show
            .find("\"hostCovered\"")
            .expect("the show marks the host");
        let uncovered = show
            .find("\"hostUncovered\"")
            .expect("a show that did not happen unmarks it");
        assert!(covered < uncovered);
        assert!(show.contains("if !matches!(shown, Ok(true))"));
    }

    #[test]
    fn a_shown_launcher_asks_every_devserver_feed_for_a_ping() {
        // The Computers screen shows each card's connection face fresh: a
        // launcher that took the keyboard asks the feeds for one ping, and a
        // show that did not happen asks for none.
        const SOURCE: &str = include_str!("launcher_panel.rs");
        let (_, rest) = SOURCE
            .split_once("\nfn show_now(")
            .expect("the function exists");
        let show = rest
            .split_once("\n}\n")
            .expect("it ends at a column-0 brace")
            .0;
        let ping = show
            .find("devserver_feed.ping_now()")
            .expect("the show asks the feeds for a ping");
        let unshown = show.find("return false;").expect("a show can fail");
        assert!(
            unshown < ping,
            "a show that did not happen asked for a ping"
        );
    }

    #[test]
    fn a_launcher_reports_its_own_focus_on_windows_and_none_once_hidden() {
        // On Windows a window's focus is read from its own webview's WebView2
        // controller, so a launcher holding the keyboard reads as a window
        // without the focus unless the launcher's controller reports for
        // itself. A hidden or dropped launcher holds no focus, whatever its
        // controller reported last.
        const SOURCE: &str = include_str!("launcher_panel.rs");
        let body = |head: &str| {
            let (_, rest) = SOURCE.split_once(head).expect("the function exists");
            rest.split_once("\n}\n")
                .expect("it ends at a column-0 brace")
                .0
        };
        let build = body("\nfn build_panel(");
        assert!(build.contains("#[cfg(windows)]\n        report_focus(app, &label, &webview);"));
        let report = body("\nfn report_focus(");
        let at = |needle: &str| {
            report
                .find(needle)
                .expect("the launcher watches both edges")
        };
        let gain = at("if gained {");
        let got = at("controller.add_GotFocus(&handler, &mut token)");
        let loss = at("} else {");
        let lost = at("controller.add_LostFocus(&handler, &mut token)");
        assert!(
            gain < got && got < loss && loss < lost,
            "a gain is watched by add_GotFocus and a loss by add_LostFocus"
        );
        assert!(report.contains(".screen_focus(&host_for_event, gained)"));
        let hide = body("\nfn hide_now(");
        let hidden = hide
            .find("webview.set_visible(false)")
            .expect("the hide hides the launcher");
        let cleared = hide
            .find(".screen_focus(host, false)")
            .expect("a hidden launcher holds no focus");
        assert!(hidden < cleared);
        let close = body("\npub(crate) fn close_for_host<");
        let dropped = close
            .find("launchers.remove(&host)")
            .expect("the close drops the launcher");
        let cleared = close
            .find(".screen_focus(&host, false)")
            .expect("a dropped launcher holds no focus");
        assert!(dropped < cleared);
    }

    #[test]
    fn a_shown_launcher_takes_the_keyboard_back_when_its_window_or_host_page_comes_back() {
        // A focus change in the host page makes its webview the window's
        // first responder. The launcher takes the keyboard back when the
        // window regains focus, and when a host page load finishes, since
        // the new document boots without the mark: re-marked, then focused.
        const SOURCE: &str = include_str!("launcher_panel.rs");
        const MAIN: &str = include_str!("main.rs");
        let body = |head: &str| {
            let (_, rest) = SOURCE.split_once(head).expect("the function exists");
            rest.split_once("\n}\n")
                .expect("it ends at a column-0 brace")
                .0
        };
        let hook = body("\nfn build_panel(");
        assert!(hook
            .contains("WindowEvent::Focused(true) => reclaim_keyboard(host_for_events.label())"));
        let reclaim = body("\npub(crate) fn reclaim_keyboard(");
        assert!(reclaim.contains("if !panel_is_visible(host)"));
        assert!(reclaim.contains("webview.focus()"));
        let loaded = body("\npub(crate) fn host_page_loaded(");
        let marked = loaded
            .find("stage_js(\"hostCovered\", 0)")
            .expect("the load re-marks the host");
        let reclaimed = loaded
            .find("reclaim_keyboard(&host)")
            .expect("and takes the keyboard back");
        assert!(marked < reclaimed);
        // A hide that raced such a load uncovers the host again once the
        // launcher no longer reads as shown.
        let hide = body("\nfn hide_now(");
        let unshown = hide
            .find("remove(host)")
            .expect("the hide unlists the launcher");
        let uncovered = hide
            .find("stage_js(\"hostUncovered\", 0)")
            .expect("and uncovers the host after that");
        assert!(unshown < uncovered);
        assert!(MAIN.contains("launcher_panel::host_page_loaded(webview)"));
        assert!(MAIN.contains("PageLoadEvent::Finished"));
    }

    #[test]
    fn one_transition_per_host_at_a_time() {
        let first = TransitionGuard::take("local::w-guard").expect("first take");
        assert!(TransitionGuard::take("local::w-guard").is_none());
        assert!(TransitionGuard::take("local::w-other").is_some());
        drop(first);
        assert!(TransitionGuard::take("local::w-guard").is_some());
    }

    /// The invoke names in a source: `tauriInvoke("...")` or
    /// `tauriInvoke<T>("...")` calls in the SPA's desktop module, and
    /// `invoke('...'` calls in the key bridge.
    fn invoked(src: &str, needle: &str, quote: char) -> Vec<String> {
        src.match_indices(needle)
            .filter_map(|(at, _)| {
                let rest = &src[at + needle.len()..];
                rest.split_once(quote).map(|(name, _)| name.to_string())
            })
            .collect()
    }

    fn spa_tauri_invokes(src: &str) -> Vec<String> {
        let mut commands = Vec::new();
        for (at, _) in src.match_indices("tauriInvoke") {
            let rest = &src[at + "tauriInvoke".len()..];
            let rest = match rest.strip_prefix('<') {
                Some(generics) => match generics.find(">(") {
                    Some(close) => &generics[close + 1..],
                    None => continue,
                },
                None => rest,
            };
            let Some(args) = rest.strip_prefix('(') else {
                continue;
            };
            let Some(quoted) = args.trim_start().strip_prefix('"') else {
                continue;
            };
            let Some((name, _)) = quoted.split_once('"') else {
                continue;
            };
            commands.push(name.to_string());
        }
        commands
    }

    #[test]
    fn the_launcher_ipc_answers_every_invoke_the_launcher_makes() {
        const LAUNCHER_DESKTOP_TS: &str =
            include_str!("../../../web/packages/launcher/src/api/desktop.ts");
        const MOBILE_ONLY_LAUNCHER_COMMANDS: &[&str] =
            &["native_vocabulary", "mobile_recover_connection"];
        let spa = spa_tauri_invokes(LAUNCHER_DESKTOP_TS);
        // Parser honesty: both plain and generic tauriInvoke calls parse into
        // this exact list; the function definition line takes a parameter name,
        // not a quoted literal, so only real calls are found.
        assert_eq!(
            spa,
            vec![
                "toggle_launcher_panel",
                "native_vocabulary",
                "mobile_recover_connection",
                "reload_window",
                "restart_desktop_after_update",
                "request_app_quit"
            ],
            "the launcher's invoke vocabulary changed; teach LauncherCommand the new command",
        );
        for command in MOBILE_ONLY_LAUNCHER_COMMANDS {
            assert!(
                spa.iter().any(|entry| entry == command),
                "mobile-only launcher command `{command}` is no longer invoked by launcher desktop.ts",
            );
            assert_eq!(
                LauncherCommand::parse(command),
                None,
                "mobile-only launcher command `{command}` is answered by desktop LauncherCommand; remove the stale exclusion",
            );
        }
        let bridge = invoked(LAUNCHER_BRIDGE_JS, "invoke('", '\'');
        assert_eq!(
            bridge,
            vec![
                "reload_window",
                "toggle_launcher_panel",
                "zoom_in",
                "zoom_out",
                "zoom_reset"
            ]
        );
        for command in spa
            .iter()
            .filter(|cmd| !MOBILE_ONLY_LAUNCHER_COMMANDS.contains(&cmd.as_str()))
            .chain(bridge.iter())
        {
            assert!(
                LauncherCommand::parse(command).is_some(),
                "the launcher invokes `{command}` but the in-window IPC does not answer it",
            );
        }
        assert_eq!(LauncherCommand::parse("open_devtools"), None);
        assert_eq!(LauncherCommand::parse("probe_url"), None);
    }

    /// The bridge carries the launcher menubar's own chords by the ids of
    /// the items they run, each only while the desktop says the window wears
    /// no menubar.
    #[test]
    fn the_bridge_carries_the_menubar_chords_by_item_id() {
        let named = invoked(LAUNCHER_BRIDGE_JS, "return '", '\'');
        assert_eq!(
            named, MENU_CHORD_ITEMS,
            "the bridge's chords name these items"
        );
        for id in MENU_CHORD_ITEMS {
            assert_eq!(
                LauncherCommand::parse(id),
                Some(LauncherCommand::MenuItem(id))
            );
        }
        assert_eq!(LauncherCommand::parse("app-new-window"), None);
        assert_eq!(LauncherCommand::parse("view-toggle-launcher"), None);
        assert!(LAUNCHER_BRIDGE_JS
            .contains("if (window.__chanLauncherMenuChords !== true) return null;"));
        assert_eq!(MENU_CHORDS_GLOBAL, "window.__chanLauncherMenuChords");
        assert_eq!(
            menu_chords_js(true),
            "window.__chanLauncherMenuChords = true;"
        );
        assert_eq!(
            menu_chords_js(false),
            "window.__chanLauncherMenuChords = false;"
        );
    }

    /// Each chord is the accelerator of the menubar item it runs.
    #[test]
    fn each_bridge_chord_is_its_menubar_items_accelerator() {
        const MAIN: &str = include_str!("main.rs");
        let (_, submenu) = MAIN
            .split_once("\npub(crate) fn launcher_submenu(")
            .expect("the launcher menubar's builder");
        let submenu = submenu
            .split_once("\n}\n")
            .expect("it ends at a column-0 brace")
            .0;
        for (id, accelerator, chord) in [
            (
                "app-new-terminal",
                "CmdOrCtrl+Shift+T",
                "if (key === 't' && e.shiftKey && !e.altKey) return 'app-new-terminal';",
            ),
            (
                "app-close-window",
                "CmdOrCtrl+Alt+W",
                "if (key === 'w' && e.altKey && !e.shiftKey) return 'app-close-window';",
            ),
            (
                "chan-quit",
                "CmdOrCtrl+Q",
                "if (key === 'q' && !e.shiftKey && !e.altKey) return 'chan-quit';",
            ),
        ] {
            let (_, item) = submenu
                .split_once(&format!("MenuItemBuilder::with_id(\"{id}\""))
                .unwrap_or_else(|| panic!("the menubar has {id}"));
            let item = item.split_once(".build(app)").expect("the item is built").0;
            assert!(
                item.contains(&format!(".accelerator(\"{accelerator}\")")),
                "{id} is {accelerator} in the menubar"
            );
            assert!(
                LAUNCHER_BRIDGE_JS.contains(chord),
                "{id} is {accelerator} in the bridge"
            );
        }
        assert!(
            LAUNCHER_BRIDGE_JS.contains("if (!e.ctrlKey || e.metaKey || e.repeat) return null;")
        );
    }

    /// Only a Windows window in the mode, which wears no menubar while its
    /// launcher shows, has its chords served by the bridge; everywhere else
    /// the menubar's accelerators serve them and a bridge invoke is refused,
    /// so no chord runs twice.
    #[test]
    fn only_a_window_without_a_menubar_has_the_bridge_serve_its_chords() {
        assert!(bridge_serves_menu_chords(true, true));
        assert!(!bridge_serves_menu_chords(true, false));
        assert!(!bridge_serves_menu_chords(false, true));
        assert!(!bridge_serves_menu_chords(false, false));
    }

    /// The bridge hears the desktop's decision on every menubar decision and
    /// after every launcher page load, and the desktop checks it again
    /// before it runs an item. Pinned in the source because each needs a
    /// live Windows window.
    #[test]
    fn the_chord_decision_reaches_the_bridge_and_gates_the_item() {
        const SOURCE: &str = include_str!("launcher_panel.rs");
        let (production, _) = SOURCE
            .split_once("\n#[cfg(test)]\nmod tests {")
            .expect("the test module separates the production code");
        let body = |head: &str| {
            let (_, rest) = production.split_once(head).expect("the function exists");
            rest.split_once("\n}\n")
                .expect("it ends at a column-0 brace")
                .0
        };
        let menu = body("\nfn sync_launcher_menu(");
        let told = menu
            .find("sync_menu_chords(host);")
            .expect("the menubar decision tells the bridge");
        let decided = menu
            .find("if wears == host.menu().is_some()")
            .expect("before the early return");
        assert!(told < decided);
        let sync = body("\nfn sync_menu_chords(");
        assert!(sync.contains("menu_chords_js(serves_menu_chords(host))"));
        let build = body("\nfn build_panel(");
        let loaded = build
            .split_once("wry::PageLoadEvent::Finished")
            .expect("the page load hook")
            .1;
        assert!(loaded.contains("sync_menu_chords(&window);"));
        let ipc = body("\nfn handle_ipc(");
        let (_, item) = ipc
            .split_once("Some(LauncherCommand::MenuItem(id)) =>")
            .expect("the IPC answers a menubar item");
        let gate = item
            .find("serves_menu_chords(&window)")
            .expect("the item runs only where the bridge serves it");
        let run = item
            .find("crate::run_menu_item(app, id, Some(host));")
            .expect("as the menubar runs it, for the window the chord came from");
        assert!(gate < run);
    }

    #[test]
    fn every_event_the_launcher_listens_to_reaches_it() {
        const LAUNCHER_APP: &str = include_str!("../../../web/packages/launcher/src/App.svelte");
        const MOBILE_ONLY_LAUNCHER_EVENTS: &[&str] = &["mobile-recovery-state"];
        let mut listened: Vec<String> = LAUNCHER_APP
            .match_indices("onTauriEvent")
            .skip(1) // the import line
            .filter_map(|(at, _)| {
                let rest = &LAUNCHER_APP[at..];
                let open = rest.find('"')?;
                let name = &rest[open + 1..];
                name.split_once('"').map(|(name, _)| name.to_string())
            })
            .collect();
        listened.extend(invoked(crate::privacy::BRIDGE, "listen('", '\''));
        listened.sort();
        for event in MOBILE_ONLY_LAUNCHER_EVENTS {
            assert!(
                listened.iter().any(|entry| entry == event),
                "mobile-only launcher event `{event}` is no longer subscribed in launcher App.svelte",
            );
            assert!(
                !FORWARDED_EVENTS.contains(event) && *event != SHOW_CARD_EVENT,
                "mobile-only launcher event `{event}` is forwarded by desktop; remove the stale exclusion",
            );
        }
        // The card event is the one the desktop addresses to a single
        // launcher, and the only one.
        let mut delivered: Vec<String> = FORWARDED_EVENTS
            .iter()
            .chain([&SHOW_CARD_EVENT])
            .chain(MOBILE_ONLY_LAUNCHER_EVENTS.iter())
            .map(|e| e.to_string())
            .collect();
        delivered.sort();
        assert_eq!(listened, delivered);
        assert!(!FORWARDED_EVENTS.contains(&SHOW_CARD_EVENT));
    }

    /// The card event names the devserver by the card's key, or no devserver
    /// for the screen's first card, in the field the launcher reads.
    #[test]
    fn the_card_event_names_the_devserver_or_none() {
        const COMPUTER_ACTIONS: &str =
            include_str!("../../../web/packages/launcher/src/state/computerActions.ts");
        assert_eq!(
            show_card_js(Some("ds-1")),
            r#"window.__chanLauncherHost&&window.__chanLauncherHost.emit("launcher-show-devserver-card",{"devserverId":"ds-1"});"#
        );
        assert_eq!(
            show_card_js(None),
            r#"window.__chanLauncherHost&&window.__chanLauncherHost.emit("launcher-show-devserver-card",{"devserverId":null});"#
        );
        // A quote in an id stays inside its JSON string.
        assert!(show_card_js(Some("a\"b")).contains(r#"{"devserverId":"a\"b"}"#));
        assert!(COMPUTER_ACTIONS.contains("devserverId"));
    }

    /// The card goes to the host's own launcher once a show has made it
    /// visible, under the host's transition guard so no toggle interleaves,
    /// and never through the broadcast every launcher hears. Pinned in the
    /// source because the show needs a live webview.
    #[test]
    fn the_card_follows_the_show_in_the_hosts_launcher_alone() {
        const SOURCE: &str = include_str!("launcher_panel.rs");
        let (production, _) = SOURCE
            .split_once("\n#[cfg(test)]\nmod tests {")
            .expect("the test module separates the production code");
        let body = |head: &str| {
            let (_, rest) = production.split_once(head).expect("the function exists");
            rest.split_once("\n}\n")
                .expect("it ends at a column-0 brace")
                .0
        };
        let card = body("\nasync fn show_card_with(");
        let guard = card
            .find("TransitionGuard::take(host)")
            .expect("the card waits for the host's transition guard");
        let forward = card
            .find("bring_card_forward(steps, devserver_id).await")
            .expect("the card comes forward under the guard");
        assert!(guard < forward);
        let show = body("\nasync fn bring_card_forward(");
        let shown = show
            .find("steps.show().await?;")
            .expect("a hidden screen is shown first");
        let checked = show
            .find("if !panel_is_visible(host) {\n            return Err(")
            .expect("a show that did not happen is refused");
        let brought = show
            .find("steps.bring_card(")
            .expect("the card goes to the shown screen");
        assert!(shown < checked && checked < brought);
        let (_, tauri) = production
            .split_once("\nimpl LauncherRuntime for tauri::Wry {")
            .expect("the Tauri steps exist");
        let (_, bring) = tauri
            .split_once("fn bring_card(")
            .expect("the Tauri steps bring the card");
        let bring = bring
            .split_once("\n    }\n")
            .expect("it ends at its impl's brace")
            .0;
        let keyboard = bring
            .find("reclaim_keyboard(&host);")
            .expect("the shown launcher holds the keyboard");
        let script = bring
            .find("evaluate_in_launcher(&host, &script);")
            .expect("the card goes to this host's launcher");
        assert!(keyboard < script);
        for section in [card, show, bring] {
            assert!(!section.contains("emit("), "the card is not broadcast");
        }
    }

    #[test]
    fn the_ipc_shim_stands_in_for_the_tauri_calls_the_launcher_makes() {
        // api/desktop.ts reaches `__TAURI__.core.invoke` and
        // `__TAURI__.event.listen`, and reads an event's `payload`.
        assert!(
            LAUNCHER_IPC_JS.contains("window.__TAURI__ = { core: { invoke }, event: { listen } };")
        );
        assert!(LAUNCHER_IPC_JS.contains("handler({ event, payload });"));
        assert!(LAUNCHER_IPC_JS.contains("window.ipc.postMessage("));
        assert!(LAUNCHER_IPC_JS.contains("    settle(token, id, ok, value) {"));
    }

    #[test]
    fn the_launcher_lives_inside_its_host_window() {
        // A second webview in the host's own native window, never a window
        // of its own: built with wry against the host, and never through a
        // Tauri window builder. concat! so the pins don't match this test.
        const LAUNCHER_PANEL_RS: &str = include_str!("launcher_panel.rs");
        let (production, _) = LAUNCHER_PANEL_RS
            .split_once("\n#[cfg(test)]\nmod tests {")
            .expect("the test module separates the production code");
        assert!(!production.contains(concat!("WebviewWindow", "Builder")));
        assert!(production.contains(concat!(".build_as_child", "(host)")));
        assert!(production.contains(concat!(".build_gtk", "(&panel)")));
    }

    #[test]
    fn gtk_launcher_panel_opts_out_of_show_all() {
        // tao's window.show() calls gtk_widget_show_all on the host window;
        // without no-show-all, raising a window (for example on titlebar close)
        // re-shows a hidden launcher panel over the host page and its dialogs.
        const LAUNCHER_PANEL_RS: &str = include_str!("launcher_panel.rs");
        let (production, _) = LAUNCHER_PANEL_RS
            .split_once("\n#[cfg(test)]\nmod tests {")
            .expect("the test module separates the production code");
        let no_show_all = production
            .find("panel.set_no_show_all(true);")
            .expect("the GTK launcher panel must opt out of ancestor show_all");
        let hide = production
            .find("panel.hide();")
            .expect("the GTK launcher panel starts hidden");
        assert!(no_show_all < hide);
    }

    #[test]
    fn launcher_bridge_claims_reload_and_the_ctrl_shift_toggle() {
        assert!(LAUNCHER_BRIDGE_JS.contains("invoke('reload_window'"));
        assert!(LAUNCHER_BRIDGE_JS.contains("invoke('toggle_launcher_panel'"));
        assert!(LAUNCHER_BRIDGE_JS.contains("key === 'p' && e.shiftKey && !e.metaKey"));
    }

    #[test]
    fn launcher_zoom_uses_the_window_steps_bounds_and_reset() {
        let Some(LauncherCommand::Zoom(up)) = LauncherCommand::parse("zoom_in") else {
            panic!("zoom_in must be a zoom action");
        };
        let Some(LauncherCommand::Zoom(down)) = LauncherCommand::parse("zoom_out") else {
            panic!("zoom_out must be a zoom action");
        };
        let Some(LauncherCommand::Zoom(reset)) = LauncherCommand::parse("zoom_reset") else {
            panic!("zoom_reset must be a zoom action");
        };
        assert!((up.next(1.0) - 1.1).abs() < f64::EPSILON);
        assert!((down.next(1.0) - 0.9).abs() < f64::EPSILON);
        assert_eq!(up.next(4.95), crate::ZOOM_MAX);
        assert_eq!(down.next(0.3), crate::ZOOM_MIN);
        assert_eq!(up.next(crate::ZOOM_MAX), crate::ZOOM_MAX);
        assert_eq!(down.next(crate::ZOOM_MIN), crate::ZOOM_MIN);
        assert_eq!(reset.next(crate::ZOOM_MIN), 1.0);
        assert_eq!(reset.next(crate::ZOOM_MAX), 1.0);
    }

    #[test]
    fn forwarded_events_reach_the_launcher_while_another_thread_holds_tauri_emit() {
        use tauri::Listener;

        assert_eq!(
            forwarded_event_js("auth-error", "  "),
            r#"window.__chanLauncherHost&&window.__chanLauncherHost.emit("auth-error",null);"#
        );

        let app = tauri::test::mock_app();
        let (panel_tx, panel_rx) = std::sync::mpsc::channel::<String>();
        let panel_tx = Mutex::new(panel_tx);
        app.manage(TestLauncherSink(Arc::new(move |js| {
            let _ = panel_tx.lock().unwrap().send(js.to_string());
        })));

        let (bus_tx, bus_rx) = std::sync::mpsc::channel::<String>();
        let bus_tx = Mutex::new(bus_tx);
        app.listen_any(crate::auth::AUTH_ERROR, move |event| {
            let _ = bus_tx.lock().unwrap().send(event.payload().to_string());
        });

        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let entered_tx = Mutex::new(Some(entered_tx));
        let release_rx = Mutex::new(Some(release_rx));
        app.listen_any("contention-blocker", move |_| {
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if let Some(rx) = release_rx.lock().unwrap().take() {
                let _ = rx.recv();
            }
        });

        let blocker_app = app.handle().clone();
        let blocker = std::thread::spawn(move || {
            blocker_app.emit("contention-blocker", ()).unwrap();
        });
        entered_rx.recv().unwrap();

        let payload_for = |event: &str| match event {
            "devserver-control-attention" => serde_json::json!("ds-1"),
            "devserver-control-restored" => serde_json::json!("ds-1"),
            e if e == crate::DESKTOP_UPDATE_READY_EVENT => {
                serde_json::json!({ "installed": true, "version": "1.2.3" })
            }
            e if e == crate::privacy::EVENT => {
                serde_json::json!({
                    "enabled": true,
                    "mask_terminal_secrets": false,
                    "revision": 1,
                })
            }
            "auth-error" => serde_json::json!("boom"),
            "auth-changed" => {
                serde_json::json!({
                    "expires_at": null,
                    "is_signed_in": true,
                    "label": "desk",
                })
            }
            e if e == crate::gateway::LAUNCHER_NOTICE => {
                serde_json::json!({
                    "id": "ntc-0001",
                    "kind": "info",
                    "message": "Body",
                    "title": "Notice",
                })
            }
            other => panic!("unhandled forwarded event in test: {other}"),
        };

        for event in FORWARDED_EVENTS {
            let payload = payload_for(event);
            emit_event(app.handle(), event, &payload).unwrap();
        }
        crate::gateway::emit_notice(
            app.handle(),
            "info",
            "gateway",
            "gw-1",
            "Home",
            "Title",
            "Body",
        );

        let mut delivered = Vec::new();
        while let Ok(js) = panel_rx.try_recv() {
            delivered.push(js);
        }
        assert_eq!(delivered.len(), FORWARDED_EVENTS.len() + 1);
        for (event, js) in FORWARDED_EVENTS.iter().zip(delivered.iter()) {
            let expected =
                forwarded_event_js(event, &serde_json::to_string(&payload_for(event)).unwrap());
            assert_eq!(js, &expected, "panel delivery mismatch for {event}");
        }
        assert!(
            delivered.iter().any(|js| {
                js == r#"window.__chanLauncherHost&&window.__chanLauncherHost.emit("auth-error","boom");"#
            }),
            "expected exact auth-error JS delivery"
        );
        assert!(
            delivered.iter().any(|js| {
                js == r#"window.__chanLauncherHost&&window.__chanLauncherHost.emit("launcher-notice",{"id":"ntc-0001","kind":"info","message":"Body","title":"Notice"});"#
            }),
            "expected exact launcher-notice JS delivery"
        );
        let notice_js = &delivered[FORWARDED_EVENTS.len()];
        let notice_json = notice_js
            .strip_prefix(
                r#"window.__chanLauncherHost&&window.__chanLauncherHost.emit("launcher-notice","#,
            )
            .and_then(|rest| rest.strip_suffix(");"))
            .expect("emit_notice delivers launcher-notice JS");
        let notice: serde_json::Value = serde_json::from_str(notice_json).unwrap();
        assert!(
            notice["id"]
                .as_str()
                .is_some_and(|id| id.starts_with("ntc-")),
            "expected ntc- notice id: {notice}"
        );
        assert_eq!(notice["kind"], "info");
        assert_eq!(
            notice["source"],
            serde_json::json!({ "id": "gw-1", "label": "Home", "type": "gateway" })
        );
        assert_eq!(notice["title"], "Title");
        assert_eq!(notice["message"], "Body");
        assert!(notice["at"].as_u64().is_some());

        assert!(
            bus_rx.try_recv().is_err(),
            "listen_any control listener must stay parked while the blocker holds Tauri's lock"
        );

        release_tx.send(()).unwrap();
        blocker.join().unwrap();

        assert_eq!(bus_rx.try_recv(), Ok("\"boom\"".to_string()));
        assert!(
            panel_rx.try_recv().is_err(),
            "releasing Tauri's listener mutex must not re-deliver to launchers"
        );
    }

    #[test]
    fn forwarded_events_deliver_directly_without_listen_any() {
        const LAUNCHER_PANEL_RS: &str = include_str!("launcher_panel.rs");
        const MAIN_RS: &str = include_str!("main.rs");
        const GATEWAY_RS: &str = include_str!("gateway.rs");
        const PRIVACY_RS: &str = include_str!("privacy.rs");
        const WINDOW_WATCHER_WIRING_RS: &str = include_str!("window_watcher_wiring.rs");

        fn split<'a>(name: &str, src: &'a str, delim: &str) -> &'a str {
            src.split_once(delim)
                .unwrap_or_else(|| panic!("{name} must contain test delimiter {delim:?}"))
                .0
        }

        let launcher_prod = split(
            "launcher_panel.rs",
            LAUNCHER_PANEL_RS,
            "\n#[cfg(test)]\nmod tests {",
        );
        let main_prod = split("main.rs", MAIN_RS, "\n#[cfg(test)]\nmod tests {");
        let gateway_prod = split(
            "gateway.rs",
            GATEWAY_RS,
            "\n#[cfg(test)]\npub(crate) mod tests {",
        );
        let privacy_prod = split("privacy.rs", PRIVACY_RS, "\n#[cfg(test)]\nmod tests {");
        let wiring_prod = split(
            "window_watcher_wiring.rs",
            WINDOW_WATCHER_WIRING_RS,
            "\n#[cfg(test)]\nmod tests {",
        );

        for (name, prod) in [
            ("launcher_panel.rs", launcher_prod),
            ("main.rs", main_prod),
            ("gateway.rs", gateway_prod),
            ("privacy.rs", privacy_prod),
            ("window_watcher_wiring.rs", wiring_prod),
        ] {
            assert!(
                !prod.contains(".listen_any("),
                "{name} production code must not register listen_any callbacks"
            );
        }
        assert!(
            !launcher_prod.contains(".listen("),
            "launcher_panel.rs production code must not register listen callbacks"
        );

        for (name, prod) in [
            ("privacy.rs", privacy_prod),
            ("window_watcher_wiring.rs", wiring_prod),
        ] {
            for method in [".emit(", ".emit_str(", ".emit_to(", ".emit_filter("] {
                assert!(
                    !prod.contains(method),
                    "{name} production code must route emits through launcher_panel::emit_event, found {method}"
                );
            }
        }

        const ALLOWED_NON_LAUNCHER_EMITS: &[&str] = &[
            "serve::SERVES_CHANGED",
            "crate::serve::SERVES_CHANGED",
            "SYSTEM_NOTICE",
        ];
        for (name, prod) in [("main.rs", main_prod), ("gateway.rs", gateway_prod)] {
            for method in [".emit_str(", ".emit_to(", ".emit_filter("] {
                assert!(
                    !prod.contains(method),
                    "{name} production code must not bypass emit audit with {method}"
                );
            }
            let mut emit_count = 0usize;
            for (at, _) in prod.match_indices(".emit(") {
                emit_count += 1;
                let rest = &prod[at + ".emit(".len()..];
                let first_arg = rest
                    .split_once(',')
                    .unwrap_or_else(|| panic!("{name} .emit( call missing comma"))
                    .0
                    .trim();
                assert!(
                    ALLOWED_NON_LAUNCHER_EMITS.contains(&first_arg),
                    "{name} has unexpected direct .emit({first_arg}, ...); launcher events must use launcher_panel::emit_event"
                );
                let unquoted = first_arg.trim_matches('"');
                assert!(
                    !FORWARDED_EVENTS.contains(&unquoted),
                    "{name} directly emitted forwarded event {first_arg}"
                );
            }
            assert!(
                emit_count > 0,
                "{name} expected at least one non-launcher .emit( call"
            );
        }

        assert!(
            !main_prod.contains("devserver-abandon"),
            "main.rs production code must not retain dead devserver-abandon event"
        );
    }

    #[test]
    fn settle_ipc_js_json_encodes_doc_token_and_guards_against_injection() {
        let token = "tok-\"1\";alert(1)\\\n";
        let js = settle_ipc_js(token, 7, true, "{\"outcome\":\"proceeding\"}");
        let expected_token = serde_json::to_string(token).unwrap();
        assert_eq!(
            js,
            format!(
                "window.__chanLauncherHost&&window.__chanLauncherHost.settle({expected_token},7,true,{{\"outcome\":\"proceeding\"}});"
            )
        );

        let with_token: IpcMessage = serde_json::from_str(
            r#"{"id":3,"docToken":"doc-abc","cmd":"restart_desktop_after_update"}"#,
        )
        .unwrap();
        assert_eq!(with_token.id, 3);
        assert_eq!(with_token.doc_token, "doc-abc");
        assert_eq!(with_token.cmd, "restart_desktop_after_update");

        let without_token: IpcMessage =
            serde_json::from_str(r#"{"id":4,"cmd":"request_app_quit"}"#).unwrap();
        assert_eq!(without_token.id, 4);
        assert_eq!(without_token.doc_token, "");
    }

    #[test]
    fn launcher_reply_guard_settles_exact_once_and_defaults_to_cancelled_on_drop() {
        let app = tauri::test::mock_app();
        let (sink_tx, sink_rx) = std::sync::mpsc::channel::<String>();
        let sink_tx = Mutex::new(sink_tx);
        app.manage(TestLauncherSink(Arc::new(move |js| {
            let _ = sink_tx.lock().unwrap().send(js.to_string());
        })));

        {
            let mut guard = LauncherReplyGuard::new(
                app.handle().clone(),
                "local::w-1".to_string(),
                "doc-1".to_string(),
                11,
            );
            guard.settle(crate::close_preflight::UpdateRestartOutcome::Busy);
            // A second settle and the subsequent drop must both be no-ops.
            guard.settle(crate::close_preflight::UpdateRestartOutcome::Proceeding);
        }
        assert_eq!(
            sink_rx.try_recv(),
            Ok(settle_ipc_js("doc-1", 11, true, r#"{"outcome":"busy"}"#))
        );
        assert!(sink_rx.try_recv().is_err());

        {
            let _dropped = LauncherReplyGuard::new(
                app.handle().clone(),
                "local::w-1".to_string(),
                "doc-2".to_string(),
                12,
            );
        }
        assert_eq!(
            sink_rx.try_recv(),
            Ok(settle_ipc_js(
                "doc-2",
                12,
                true,
                r#"{"outcome":"cancelled"}"#
            ))
        );
        assert!(sink_rx.try_recv().is_err());
    }

    #[test]
    fn a_show_for_attention_counts_only_a_launcher_that_answered_after_taking_the_keyboard() {
        use super::{presentation_after_show, ShowEnd};
        use crate::LauncherPresentation;

        assert_eq!(
            presentation_after_show(Ok(ShowEnd::Answered)),
            LauncherPresentation::Listening
        );
        assert_eq!(
            presentation_after_show(Ok(ShowEnd::AwaitingListener)),
            LauncherPresentation::NotShown,
            "a launcher still waiting for load or listener subscription is not listening yet"
        );
        assert_eq!(
            presentation_after_show(Ok(ShowEnd::NotTaken)),
            LauncherPresentation::NotShown,
            "a show no launcher took found nobody listening"
        );
        assert_eq!(
            presentation_after_show(Ok(ShowEnd::NotAnswered)),
            LauncherPresentation::NotShown,
            "a launcher whose page never answered may not have subscribed"
        );
        assert_eq!(
            presentation_after_show(Err("building the launcher failed".into())),
            LauncherPresentation::ShowFailed
        );
    }

    #[test]
    fn a_show_for_attention_leaves_a_moving_launcher_alone_and_takes_a_settled_one_as_listening() {
        use super::{
            claim_attention_host, clear_update_listener, launcher_page_load,
            register_update_listener, set, AttentionStart, TransitionGuard, READY, VISIBLE,
        };

        // Another transition moves the host, shown or not: the show for
        // attention is contention, never a listening launcher.
        let host = "local::attention-moving";
        let moving = TransitionGuard::take(host).expect("the host is idle");
        assert!(matches!(
            claim_attention_host(host),
            AttentionStart::Contended
        ));
        let visible = set(&VISIBLE);
        visible.lock().unwrap().insert(host.to_string());
        assert!(matches!(
            claim_attention_host(host),
            AttentionStart::Contended
        ));
        drop(moving);

        // Settled and shown, with its document still loading: returns NotReady
        // without holding the transition guard.
        assert!(matches!(
            claim_attention_host(host),
            AttentionStart::NotReady
        ));
        assert!(
            TransitionGuard::take(host).is_some(),
            "NotReady must not hold the host's transition guard"
        );

        // Loaded document without an active update listener is still NotReady.
        launcher_page_load(host, true);
        assert!(matches!(
            claim_attention_host(host),
            AttentionStart::NotReady
        ));
        assert!(
            TransitionGuard::take(host).is_some(),
            "NotReady without update listener must not hold the host's transition guard"
        );

        // Settled and shown, with its document loaded and update listener
        // registered: it listens under the transition guard, and no show runs.
        assert!(register_update_listener(host, "doc-moving-ready"));
        match claim_attention_host(host) {
            AttentionStart::Shown(_guard) => assert!(
                TransitionGuard::take(host).is_none(),
                "the claim holds the host's transition guard"
            ),
            _ => panic!("a settled loaded subscribed launcher did not listen"),
        }
        visible.lock().unwrap().remove(host);
        set(&READY).lock().unwrap().remove(host);
        clear_update_listener(host);

        // Idle and hidden: the show runs under the host's guard.
        match claim_attention_host(host) {
            AttentionStart::Show(_guard) => {
                assert!(
                    TransitionGuard::take(host).is_none(),
                    "the show holds the host's transition guard"
                );
            }
            _ => panic!("an idle hidden host was not claimed for a show"),
        }
        assert!(
            TransitionGuard::take(host).is_some(),
            "the guard ends with the show"
        );
    }

    /// [`super::ShowSteps`] and [`super::HostSteps`] scripted for one host:
    /// what each step answers, and the steps a show or a card ran, in order.
    /// The launcher's first load runs past its bound, so a build leaves its
    /// document still loading.
    struct ScriptedShow {
        host: String,
        motion: bool,
        takes: bool,
        /// Whether the page answers the shown stage within its bound.
        shown_answers: bool,
        /// Whether `finish_load` also registers a live update listener token.
        subscribe_on_load: bool,
        /// Optional error returned directly from `HostSteps::show`.
        show_error: Mutex<Option<String>>,
        /// Finish the launcher's document load while the show runs its shown
        /// stage, the transition guard still held.
        load_during_show: bool,
        /// Finish it once the show has read the load at its end, before the
        /// show's holder lets the host go.
        load_after_show: bool,
        /// Finish it while a card comes forward on the host.
        load_during_card: bool,
        /// Run a show for attention while a card comes forward on the host,
        /// and record whether it delivered.
        attend_during_card: bool,
        /// Start a reload of the launcher's document on the main thread just
        /// ahead of a hand-over.
        reload_before_hand_over: bool,
        /// The version of a second notice latched, with a reload starting,
        /// right after the first hand-over's turn.
        notice_and_reload_after_hand_over: Mutex<Option<String>>,
        notice: Option<(
            crate::preflight_driver::test_driver::ScriptedDesktopDriver,
            Arc<crate::AppState>,
        )>,
        steps: Mutex<Vec<String>>,
        hand_over_calls: std::sync::atomic::AtomicUsize,
        /// What the load's own hand-over answered when it finished.
        handed_over: Mutex<Option<bool>>,
        /// Whether the show for attention run during a card delivered.
        attended: Mutex<Option<bool>>,
    }

    impl ScriptedShow {
        fn new(host: &str, motion: bool, takes: bool) -> Self {
            Self {
                host: host.to_string(),
                motion,
                takes,
                shown_answers: true,
                subscribe_on_load: true,
                show_error: Mutex::new(None),
                load_during_show: false,
                load_after_show: false,
                load_during_card: false,
                attend_during_card: false,
                reload_before_hand_over: false,
                notice_and_reload_after_hand_over: Mutex::new(None),
                notice: None,
                steps: Mutex::new(Vec::new()),
                hand_over_calls: std::sync::atomic::AtomicUsize::new(0),
                handed_over: Mutex::new(None),
                attended: Mutex::new(None),
            }
        }

        fn delivering_to(
            mut self,
            driver: &crate::preflight_driver::test_driver::ScriptedDesktopDriver,
            state: &Arc<crate::AppState>,
        ) -> Self {
            self.notice = Some((driver.clone(), Arc::clone(state)));
            self
        }

        fn step(&self, step: &str) {
            self.steps.lock().unwrap().push(step.to_string());
        }

        fn steps(&self) -> Vec<String> {
            self.steps.lock().unwrap().clone()
        }

        fn hand_over_calls(&self) -> usize {
            self.hand_over_calls
                .load(std::sync::atomic::Ordering::SeqCst)
        }

        /// The launcher's document finishes loading (and subscribes its update
        /// listener when `subscribe_on_load` is set), through the page load
        /// event's own hand-over.
        fn finish_load(&self) {
            if self.subscribe_on_load {
                super::register_update_listener(&self.host, "scripted-doc-token");
            }
            let handed = super::launcher_load_event(self, true);
            *self.handed_over.lock().unwrap() = Some(handed);
        }

        fn handed_over(&self) -> Option<bool> {
            *self.handed_over.lock().unwrap()
        }
    }

    impl super::ShowSteps for ScriptedShow {
        fn host(&self) -> &str {
            &self.host
        }

        async fn ensure_panel(&self) -> Result<(), String> {
            self.step("ensure_panel");
            Ok(())
        }

        async fn sync_focus_color(&self) {
            self.step("sync_focus_color");
        }

        async fn launcher_stage(&self, stage: &str) -> Option<String> {
            self.step(stage);
            match stage {
                "motionEnabled" => Some(self.motion.to_string()),
                "launcherShown" => {
                    if self.load_during_show {
                        self.finish_load();
                    }
                    // The stage script answers in any document, unless the
                    // page is too busy to answer within the bound.
                    self.shown_answers.then(|| "true".to_string())
                }
                _ => Some("null".to_string()),
            }
        }

        async fn host_stage(&self, stage: &str) -> Option<String> {
            self.step(stage);
            Some("null".to_string())
        }

        async fn show_now(&self) -> Result<bool, String> {
            self.step("show_now");
            if self.takes {
                let visible = super::set(&super::VISIBLE);
                visible.lock().unwrap().insert(self.host.clone());
            }
            Ok(self.takes)
        }

        async fn slide_in(&self) {
            self.step("slide_in");
        }
    }

    impl super::HostSteps for ScriptedShow {
        fn host(&self) -> &str {
            &self.host
        }

        async fn show(&self) -> Result<super::ShowEnd, String> {
            if let Some(err) = self.show_error.lock().unwrap().clone() {
                return Err(err);
            }
            let end = super::show_with(self).await;
            if self.load_after_show {
                self.finish_load();
            }
            end
        }

        async fn bring_card(&self, _script: String) -> Result<(), String> {
            self.step("bring_card");
            if self.load_during_card {
                self.finish_load();
            }
            if self.attend_during_card {
                if let Some((driver, state)) = &self.notice {
                    let delivered = crate::deliver_pending_update_ui(driver, state, false).await;
                    *self.attended.lock().unwrap() = Some(delivered);
                }
            }
            Ok(())
        }

        async fn hand_over(&self) -> bool {
            self.hand_over_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            // The test's thread stands in for the main thread, where a
            // reload's start can land ahead of the hand-over.
            if self.reload_before_hand_over {
                super::launcher_load_event(self, false);
            }
            let settled = super::hand_over_update_ui(self);
            // Both land after the hand-over's turn and before its answer
            // reaches the presenter's thread.
            let second = self
                .notice_and_reload_after_hand_over
                .lock()
                .unwrap()
                .take();
            if let (Some(version), Some((_, state))) = (second, &self.notice) {
                state.latch_pending_update_ui_replay(crate::PendingUpdateUiReplay {
                    version,
                    installed: false,
                    notice_title: "Update postponed".to_string(),
                    notice_body: "The update was postponed.".to_string(),
                });
                super::launcher_load_event(self, false);
            }
            settled
        }

        fn replay_update_ui(&self) -> bool {
            self.notice.as_ref().is_some_and(|(driver, state)| {
                if !state.has_pending_update_ui_replay() {
                    return true;
                }
                crate::replay_pending_update_ui_on_launcher_shown(state, |replay| {
                    driver.emit_update_ui_replay(state, replay);
                    true
                })
            })
        }
    }

    const NOTICE_VERSION: &str = "0.160.0";

    /// A desktop with an update notice latched and its launcher presented
    /// for attention through `show`, with no window open.
    fn notice_desk() -> (
        crate::preflight_driver::test_driver::ScriptedDesktopDriver,
        Arc<crate::AppState>,
        tempfile::TempDir,
    ) {
        let dir = tempfile::tempdir().expect("config dir");
        let store = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        state.latch_pending_update_ui_replay(crate::PendingUpdateUiReplay {
            version: NOTICE_VERSION.to_string(),
            installed: false,
            notice_title: "Update postponed".to_string(),
            notice_body: "The update was postponed.".to_string(),
        });
        let driver =
            crate::preflight_driver::test_driver::ScriptedDesktopDriver::new(Arc::clone(&state));
        (driver, state, dir)
    }

    fn attend_through(
        driver: &crate::preflight_driver::test_driver::ScriptedDesktopDriver,
        show: &Arc<ScriptedShow>,
    ) {
        let show = Arc::clone(show);
        driver.set_attention(move || {
            let show = Arc::clone(&show);
            Box::pin(
                async move { super::attend(super::claim_attention_host(&show.host), &*show).await },
            )
        });
    }

    /// Drop what the statics hold for `host`.
    fn forget_launcher(host: &str) {
        use super::{clear_update_listener, set, READY, VISIBLE};
        let visible = set(&VISIBLE);
        visible.lock().unwrap().remove(host);
        set(&READY).lock().unwrap().remove(host);
        clear_update_listener(host);
    }

    /// The update notice's restore schedule: no host is visible as its
    /// presenter starts, the boot window's page load triggers while the
    /// presenter waits for it, and the launcher's first load runs past its
    /// bound. Neither the first show nor the trigger's rerun finds the
    /// launcher's document loaded, so the notice stays latched; the load's
    /// own hand-over delivers it when it finishes, and only then, once.
    #[tokio::test]
    async fn an_update_notice_waits_for_the_launcher_document_and_is_delivered_once_it_loads() {
        use crate::preflight_driver::test_driver::ScriptedWindow;

        let host = "lib-attention-slow::w-1";
        let (driver, state, _dir) = notice_desk();
        let show = Arc::new(ScriptedShow::new(host, false, true).delivering_to(&driver, &state));
        attend_through(&driver, &show);

        let presenter = tokio::spawn({
            let driver = driver.clone();
            let state = Arc::clone(&state);
            async move { crate::deliver_pending_update_ui(&driver, &state, true).await }
        });
        tokio::task::yield_now().await;
        driver.add_window(ScriptedWindow::new(host, "Boot"));
        assert!(
            !crate::deliver_pending_update_ui(&driver, &state, false).await,
            "the boot window's trigger presented beside the running presenter"
        );
        let delivered = tokio::time::timeout(Duration::from_secs(10), presenter)
            .await
            .expect("the presenter ends")
            .expect("the presenter joins");

        assert!(
            !delivered,
            "a launcher whose document had not loaded took the notice"
        );
        assert!(
            state.has_pending_update_ui_replay(),
            "the notice was consumed before the launcher's document loaded"
        );
        assert!(driver.emitted_update_versions().is_empty());
        assert_eq!(
            driver.presentation_calls(),
            2,
            "fixture: the trigger's rerun pass did not run"
        );
        assert!(
            super::panel_is_visible(host),
            "fixture: the launcher was not shown"
        );

        // The document finishes loading under the settled launcher, and its
        // load event hands the notice over.
        show.finish_load();
        assert_eq!(
            driver.emitted_update_versions(),
            vec![NOTICE_VERSION.to_string()],
            "the finished load of a settled launcher did not hand the notice over"
        );
        assert_eq!(show.handed_over(), Some(true));
        assert!(!state.has_pending_update_ui_replay());
        assert!(!crate::deliver_pending_update_ui(&driver, &state, false).await);
        show.finish_load();
        assert_eq!(
            driver.emitted_update_versions(),
            vec![NOTICE_VERSION.to_string()],
            "the notice goes once, when the document has loaded"
        );
        forget_launcher(host);
    }

    /// A trigger that lands while a shown launcher reloads finds its new
    /// document still loading: the notice stays latched until the reload
    /// finishes, and that load hands it over once.
    #[tokio::test]
    async fn an_update_notice_triggered_during_a_launcher_reload_waits_for_the_reloaded_document() {
        use crate::preflight_driver::test_driver::ScriptedWindow;

        let host = "lib-attention-reload::w-1";
        let (driver, state, _dir) = notice_desk();
        driver.add_window(ScriptedWindow::new(host, "Host"));
        let show = Arc::new(ScriptedShow::new(host, false, true).delivering_to(&driver, &state));
        attend_through(&driver, &show);
        // Shown, loaded, and subscribed, then reloading.
        settle_launcher(host);
        assert!(!super::launcher_page_load(host, false));

        assert!(
            !crate::deliver_pending_update_ui(&driver, &state, false).await,
            "a launcher in the middle of a reload took the notice"
        );
        assert!(state.has_pending_update_ui_replay());
        assert!(driver.emitted_update_versions().is_empty());
        assert!(show.steps().is_empty(), "a shown launcher was shown again");

        show.finish_load();
        assert_eq!(
            driver.emitted_update_versions(),
            vec![NOTICE_VERSION.to_string()],
            "the reloaded document's load did not hand the notice over"
        );
        assert_eq!(show.handed_over(), Some(true));
        assert!(!state.has_pending_update_ui_replay());
        forget_launcher(host);
    }

    /// A claim reads a shown, loaded launcher as listening, and the launcher
    /// starts a reload on the main thread before the claim's hand-over runs
    /// there. Nobody listens in a document still loading, so the hand-over
    /// leaves the notice latched, the presentation reports no listening
    /// launcher, and the reload's finished load delivers it, once.
    #[tokio::test]
    async fn a_launcher_that_starts_reloading_ahead_of_the_hand_over_keeps_the_notice_for_its_load()
    {
        use crate::preflight_driver::test_driver::ScriptedWindow;

        let host = "lib-attention-reload-race::w-1";
        let (driver, state, _dir) = notice_desk();
        driver.add_window(ScriptedWindow::new(host, "Host"));
        let mut show = ScriptedShow::new(host, false, true).delivering_to(&driver, &state);
        show.reload_before_hand_over = true;
        let show = Arc::new(show);
        attend_through(&driver, &show);
        settle_launcher(host);
        assert!(
            matches!(
                super::claim_attention_host(host),
                super::AttentionStart::Shown(_)
            ),
            "fixture: the claim did not read a listening launcher"
        );

        assert!(
            !crate::deliver_pending_update_ui(&driver, &state, false).await,
            "a launcher that had started reloading read as listening"
        );
        assert!(state.has_pending_update_ui_replay());
        assert!(driver.emitted_update_versions().is_empty());
        assert!(show.steps().is_empty(), "a shown launcher was shown again");

        show.finish_load();
        assert_eq!(
            driver.emitted_update_versions(),
            vec![NOTICE_VERSION.to_string()],
            "the reloaded document's load did not hand the notice over"
        );
        assert_eq!(show.handed_over(), Some(true));
        assert!(!state.has_pending_update_ui_replay());
        show.finish_load();
        assert_eq!(driver.emitted_update_versions().len(), 1);
        forget_launcher(host);
    }

    /// A hand-over gives a settled launcher the latched notice. Before its
    /// answer reaches the presenter's thread, a second notice is latched and
    /// the launcher starts reloading. The presenter takes nothing, so nothing
    /// is sent into the document still loading: the second notice stays
    /// latched and the reload's finished load delivers it, once.
    #[tokio::test]
    async fn a_notice_latched_as_a_handed_over_launcher_reloads_waits_for_the_reloaded_document() {
        use crate::preflight_driver::test_driver::ScriptedWindow;

        const SECOND_VERSION: &str = "0.161.0";
        let host = "lib-attention-second-notice::w-1";
        let (driver, state, _dir) = notice_desk();
        driver.add_window(ScriptedWindow::new(host, "Host"));
        let show = ScriptedShow::new(host, false, true).delivering_to(&driver, &state);
        *show.notice_and_reload_after_hand_over.lock().unwrap() = Some(SECOND_VERSION.to_string());
        let show = Arc::new(show);
        attend_through(&driver, &show);
        settle_launcher(host);

        assert!(
            crate::deliver_pending_update_ui(&driver, &state, false).await,
            "fixture: the hand-over did not find a settled launcher"
        );
        assert!(
            !super::document_ready(host),
            "fixture: the launcher did not start reloading"
        );
        assert_eq!(
            driver.emitted_update_versions(),
            vec![NOTICE_VERSION.to_string()],
            "the hand-over gives the first notice, and nothing follows it into the loading document"
        );
        assert!(
            state.has_pending_update_ui_replay(),
            "the presenter took the second notice while its launcher was reloading"
        );
        assert!(show.steps().is_empty(), "a shown launcher was shown again");

        show.finish_load();
        assert_eq!(
            driver.emitted_update_versions(),
            vec![NOTICE_VERSION.to_string(), SECOND_VERSION.to_string()],
            "the reloaded document's load did not hand the second notice over"
        );
        assert_eq!(show.handed_over(), Some(true));
        assert!(!state.has_pending_update_ui_replay());
        show.finish_load();
        assert_eq!(
            driver.emitted_update_versions().len(),
            2,
            "the second notice goes once"
        );
        forget_launcher(host);
    }

    /// A mock desktop with an update notice latched, and the scripts its
    /// launchers were handed.
    struct MockNoticeDesk {
        app: tauri::App<tauri::test::MockRuntime>,
        state: Arc<crate::AppState>,
        handed: Arc<Mutex<Vec<String>>>,
        _dir: tempfile::TempDir,
    }

    fn mock_notice_desk() -> MockNoticeDesk {
        let dir = tempfile::tempdir().expect("config dir");
        let store = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        state.latch_pending_update_ui_replay(crate::PendingUpdateUiReplay {
            version: NOTICE_VERSION.to_string(),
            installed: false,
            notice_title: "Update postponed".to_string(),
            notice_body: "The update was postponed.".to_string(),
        });
        let app = tauri::test::mock_app();
        app.manage(Arc::clone(&state));
        let handed = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&handed);
        app.manage(TestLauncherSink(Arc::new(move |js| {
            sink.lock().unwrap().push(js.to_string());
        })));
        let update_sink = Arc::clone(&handed);
        app.manage(TestUpdateDeliverySink(Arc::new(move |_host, js| {
            update_sink.lock().unwrap().push(js.to_string());
            Ok(true)
        })));
        MockNoticeDesk {
            app,
            state,
            handed,
            _dir: dir,
        }
    }

    /// How many times the launchers were handed the update-ready event.
    fn update_ready_events(handed: &Mutex<Vec<String>>) -> usize {
        let event = serde_json::json!(crate::DESKTOP_UPDATE_READY_EVENT).to_string();
        handed
            .lock()
            .unwrap()
            .iter()
            .filter(|js| js.contains(&event) && js.contains(NOTICE_VERSION))
            .count()
    }

    fn settle_launcher(host: &str) {
        let visible = super::set(&super::VISIBLE);
        visible.lock().unwrap().insert(host.to_string());
        super::launcher_page_load(host, true);
        super::register_update_listener(host, "settled-doc-token");
    }

    /// A host's own hand-over reaches its launcher on the app's main thread:
    /// a settled launcher is handed the latched notice once, and a hidden one
    /// leaves it latched.
    #[tokio::test]
    async fn a_hosts_hand_over_gives_its_settled_launcher_the_latched_notice() {
        use super::{HostSteps, TauriHost};

        let MockNoticeDesk {
            app,
            state,
            handed,
            _dir,
        } = mock_notice_desk();
        let host = "local::hand-over-glue";
        let steps = TauriHost {
            app: app.handle().clone(),
            host: host.to_string(),
        };

        assert!(!steps.hand_over().await, "a hidden launcher read settled");
        assert_eq!(update_ready_events(&handed), 0);
        assert!(state.has_pending_update_ui_replay());

        settle_launcher(host);
        assert!(steps.hand_over().await, "a settled launcher read unsettled");
        assert_eq!(
            update_ready_events(&handed),
            1,
            "the settled launcher was not handed the notice"
        );
        assert!(!state.has_pending_update_ui_replay());
        assert!(steps.hand_over().await);
        assert_eq!(update_ready_events(&handed), 1, "the notice went twice");
        forget_launcher(host);
    }

    /// A launcher page's finished load, as its webview reports it, hands the
    /// latched notice to the page now listening.
    #[test]
    fn a_hosts_finished_page_load_gives_its_shown_launcher_the_latched_notice() {
        use super::TauriHost;

        let MockNoticeDesk {
            app,
            state,
            handed,
            _dir,
        } = mock_notice_desk();
        let host = "local::page-load-glue";
        let visible = super::set(&super::VISIBLE);
        visible.lock().unwrap().insert(host.to_string());
        let steps = TauriHost {
            app: app.handle().clone(),
            host: host.to_string(),
        };

        assert!(!super::launcher_load_event(&steps, false));
        assert_eq!(update_ready_events(&handed), 0);
        assert!(super::register_update_listener(host, "page-load-doc"));
        assert!(super::launcher_load_event(&steps, true));
        assert_eq!(
            update_ready_events(&handed),
            1,
            "the finished load did not hand the notice over"
        );
        assert!(!state.has_pending_update_ui_replay());
        forget_launcher(host);
    }

    /// A toggle that ends, whichever way, hands a notice latched meanwhile
    /// to its host's settled launcher once it lets the host go.
    #[tokio::test]
    async fn a_toggle_hands_the_latched_notice_over_once_it_lets_its_host_go() {
        let MockNoticeDesk {
            app,
            state,
            handed,
            _dir,
        } = mock_notice_desk();
        let host = "local::toggle-glue";
        settle_launcher(host);

        // The mock runtime hides nothing, so the launcher still shows when
        // the toggle ends.
        super::spawn_transition(app.handle(), host, false);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        while update_ready_events(&handed) == 0 {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the toggle did not hand the notice over"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(update_ready_events(&handed), 1);
        assert!(!state.has_pending_update_ui_replay());
        assert!(
            super::TransitionGuard::take(host).is_some(),
            "the toggle kept its host"
        );
        forget_launcher(host);
    }

    /// With no window that can host a launcher, a show for attention finds
    /// no host; with one, it goes on to the show.
    #[tokio::test]
    async fn a_show_for_attention_finds_no_host_without_a_window_to_show_on() {
        use crate::LauncherPresentation;

        let MockNoticeDesk { app, _dir, .. } = mock_notice_desk();
        assert_eq!(
            super::show_for_attention(app.handle()).await,
            LauncherPresentation::NoHost
        );

        let host = "local::attention-no-host";
        tauri::WebviewWindowBuilder::new(&app, host, tauri::WebviewUrl::App("index.html".into()))
            .build()
            .expect("mock webview window");
        assert_eq!(
            super::show_for_attention(app.handle()).await,
            LauncherPresentation::ShowFailed,
            "a visible host window was not shown on"
        );
        forget_launcher(host);
    }

    /// A first load that runs past its bound and finishes while the show
    /// still holds the host's transition guard leaves its hand-over to the
    /// show, whose holder delivers the notice once it lets the host go.
    #[tokio::test]
    async fn a_launcher_load_that_finishes_during_its_show_is_handed_the_notice_by_that_show() {
        use crate::preflight_driver::test_driver::ScriptedWindow;

        let host = "lib-attention-late::w-1";
        let (driver, state, _dir) = notice_desk();
        driver.add_window(ScriptedWindow::new(host, "Host"));
        let mut show = ScriptedShow::new(host, false, true).delivering_to(&driver, &state);
        show.load_during_show = true;
        let show = Arc::new(show);
        attend_through(&driver, &show);

        crate::deliver_pending_update_ui(&driver, &state, false).await;

        assert_eq!(
            show.handed_over(),
            Some(false),
            "fixture: the load did not finish under the running show"
        );
        assert_eq!(
            driver.emitted_update_versions(),
            vec![NOTICE_VERSION.to_string()],
            "the show did not hand over the notice its load left to it"
        );
        assert!(!state.has_pending_update_ui_replay());
        forget_launcher(host);
    }

    /// A load that finishes after the show read it at its end, while the
    /// show still holds the host's guard, is handed the notice once the show
    /// lets the host go, and only once.
    #[tokio::test]
    async fn a_launcher_load_that_finishes_as_its_show_ends_is_handed_the_notice_once_the_show_lets_go(
    ) {
        use crate::preflight_driver::test_driver::ScriptedWindow;
        use crate::LauncherPresentation;

        let host = "lib-attention-show-end::w-1";
        let (driver, state, _dir) = notice_desk();
        driver.add_window(ScriptedWindow::new(host, "Host"));
        let mut show = ScriptedShow::new(host, false, true).delivering_to(&driver, &state);
        show.load_after_show = true;
        let show = Arc::new(show);

        let presentation = super::attend(super::claim_attention_host(host), &*show).await;

        assert_eq!(
            show.handed_over(),
            Some(false),
            "fixture: the load did not finish under the show's guard"
        );
        assert_eq!(
            presentation,
            LauncherPresentation::Listening,
            "an AwaitingListener show that finishes loading and subscribing before guard drop upgrades to Listening"
        );
        assert_eq!(
            driver.emitted_update_versions(),
            vec![NOTICE_VERSION.to_string()],
            "a load that finished as the show ended was left with the notice latched"
        );
        assert!(!state.has_pending_update_ui_replay());
        assert!(!crate::deliver_pending_update_ui(&driver, &state, false).await);
        assert_eq!(driver.emitted_update_versions().len(), 1);
        forget_launcher(host);
    }

    /// A show for attention that finds a visible launcher still loading
    /// returns `NotReady` without holding the host's transition guard, so the
    /// load and listener subscription hand the notice over immediately while
    /// `attend(NotReady)` returns `NotShown` without running `hand_over`.
    #[tokio::test]
    async fn a_launcher_load_that_finishes_while_a_show_for_attention_claims_it_is_handed_the_notice_once_the_claim_lets_go(
    ) {
        use crate::LauncherPresentation;

        let host = "lib-attention-claim::w-1";
        let (driver, state, _dir) = notice_desk();
        let show = Arc::new(ScriptedShow::new(host, false, true).delivering_to(&driver, &state));
        let visible = super::set(&super::VISIBLE);
        visible.lock().unwrap().insert(host.to_string());

        let start = super::claim_attention_host(host);
        assert!(
            matches!(start, super::AttentionStart::NotReady),
            "fixture: the claim did not read a shown launcher still loading as NotReady"
        );
        show.finish_load();
        assert_eq!(
            show.handed_over(),
            Some(true),
            "NotReady holds no transition guard so finish_load delivers immediately"
        );
        assert!(!state.has_pending_update_ui_replay());

        let presentation = super::attend(start, &*show).await;

        assert_eq!(presentation, LauncherPresentation::NotShown);
        assert_eq!(show.hand_over_calls(), 0);
        assert_eq!(
            driver.emitted_update_versions(),
            vec![NOTICE_VERSION.to_string()],
            "a load after a NotReady claim must deliver the notice once"
        );
        assert!(show.steps().is_empty(), "a shown launcher was shown again");
        assert!(!state.has_pending_update_ui_replay());
        forget_launcher(host);
    }

    /// A load that finishes while a card comes forward on a shown launcher,
    /// the card holding the host's guard, is handed the notice once the card
    /// lets the host go.
    #[tokio::test]
    async fn a_launcher_load_that_finishes_while_a_card_comes_forward_is_handed_the_notice_once_the_card_lets_go(
    ) {
        let host = "lib-attention-card::w-1";
        let (driver, state, _dir) = notice_desk();
        let mut show = ScriptedShow::new(host, false, true).delivering_to(&driver, &state);
        show.load_during_card = true;
        let show = Arc::new(show);
        let visible = super::set(&super::VISIBLE);
        visible.lock().unwrap().insert(host.to_string());

        super::show_card_with(&*show, Some("ds-1"))
            .await
            .expect("the card comes forward");

        assert_eq!(
            show.steps(),
            vec!["bring_card".to_string()],
            "fixture: the card did not come forward on the shown screen"
        );
        assert_eq!(
            show.handed_over(),
            Some(false),
            "fixture: the load finished outside the card's guard"
        );
        assert_eq!(
            driver.emitted_update_versions(),
            vec![NOTICE_VERSION.to_string()],
            "a load that finished under the card was left with the notice latched"
        );
        assert!(!state.has_pending_update_ui_replay());
        forget_launcher(host);
    }

    /// A notice latched while a card holds a shown, loaded launcher finds the
    /// host contended, and the card hands it over once it lets the host go.
    #[tokio::test]
    async fn a_notice_that_finds_a_card_holding_a_loaded_launcher_is_handed_over_once_the_card_lets_go(
    ) {
        use crate::preflight_driver::test_driver::ScriptedWindow;

        let host = "lib-attention-card-latch::w-1";
        let (driver, state, _dir) = notice_desk();
        driver.add_window(ScriptedWindow::new(host, "Host"));
        let mut show = ScriptedShow::new(host, false, true).delivering_to(&driver, &state);
        show.attend_during_card = true;
        let show = Arc::new(show);
        attend_through(&driver, &show);
        settle_launcher(host);

        super::show_card_with(&*show, None)
            .await
            .expect("the card comes forward");

        assert_eq!(
            *show.attended.lock().unwrap(),
            Some(false),
            "fixture: the show for attention under the card delivered"
        );
        assert_eq!(
            driver.emitted_update_versions(),
            vec![NOTICE_VERSION.to_string()],
            "a notice that found the card holding the host was left latched"
        );
        assert!(!state.has_pending_update_ui_replay());
        forget_launcher(host);
    }

    /// A show over a launcher whose page does not answer its shown stage
    /// within its bound returns `NotShown` without running `hand_over`,
    /// retaining the latched update replay until a ready presentation delivers
    /// it.
    #[tokio::test]
    async fn a_loaded_launcher_that_answers_its_shown_stage_too_late_is_still_handed_the_notice() {
        use crate::preflight_driver::test_driver::ScriptedWindow;
        use crate::LauncherPresentation;

        for load_during_show in [false, true] {
            let host = format!("lib-attention-mute-{load_during_show}::w-1");
            let (driver, state, _dir) = notice_desk();
            driver.add_window(ScriptedWindow::new(&host, "Host"));
            let mut show = ScriptedShow::new(&host, false, true).delivering_to(&driver, &state);
            show.shown_answers = false;
            show.load_during_show = load_during_show;
            let show = Arc::new(show);
            if !load_during_show {
                assert!(!super::launcher_page_load(&host, true));
                assert!(super::register_update_listener(&host, "doc-mute-preloaded"));
            }

            let presentation = super::attend(super::claim_attention_host(&host), &*show).await;

            assert!(
                show.steps().iter().any(|step| step == "launcherShown"),
                "fixture: load_during_show={load_during_show}: the show did not reach its shown stage"
            );
            assert_eq!(
                presentation,
                LauncherPresentation::NotShown,
                "fixture: load_during_show={load_during_show}: the page answered"
            );
            assert_eq!(
                show.hand_over_calls(),
                0,
                "load_during_show={load_during_show}: NotShown must not run hand_over"
            );
            assert!(
                state.has_pending_update_ui_replay(),
                "load_during_show={load_during_show}: NotShown must retain pending update replay"
            );
            assert!(
                driver.emitted_update_versions().is_empty(),
                "load_during_show={load_during_show}: NotShown must not consume or emit replay"
            );
            forget_launcher(&host);
        }
    }

    /// A show that no launcher takes uncovers the host. A host primed for the
    /// slide gets its pointer back through both resets; with no motion
    /// nothing was primed.
    #[tokio::test]
    async fn a_show_no_launcher_takes_resets_a_primed_host() {
        for motion in [true, false] {
            let show = ScriptedShow::new(
                &format!("lib-attention-untaken-{motion}::w-1"),
                motion,
                false,
            );
            assert_eq!(super::show_with(&show).await, Ok(super::ShowEnd::NotTaken));
            let steps = show.steps();
            let shown = steps
                .iter()
                .position(|step| step == "show_now")
                .expect("the show tried to show the launcher");
            let expected: &[&str] = if motion {
                &["hostUncovered", "launcherReset", "hostReset"]
            } else {
                &["hostUncovered"]
            };
            assert_eq!(&steps[shown + 1..], expected, "motion={motion}");
            assert!(!super::panel_is_visible(&show.host));
        }
    }

    /// A hide keeps the launcher's webview, and with it a document that has
    /// loaded, while the launcher no longer shows. A hand-over then finds no
    /// shown launcher, so nobody sees the notice there: it stays latched, and
    /// the launcher takes it once it shows again.
    #[tokio::test]
    async fn a_hidden_launcher_whose_document_loaded_is_not_handed_the_notice() {
        use super::{HostSteps, TauriHost};

        let MockNoticeDesk {
            app,
            state,
            handed,
            _dir,
        } = mock_notice_desk();
        let host = "local::hand-over-hidden-loaded";
        let steps = TauriHost {
            app: app.handle().clone(),
            host: host.to_string(),
        };
        settle_launcher(host);
        let visible = super::set(&super::VISIBLE);
        visible.lock().unwrap().remove(host);

        assert!(
            !steps.hand_over().await,
            "a hidden launcher with its document loaded read settled"
        );
        assert_eq!(
            update_ready_events(&handed),
            0,
            "a hidden launcher was handed the notice"
        );
        assert!(state.has_pending_update_ui_replay());

        visible.lock().unwrap().insert(host.to_string());
        assert!(steps.hand_over().await, "the shown launcher read unsettled");
        assert_eq!(update_ready_events(&handed), 1);
        assert!(!state.has_pending_update_ui_replay());
        forget_launcher(host);
    }

    /// A transition can take the host between a holder letting it go and that
    /// holder's hand-over reaching the main thread. The hand-over then finds a
    /// launcher another transition is moving and leaves the notice latched;
    /// the transition hands it over once it lets the host go.
    #[tokio::test]
    async fn a_hand_over_leaves_the_notice_to_a_transition_that_holds_the_host() {
        use super::{HostSteps, TauriHost, TransitionGuard};

        let MockNoticeDesk {
            app,
            state,
            handed,
            _dir,
        } = mock_notice_desk();
        let host = "local::hand-over-moving";
        let steps = TauriHost {
            app: app.handle().clone(),
            host: host.to_string(),
        };
        settle_launcher(host);
        let moving = TransitionGuard::take(host).expect("the host is idle");

        assert!(
            !steps.hand_over().await,
            "a launcher another transition moves read settled"
        );
        assert_eq!(
            update_ready_events(&handed),
            0,
            "a launcher another transition moves was handed the notice"
        );
        assert!(state.has_pending_update_ui_replay());

        drop(moving);
        assert!(
            steps.hand_over().await,
            "the launcher read unsettled once the transition let the host go"
        );
        assert_eq!(update_ready_events(&handed), 1);
        assert!(!state.has_pending_update_ui_replay());
        forget_launcher(host);
    }

    /// A first load that finishes while the show waits for the page's answer
    /// to its shown stage counts for that show: the show reads the document
    /// once the page has answered, so a show for attention reports a
    /// listening launcher, and its hand-over delivers the notice.
    #[tokio::test]
    async fn a_launcher_load_that_finishes_before_the_page_answers_counts_for_its_show() {
        use crate::LauncherPresentation;

        let host = "lib-attention-load-before-answer::w-1";
        let (driver, state, _dir) = notice_desk();
        let mut show = ScriptedShow::new(host, false, true).delivering_to(&driver, &state);
        show.load_during_show = true;
        let show = Arc::new(show);

        let presentation = super::attend(super::claim_attention_host(host), &*show).await;

        assert_eq!(
            show.handed_over(),
            Some(false),
            "fixture: the load did not finish under the running show"
        );
        assert_eq!(
            presentation,
            LauncherPresentation::Listening,
            "a load that finished before the page answered did not count for the show"
        );
        assert_eq!(
            driver.emitted_update_versions(),
            vec![NOTICE_VERSION.to_string()]
        );
        assert!(!state.has_pending_update_ui_replay());
        forget_launcher(host);
    }

    #[tokio::test]
    async fn failed_visibility_does_not_record_visible_or_consume_pending_update_replay() {
        use crate::LauncherPresentation;

        let host = "local::visibility-fail";
        forget_launcher(host);
        let mut reverted = false;
        let mut focused = false;
        let shown = super::apply_show_visibility(
            host,
            || Err("set_visible failed"),
            || reverted = true,
            || focused = true,
        );
        assert!(!shown, "failed set_visible must return false");
        assert!(reverted, "failed set_visible must invoke revert hook");
        assert!(!focused, "failed set_visible must not focus webview");
        assert!(
            !super::panel_is_visible(host),
            "failed set_visible must not record host in VISIBLE"
        );

        let (driver, state, _dir) = notice_desk();
        let show = Arc::new(ScriptedShow::new(host, false, false).delivering_to(&driver, &state));
        let presentation = super::attend(super::claim_attention_host(host), &*show).await;
        assert_eq!(presentation, LauncherPresentation::NotShown);
        assert_eq!(show.hand_over_calls(), 0);
        assert!(!super::panel_is_visible(host));
        assert!(
            state.has_pending_update_ui_replay(),
            "failed visibility must retain pending update replay"
        );
        assert!(driver.emitted_update_versions().is_empty());
        forget_launcher(host);
    }

    #[tokio::test]
    async fn not_shown_presentation_does_not_run_hand_over_or_consume_update_replay() {
        use crate::LauncherPresentation;

        // 1. NotAnswered even when loaded and subscribed.
        {
            let host = "local::not-shown-unanswered";
            let (driver, state, _dir) = notice_desk();
            let mut show = ScriptedShow::new(host, false, true).delivering_to(&driver, &state);
            show.shown_answers = false;
            super::launcher_page_load(host, true);
            super::register_update_listener(host, "doc-unanswered");
            let show = Arc::new(show);

            let res = super::attend(super::claim_attention_host(host), &*show).await;
            assert_eq!(res, LauncherPresentation::NotShown);
            assert_eq!(show.hand_over_calls(), 0);
            assert!(state.has_pending_update_ui_replay());
            assert!(driver.emitted_update_versions().is_empty());
            forget_launcher(host);
        }

        // 2. AwaitingListener still unready when guard drops.
        {
            let host = "local::not-shown-awaiting";
            let (driver, state, _dir) = notice_desk();
            let show =
                Arc::new(ScriptedShow::new(host, false, true).delivering_to(&driver, &state));

            let res = super::attend(super::claim_attention_host(host), &*show).await;
            assert_eq!(res, LauncherPresentation::NotShown);
            assert_eq!(show.hand_over_calls(), 0);
            assert!(state.has_pending_update_ui_replay());
            assert!(driver.emitted_update_versions().is_empty());
            forget_launcher(host);
        }

        // 3. ShowFailed (error from show).
        {
            let host = "local::not-shown-failed";
            let (driver, state, _dir) = notice_desk();
            let show = ScriptedShow::new(host, false, true).delivering_to(&driver, &state);
            *show.show_error.lock().unwrap() = Some("build failed".to_string());
            let show = Arc::new(show);

            let res = super::attend(super::claim_attention_host(host), &*show).await;
            assert_eq!(res, LauncherPresentation::ShowFailed);
            assert_eq!(show.hand_over_calls(), 0);
            assert!(state.has_pending_update_ui_replay());
            assert!(driver.emitted_update_versions().is_empty());
            forget_launcher(host);
        }

        // 4. AttentionStart::NotReady on visible but unready host.
        {
            let host = "local::not-shown-not-ready";
            let (driver, state, _dir) = notice_desk();
            let show =
                Arc::new(ScriptedShow::new(host, false, true).delivering_to(&driver, &state));
            super::set(&super::VISIBLE)
                .lock()
                .unwrap()
                .insert(host.to_string());

            let start = super::claim_attention_host(host);
            assert!(matches!(start, super::AttentionStart::NotReady));
            let res = super::attend(start, &*show).await;
            assert_eq!(res, LauncherPresentation::NotShown);
            assert_eq!(show.hand_over_calls(), 0);
            assert!(state.has_pending_update_ui_replay());
            assert!(driver.emitted_update_versions().is_empty());
            forget_launcher(host);
        }
    }

    #[tokio::test]
    async fn loaded_launcher_document_without_update_listener_retains_pending_update_replay() {
        use super::{HostSteps, TauriHost};

        let MockNoticeDesk {
            app,
            state,
            handed,
            _dir,
        } = mock_notice_desk();
        let host = "local::loaded-no-listener";
        forget_launcher(host);
        super::set(&super::VISIBLE)
            .lock()
            .unwrap()
            .insert(host.to_string());
        let steps = TauriHost {
            app: app.handle().clone(),
            host: host.to_string(),
        };

        // Page finished loading, but no `desktop-update-ready` listener has
        // subscribed yet.
        assert!(super::launcher_load_event(&steps, true));
        assert!(!super::launcher_ready_for_update(host));
        assert!(matches!(
            super::claim_attention_host(host),
            super::AttentionStart::NotReady
        ));
        assert!(!steps.hand_over().await);
        assert_eq!(update_ready_events(&handed), 0);
        assert!(
            state.has_pending_update_ui_replay(),
            "loaded document without update listener must retain pending replay"
        );

        // Unrelated event or empty docToken does not register a listener.
        let ignored_event: IpcMessage = serde_json::from_str(
            r#"{"id":0,"docToken":"doc-1","cmd":"__chan_launcher_event_subscribed","event":"auth-changed"}"#,
        )
        .unwrap();
        assert!(super::handle_event_subscription_ipc(
            app.handle(),
            host,
            &ignored_event
        ));
        let empty_token: IpcMessage = serde_json::from_str(
            r#"{"id":0,"docToken":"","cmd":"__chan_launcher_event_subscribed","event":"desktop-update-ready"}"#,
        )
        .unwrap();
        assert!(super::handle_event_subscription_ipc(
            app.handle(),
            host,
            &empty_token
        ));
        assert_eq!(super::update_listener_token(host), None);
        assert!(state.has_pending_update_ui_replay());

        // Subscribing only desktop-update-ready is not enough until
        // launcher-notice subscribes under the same docToken.
        let sub_update: IpcMessage = serde_json::from_str(
            r#"{"id":0,"docToken":"doc-live","cmd":"__chan_launcher_event_subscribed","event":"desktop-update-ready"}"#,
        )
        .unwrap();
        assert!(super::handle_event_subscription_ipc(
            app.handle(),
            host,
            &sub_update
        ));
        assert_eq!(super::update_listener_token(host), None);
        assert_eq!(update_ready_events(&handed), 0);
        assert!(state.has_pending_update_ui_replay());

        // Subscribing launcher-notice under the same docToken completes
        // readiness and triggers checked delivery.
        let sub_notice: IpcMessage = serde_json::from_str(
            r#"{"id":0,"docToken":"doc-live","cmd":"__chan_launcher_event_subscribed","event":"launcher-notice"}"#,
        )
        .unwrap();
        assert!(super::handle_event_subscription_ipc(
            app.handle(),
            host,
            &sub_notice
        ));
        assert_eq!(
            super::update_listener_token(host).as_deref(),
            Some("doc-live")
        );
        assert_eq!(update_ready_events(&handed), 1);
        assert!(!state.has_pending_update_ui_replay());

        // Unsubscribe with mismatched token keeps the live token; matching
        // token drops readiness.
        let wrong_unsub: IpcMessage = serde_json::from_str(
            r#"{"id":0,"docToken":"doc-stale","cmd":"__chan_launcher_event_unsubscribed","event":"desktop-update-ready"}"#,
        )
        .unwrap();
        assert!(super::handle_event_subscription_ipc(
            app.handle(),
            host,
            &wrong_unsub
        ));
        assert_eq!(
            super::update_listener_token(host).as_deref(),
            Some("doc-live")
        );
        let match_unsub: IpcMessage = serde_json::from_str(
            r#"{"id":0,"docToken":"doc-live","cmd":"__chan_launcher_event_unsubscribed","event":"desktop-update-ready"}"#,
        )
        .unwrap();
        assert!(super::handle_event_subscription_ipc(
            app.handle(),
            host,
            &match_unsub
        ));
        assert_eq!(super::update_listener_token(host), None);
        let match_notice_unsub: IpcMessage = serde_json::from_str(
            r#"{"id":0,"docToken":"doc-live","cmd":"__chan_launcher_event_unsubscribed","event":"launcher-notice"}"#,
        )
        .unwrap();
        assert!(super::handle_event_subscription_ipc(
            app.handle(),
            host,
            &match_notice_unsub
        ));
        assert_eq!(super::update_listener_token(host), None);
        forget_launcher(host);
    }

    #[tokio::test]
    async fn borrowed_launcher_map_eval_failure_and_zero_subscribers_retain_exact_pending_replay() {
        use super::{HostSteps, TauriHost};
        use std::collections::VecDeque;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use tauri::Listener;

        let dir = tempfile::tempdir().expect("config dir");
        let store = Arc::new(Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(crate::AppState::with_store(store));
        let expected_replay = crate::PendingUpdateUiReplay {
            version: "0.165.0".to_string(),
            installed: false,
            notice_title: "Update postponed".to_string(),
            notice_body: "Exact retained body for 0.165.0.".to_string(),
        };
        state.latch_pending_update_ui_replay(expected_replay.clone());

        let app = tauri::test::mock_app();
        app.manage(Arc::clone(&state));
        let outcomes = Arc::new(Mutex::new(VecDeque::from([
            Err("simulated webview eval failure".to_string()),
            Ok(false),
            Ok(true),
        ])));
        let sink_calls = Arc::new(AtomicUsize::new(0));
        let seen_scripts = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let outcomes_sink = Arc::clone(&outcomes);
        let calls_sink = Arc::clone(&sink_calls);
        let scripts_sink = Arc::clone(&seen_scripts);
        app.manage(TestUpdateDeliverySink(Arc::new(move |host, js| {
            calls_sink.fetch_add(1, Ordering::SeqCst);
            scripts_sink
                .lock()
                .unwrap()
                .push((host.to_string(), js.to_string()));
            outcomes_sink
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or(Ok(false))
        })));

        let bus_updates = Arc::new(Mutex::new(Vec::<String>::new()));
        let bus_updates_cb = Arc::clone(&bus_updates);
        app.listen_any(crate::DESKTOP_UPDATE_READY_EVENT, move |event| {
            bus_updates_cb
                .lock()
                .unwrap()
                .push(event.payload().to_string());
        });
        let bus_notices = Arc::new(Mutex::new(Vec::<String>::new()));
        let bus_notices_cb = Arc::clone(&bus_notices);
        app.listen_any(crate::gateway::LAUNCHER_NOTICE, move |event| {
            bus_notices_cb
                .lock()
                .unwrap()
                .push(event.payload().to_string());
        });

        let host = "local::checked-delivery-failures";
        forget_launcher(host);
        super::set(&super::VISIBLE)
            .lock()
            .unwrap()
            .insert(host.to_string());
        super::launcher_page_load(host, true);
        super::register_update_listener(host, "doc-exact");
        let steps = TauriHost {
            app: app.handle().clone(),
            host: host.to_string(),
        };

        // 1. Borrowed LAUNCHERS map must fail before reaching the sink and
        // retain the exact pending replay.
        let borrow_start = super::LAUNCHERS.with(|launchers| {
            let _held = launchers.borrow_mut();
            super::start_checked_update_delivery_on_main(app.handle(), host)
        });
        assert!(matches!(
            borrow_start,
            super::CheckedDeliveryStart::NotDelivered
        ));
        assert_eq!(sink_calls.load(Ordering::SeqCst), 0);
        assert!(state.has_pending_update_ui_replay());
        assert!(bus_updates.lock().unwrap().is_empty());

        // 2. Eval failure retains the exact pending replay and clears in_flight.
        assert!(!steps.hand_over().await);
        assert_eq!(sink_calls.load(Ordering::SeqCst), 1);
        assert!(state.has_pending_update_ui_replay());
        assert!(bus_updates.lock().unwrap().is_empty());

        // 3. Zero subscribers (`deliver` returned `false`) retains the exact
        // pending replay and clears in_flight.
        assert!(!steps.hand_over().await);
        assert_eq!(sink_calls.load(Ordering::SeqCst), 2);
        assert!(state.has_pending_update_ui_replay());
        assert!(bus_updates.lock().unwrap().is_empty());

        // Verify the retained payload is still byte-for-byte identical.
        let (peek_id, peek_replay) = state
            .begin_pending_update_ui_replay()
            .expect("retained replay must remain available");
        assert_eq!(peek_replay, expected_replay);
        state.fail_pending_update_ui_replay(peek_id);

        // 4. Subsequent acknowledged delivery consumes the exact replay and
        // mirrors both events onto the Tauri bus.
        assert!(steps.hand_over().await);
        assert_eq!(sink_calls.load(Ordering::SeqCst), 3);
        assert!(!state.has_pending_update_ui_replay());
        let recorded = seen_scripts.lock().unwrap();
        let (delivered_host, delivered_js) = recorded.last().expect("delivered script");
        assert_eq!(delivered_host, host);
        assert!(delivered_js.contains("window.__chanLauncherHost.deliver(\"doc-exact\",["));
        assert!(delivered_js.contains("0.165.0"));
        assert!(delivered_js.contains("Exact retained body for 0.165.0."));
        assert_eq!(bus_updates.lock().unwrap().len(), 1);
        assert_eq!(bus_notices.lock().unwrap().len(), 1);
        forget_launcher(host);
    }

    #[test]
    fn launcher_ipc_js_delivery_and_subscription_contract_pin() {
        assert!(LAUNCHER_IPC_JS.contains(
            "const TRACKED_EVENTS = new Set([\"desktop-update-ready\", \"launcher-notice\"]);"
        ));
        assert!(LAUNCHER_IPC_JS.contains("deliver(expectedToken, events) {"));
        assert!(LAUNCHER_IPC_JS
            .contains("if (!Boolean(expectedToken && expectedToken === docToken)) return false;"));
        assert!(LAUNCHER_IPC_JS
            .contains("if (!Array.isArray(events) || events.length === 0) return false;"));
        assert!(LAUNCHER_IPC_JS
            .contains("if (!item || typeof item.event !== \"string\") return false;"));
        assert!(LAUNCHER_IPC_JS
            .contains("if ((listeners.get(item.event)?.size ?? 0) === 0) return false;"));
        assert!(LAUNCHER_IPC_JS
            .contains("if (window.__chanLauncherHost.emit(item.event, item.payload) <= 0) {"));
        assert!(LAUNCHER_IPC_JS.contains("return delivered;"));
        assert!(LAUNCHER_IPC_JS.contains("TRACKED_EVENTS.has(event)"));
        assert!(LAUNCHER_IPC_JS.contains("cmd: \"__chan_launcher_event_subscribed\""));
        assert!(LAUNCHER_IPC_JS.contains("cmd: \"__chan_launcher_event_unsubscribed\""));

        let js = super::checked_update_replay_js(
            "tok-\"1\"",
            r#"{"version":"0.165.0","installed":false}"#,
            r#"{"id":"ntc-0001","kind":"warning"}"#,
        );
        assert_eq!(
            js,
            r#"Boolean(window.__chanLauncherHost&&window.__chanLauncherHost.deliver("tok-\"1\"",[{"event":"desktop-update-ready","payload":{"version":"0.165.0","installed":false}},{"event":"launcher-notice","payload":{"id":"ntc-0001","kind":"warning"}}]))"#
        );
    }

    #[tokio::test]
    async fn launcher_update_replay_requires_both_update_and_notice_listeners_under_same_doc_token()
    {
        use super::{HostSteps, TauriHost};

        let MockNoticeDesk {
            app,
            state,
            handed,
            _dir,
        } = mock_notice_desk();
        let host = "local::dual-listener-token-match";
        forget_launcher(host);
        super::set(&super::VISIBLE)
            .lock()
            .unwrap()
            .insert(host.to_string());
        assert!(super::launcher_page_load(host, true));
        let steps = TauriHost {
            app: app.handle().clone(),
            host: host.to_string(),
        };
        let ipc_msg = |doc_token: &str, cmd: &str, event: &str| IpcMessage {
            id: 0,
            doc_token: doc_token.to_string(),
            cmd: cmd.to_string(),
            event: Some(event.to_string()),
        };

        // 1. Subscribing only desktop-update-ready under doc-a leaves the host
        // unready and retains the latched replay.
        assert!(super::handle_event_subscription_ipc(
            app.handle(),
            host,
            &ipc_msg(
                "doc-a",
                "__chan_launcher_event_subscribed",
                crate::DESKTOP_UPDATE_READY_EVENT,
            ),
        ));
        assert_eq!(super::update_listener_token(host), None);
        assert!(!super::launcher_ready_for_update(host));
        assert!(!steps.hand_over().await);
        assert_eq!(update_ready_events(&handed), 0);
        assert!(state.has_pending_update_ui_replay());

        // 2. Subscribing launcher-notice under doc-b replaces doc-a instead of
        // merging across document tokens, so the host stays unready.
        assert!(super::handle_event_subscription_ipc(
            app.handle(),
            host,
            &ipc_msg(
                "doc-b",
                "__chan_launcher_event_subscribed",
                crate::gateway::LAUNCHER_NOTICE,
            ),
        ));
        assert_eq!(super::update_listener_token(host), None);
        assert!(!super::launcher_ready_for_update(host));
        assert!(!steps.hand_over().await);
        assert_eq!(update_ready_events(&handed), 0);
        assert!(state.has_pending_update_ui_replay());

        // 3. Subscribing desktop-update-ready under doc-b completes the pair
        // under one document token, delivering once and clearing the replay.
        assert!(super::handle_event_subscription_ipc(
            app.handle(),
            host,
            &ipc_msg(
                "doc-b",
                "__chan_launcher_event_subscribed",
                crate::DESKTOP_UPDATE_READY_EVENT,
            ),
        ));
        assert_eq!(super::update_listener_token(host).as_deref(), Some("doc-b"));
        assert_eq!(update_ready_events(&handed), 1);
        assert!(!state.has_pending_update_ui_replay());

        // 4. Unsubscribing launcher-notice under stale doc-a is ignored.
        assert!(super::handle_event_subscription_ipc(
            app.handle(),
            host,
            &ipc_msg(
                "doc-a",
                "__chan_launcher_event_unsubscribed",
                crate::gateway::LAUNCHER_NOTICE,
            ),
        ));
        assert_eq!(super::update_listener_token(host).as_deref(), Some("doc-b"));

        // 5. Unsubscribing launcher-notice under doc-b drops readiness so a
        // re-latched replay is retained.
        assert!(super::handle_event_subscription_ipc(
            app.handle(),
            host,
            &ipc_msg(
                "doc-b",
                "__chan_launcher_event_unsubscribed",
                crate::gateway::LAUNCHER_NOTICE,
            ),
        ));
        assert_eq!(super::update_listener_token(host), None);
        state.latch_pending_update_ui_replay(crate::PendingUpdateUiReplay {
            version: NOTICE_VERSION.to_string(),
            installed: false,
            notice_title: "Update postponed".to_string(),
            notice_body: "Re-latched update notice.".to_string(),
        });
        assert!(!steps.hand_over().await);
        assert_eq!(update_ready_events(&handed), 1);
        assert!(state.has_pending_update_ui_replay());

        // 6. Re-subscribing launcher-notice under doc-b restores readiness and
        // delivers the re-latched replay.
        assert!(super::handle_event_subscription_ipc(
            app.handle(),
            host,
            &ipc_msg(
                "doc-b",
                "__chan_launcher_event_subscribed",
                crate::gateway::LAUNCHER_NOTICE,
            ),
        ));
        assert_eq!(super::update_listener_token(host).as_deref(), Some("doc-b"));
        assert_eq!(update_ready_events(&handed), 2);
        assert!(!state.has_pending_update_ui_replay());

        // 7. Navigation start and host close each clear both tracked
        // subscriptions so re-subscribing only one event cannot become ready.
        assert!(!super::launcher_page_load(host, false));
        assert_eq!(super::update_listener_token(host), None);
        assert!(super::launcher_page_load(host, true));
        assert!(super::handle_event_subscription_ipc(
            app.handle(),
            host,
            &ipc_msg(
                "doc-b",
                "__chan_launcher_event_subscribed",
                crate::DESKTOP_UPDATE_READY_EVENT,
            ),
        ));
        assert_eq!(super::update_listener_token(host), None);
        assert!(super::handle_event_subscription_ipc(
            app.handle(),
            host,
            &ipc_msg(
                "doc-b",
                "__chan_launcher_event_subscribed",
                crate::gateway::LAUNCHER_NOTICE,
            ),
        ));
        assert_eq!(super::update_listener_token(host).as_deref(), Some("doc-b"));

        super::close_for_host(app.handle(), host);
        assert_eq!(super::update_listener_token(host), None);
        assert!(super::handle_event_subscription_ipc(
            app.handle(),
            host,
            &ipc_msg(
                "doc-b",
                "__chan_launcher_event_subscribed",
                crate::gateway::LAUNCHER_NOTICE,
            ),
        ));
        assert_eq!(super::update_listener_token(host), None);

        forget_launcher(host);
    }
}

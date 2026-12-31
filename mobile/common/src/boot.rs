//! Shared mobile boot for the embedded loopback stack and single WebView.

use std::sync::{Arc, Mutex};

use tauri::{Manager, WebviewUrl, WebviewWindowBuilder};

use crate::config::ConfigStore;
use crate::embedded;
use crate::AppState;

/// Keyboard chord bridge shared with chan-desktop, prefixed for single-webview
/// mobile mode so hardware keyboard chords dispatch SPA commands without
/// invoking desktop-only Tauri IPC commands.
pub(crate) const MOBILE_KEY_BRIDGE_JS: &str = concat!(
    "window.__CHAN_KEY_BRIDGE_MODE__ = 'mobile';\n",
    include_str!("../../../desktop/src-tauri/src/key_bridge.js"),
);

#[cfg(feature = "diagnostic-log")]
const LAUNCHER_FIRST_PAINT_SCRIPT: &str = r#"(function () {
  if (location.hostname !== '127.0.0.1' || !window.PerformanceObserver ||
      !PerformanceObserver.supportedEntryTypes.includes('paint')) return;
  var observer = new PerformanceObserver(function (list) {
    for (var entry of list.getEntries()) {
      if (entry.name !== 'first-paint') continue;
      observer.disconnect();
      var invoke = window.__TAURI_INTERNALS__ && window.__TAURI_INTERNALS__.invoke;
      if (invoke) invoke('native_vocabulary', { firstPaintMs: Math.round(entry.startTime) }).catch(function () {});
      break;
    }
  });
  observer.observe({ type: 'paint', buffered: true });
})();"#;

/// Run a mobile app with the calling platform crate's generated context.
/// The adapter is installed before setup starts native transport or WebView work.
/// Call `chan_workspace::paths::set_app_data_dir` before `run`: the config
/// store resolves its root before the platform factory runs.
pub fn run(
    context: tauri::Context<tauri::Wry>,
    platform_factory: impl FnOnce(tauri::AppHandle) -> Arc<dyn crate::MobilePlatform> + Send + 'static,
) {
    chan_tls::install_default_provider();
    crate::init_tracing();
    tracing::info!(version = env!("CARGO_PKG_VERSION"), "chan-mobile starting");
    let store = Arc::new(Mutex::new(
        ConfigStore::new().expect("failed to init config store"),
    ));
    let state = Arc::new(AppState::with_store(store));
    let state_for_setup = Arc::clone(&state);
    let app = tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .manage(state);
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    let app = app.on_web_content_process_terminate(|webview| {
        crate::on_main_web_content_process_terminated(webview);
    });
    let app = app
        .on_page_load(|webview, payload| {
            if webview.label() == "main" {
                #[cfg(feature = "diagnostic-log")]
                match payload.event() {
                    tauri::webview::PageLoadEvent::Started => {
                        crate::timing::mark("webview.page_load.start");
                    }
                    tauri::webview::PageLoadEvent::Finished => {
                        crate::timing::mark("webview.page_load.finish");
                    }
                }
            }
            crate::on_main_page_load(webview, payload.event(), payload.url());
        })
        .setup(move |app| {
            let platform = platform_factory(app.handle().clone());
            tracing::info!(build = platform.build_id(), "mobile platform starting");
            crate::platform::install_global(Arc::clone(&platform))
                .map_err(std::io::Error::other)?;
            state_for_setup
                .platform
                .set(platform)
                .map_err(|_| std::io::Error::other("mobile platform initialized more than once"))?;
            // Direct devserver tokens move out of the config here: the
            // platform store exists from the line above, and nothing has
            // read, saved or connected a row yet.
            crate::config::migrate_direct_tokens(&state_for_setup.store)?;
            let key_dir = state_for_setup.store.lock().unwrap().wireguard_dir();
            crate::wireguard_keys::exclude_from_backup(&key_dir);
            let fabric = tauri::async_runtime::block_on(crate::wireguard::Fabric::bind_for_mobile())
                .map_err(std::io::Error::other)?;
            let prepared = {
                let mut store = state_for_setup.store.lock().unwrap();
                let mut config = store.get()?;
                let mut changed = false;
                let prepared = config.gateways.iter_mut().map(|gateway| {
                    let prepared = crate::wireguard::prepare(gateway);
                    changed |= gateway.wireguard_protection != prepared.protection;
                    gateway.wireguard_protection = prepared.protection.clone();
                    (gateway.clone(), prepared)
                }).collect::<Vec<_>>();
                for (_, prepared) in &prepared { prepared.validate().map_err(std::io::Error::other)?; }
                if changed { store.save(&config)?; }
                prepared
            };
            for (_, prepared) in &prepared {
                fabric.protect(&prepared.protection).map_err(std::io::Error::other)?;
            }
            fabric.install_native_proxy().map_err(std::io::Error::other)?;
            let capability = state_for_setup
                .platform()
                .and_then(|platform| platform.install_webview_proxy(fabric.proxy_client()));
            if let Err(reason) = &capability { tracing::warn!(%reason, "WireGuard WebView routing unavailable"); }
            // Android can retry installation from a worker during recovery.
            // WebKit installation is confined to setup on the main thread.
            let proxy_installed = capability.is_ok();
            if proxy_installed || !state_for_setup.platform().is_ok_and(|p| p.needs_proxy_cache()) {
                fabric.set_capability(capability);
            }
            for (gateway, prepared) in prepared {
                fabric.reconcile(&gateway, prepared).map_err(std::io::Error::other)?;
            }
            tauri::async_runtime::block_on(fabric.settled()).map_err(std::io::Error::other)?;
            let _ = state_for_setup.gateway_manager.fabric.set(fabric);
            let app_for_invalidate = app.handle().clone();
            let _ = state_for_setup.gateway_manager.transport_invalidate.set(Arc::new(move |id, change| {
                let state = app_for_invalidate.state::<Arc<AppState>>();
                crate::wireguard::invalidate_native(&app_for_invalidate, &state, id, change);
            }));
            let app_for_reconciled = app.handle().clone();
            let _ = state_for_setup
                .gateway_manager
                .transport_reconciled
                .set(Arc::new(move |id| {
                    crate::mobile_auth::on_transport_reconciled(&app_for_reconciled, id);
                }));

            let registry_deps = embedded::RegistryDeps {
                config_store: Arc::clone(&state_for_setup.store),
                devserver_remove_hook: Arc::clone(&state_for_setup.devserver_remove_hook),
                gateway_remove_hook: Arc::clone(&state_for_setup.gateway_remove_hook),
                gateway_manager: Arc::clone(&state_for_setup.gateway_manager),
                devserver_conns: Arc::clone(&state_for_setup.devservers),
                devserver_connecting: Arc::clone(&state_for_setup.devserver_connecting),
                devserver_feed: Arc::clone(&state_for_setup.devserver_feed),
                server_config_hook: crate::terminal_opacity::config_hook(app.handle().clone()),
            };
            let server =
                tauri::async_runtime::block_on(embedded::EmbeddedServer::start(registry_deps))
                    .map_err(std::io::Error::other)?;
            if state_for_setup.embedded.set(server).is_err() {
                tracing::warn!("embedded local server initialized more than once");
            }
            // The launcher's commands go to its exact origin alone; no static
            // capability names a loopback port.
            if let Some(embedded) = state_for_setup.embedded() {
                if let Err(error) = crate::runtime_capability::mint_launcher_origin_grant(
                    app.handle(),
                    embedded.addr(),
                ) {
                    tracing::error!(%error, "the launcher's origin was not granted its commands");
                }
            }
            // Install the connected-devserver feed source so the launcher
            // merges remote windows + workspaces, mirroring desktop setup.
            if let Some(embedded) = state_for_setup.embedded() {
                let feed = Arc::clone(&state_for_setup.devserver_feed);
                embedded.install_devserver_feed(feed);
            }
            // Fill the registry's remove hook now that the AppHandle
            // exists: the launcher's HTTP DELETE, and an edit that moves a
            // row's address, then reap a live devserver's connection. The
            // disconnect retires the connection before the hook returns, so
            // the HTTP answer already reads disconnected and a Connect after
            // it is not the retired one's; the task finishes the rest. The
            // closure holds only the AppHandle (no Arc cycle) and resolves
            // the AppState from it at call time.
            let app_for_teardown = app.handle().clone();
            let _ = state_for_setup.devserver_remove_hook.set(Arc::new(
                move |id: &str| {
                    let state = Arc::clone(&app_for_teardown.state::<Arc<AppState>>());
                    tauri::async_runtime::spawn(crate::disconnect_devserver(
                        &app_for_teardown,
                        &state,
                        id,
                    ))
                },
            ));
            // The roster poll's node-move handling fires this after tearing
            // the old managed connection down: the row re-enters the normal
            // connect flow with a fresh authenticated entry.
            let app_for_reconnect = app.handle().clone();
            let _ = state_for_setup
                .devserver_reconnect_hook
                .set(Arc::new(move |id: &str| {
                    let app = app_for_reconnect.clone();
                    let id = id.to_string();
                    tauri::async_runtime::spawn(async move {
                        let state = Arc::clone(&app.state::<Arc<AppState>>());
                        if crate::gateway::parse_synthesized_id(&id).is_none() {
                            tracing::warn!(devserver = %id, "reconnect hook fired for a non-gateway row");
                            return;
                        }
                        if let Err(e) =
                            crate::connect_devserver(app, state, id.clone()).await
                        {
                            tracing::warn!(devserver = %id, error = %e, "reconnect after a proxy node move failed");
                        }
                    });
                }));
            // A direct devserver's poll fires this when the devserver rejects
            // the phone's token: a notice names the cause and the row
            // disconnects, so the connect after the edit uses the new token.
            let app_for_rejection = app.handle().clone();
            let _ = state_for_setup.devserver_token_rejected_hook.set(Arc::new(
                move |id: &str, message: &str| {
                    let app = app_for_rejection.clone();
                    let id = id.to_string();
                    let message = message.to_string();
                    tauri::async_runtime::spawn(async move {
                        let state = Arc::clone(&app.state::<Arc<AppState>>());
                        crate::reject_direct_devserver_token(&app, &state, &id, &message).await;
                    });
                },
            ));
            // The gateway analogue: the launcher's HTTP DELETE runs the
            // full cascade (poll stop, rostered-connection teardown, roster
            // drop). The registry's remove already dropped the config row,
            // so the cascade only reaps runtime state.
            let app_for_gw_remove = app.handle().clone();
            let _ = state_for_setup.gateway_remove_hook.set(Arc::new(
                move |id: &str| {
                    let app = app_for_gw_remove.clone();
                    let id = id.to_string();
                    let state = Arc::clone(&app.state::<Arc<AppState>>());
                    tauri::async_runtime::spawn(async move {
                        crate::gateway::cascade_disconnect(
                            &app,
                            &state,
                            &id,
                            crate::gateway::CascadeReason::Removed,
                        )
                        .await;
                    });
                },
            ));
            // A failed install leaves configured gateways refused. Let the
            // recovery worker retry and reconcile them before normal use.
            if proxy_installed {
                if let Err(error) = tauri::async_runtime::block_on(
                    crate::mobile_auth::restart_listeners(app.handle(), &state_for_setup),
                ) {
                    tracing::warn!(%error, "mobile listeners are not proved at boot");
                }
            }
            // A pending WebView cache clean-up holds main on a native page:
            // the launcher opens only once the clear is done.
            let clear_cache = crate::webview_cache::clear_pending(
                &state_for_setup,
                state_for_setup.platform().map_err(std::io::Error::other)?,
            );
            let url = if clear_cache {
                crate::webview_cache::starting_url()
            } else {
                boot_page_url(&state_for_setup).map_err(std::io::Error::other)?
            };
            let (build_url, native_page) = main_build_target(&url);
            record_saved_direct_origins(&state_for_setup);
            // Hand out the app handle before main exists: the platform's
            // guard asks the navigation list about main's first load
            // through it, and the auth leg's bridge opens navigate through
            // it.
            crate::mobile_auth::stash_mobile_app_handle(app.handle());
            let builder =
                WebviewWindowBuilder::new(app.handle(), "main", WebviewUrl::External(build_url))
                    .title("Chan")
                    .initialization_script(MOBILE_KEY_BRIDGE_JS);
            // Only native code chooses where "main" goes: a page's own
            // navigation off the launcher and the connected devservers is
            // cancelled, and a web, mail or phone link goes to the system
            // opener. The WebView asks the same filter about native loads,
            // the build URL included, so every native target is on its list.
            let builder = {
                let app_for_navigation = app.handle().clone();
                let state_for_navigation = Arc::clone(&state_for_setup);
                let gate = crate::navigation::ExternalOpenGate::default();
                builder.on_navigation(move |url| {
                    crate::navigation::filter_main(
                        &app_for_navigation,
                        &state_for_navigation,
                        &gate,
                        url,
                    )
                })
            };
            #[cfg(feature = "diagnostic-log")]
            let builder = builder.initialization_script(LAUNCHER_FIRST_PAINT_SCRIPT);
            // iOS stacks a previous/next/Done bar on the software keyboard.
            // The terminal's key bar and the editor's keyboard bar carry
            // their own hide-keyboard key, so the system bar only costs
            // height: build the webview with no accessory view at all.
            #[cfg(target_os = "ios")]
            let builder = builder.with_input_accessory_view_builder(|_| None);
            // WKWebView cancels an `<a download>` unless the app names its
            // file: save each under the app's temporary directory and offer
            // the finished file through the share sheet.
            #[cfg(target_os = "ios")]
            let builder = {
                let downloads =
                    crate::downloads::Downloads::new(std::env::temp_dir().join("downloads"));
                builder.on_download(move |webview, event| {
                    crate::downloads::on_download(&downloads, webview, event)
                })
            };
            let main = builder.build()?;
            if let Some(page) = native_page {
                main.navigate(page)?;
            }
            let unavailable = !clear_cache && url.scheme() == "data";
            state_for_setup.init_boot_committed_document(url, unavailable);
            crate::proxy_cache::watch(app.handle(), &state_for_setup);
            if unavailable {
                crate::mobile_auth::schedule_listener_recovery(app.handle());
            }
            state_for_setup.platform().map_err(std::io::Error::other)?.on_main_webview_ready();
            // Reconnect enabled gateways from the last run. Never opens a
            // browser: PAT-less rows park as sign-in required until the
            // user taps Connect.
            crate::gateway::autoconnect_enabled_gateways(
                app.handle(),
                &state_for_setup,
            );
            // Start the lifecycle observer that suspends and resyncs the
            // roster across background/foreground.
            state_for_setup
                .platform()
                .map_err(std::io::Error::other)?
                .install_lifecycle_observer()
                .map_err(std::io::Error::other)?;
            // Spawn the window-ops consumer now that the AppHandle exists:
            // it owns the bridge receiver and turns lifecycle requests
            // (gateway connect/disconnect, devserver ops) into action.
            // Without it every bridge op sits unread while its handler
            // awaits a reply forever. The task lives until the channel
            // closes at exit.
            if let Some(rx) = state_for_setup
                .embedded()
                .and_then(|e| e.take_window_ops_rx())
            {
                let app_for_ops = app.handle().clone();
                let state_for_ops = Arc::clone(&state_for_setup);
                tauri::async_runtime::spawn(crate::window_ops::run(
                    app_for_ops,
                    state_for_ops,
                    rx,
                ));
            }
            if clear_cache {
                crate::webview_cache::start_clear(
                    app.handle(),
                    state_for_setup.platform().map_err(std::io::Error::other)?,
                    crate::webview_cache::CLEAR_TIMEOUT,
                );
            }
            Ok(())
        })
        .invoke_handler(crate::app_invoke_handler())
        .build(context)
        .expect("error building tauri application");
    app.run(|app, event| match event {
        tauri::RunEvent::WindowEvent {
            label,
            event: tauri::WindowEvent::Destroyed,
            ..
        } if label == "main" => {
            crate::on_main_window_destroyed(app);
        }
        #[cfg(target_os = "ios")]
        tauri::RunEvent::SceneRequested { .. } => {
            crate::ensure_main_window_for_scene(app);
        }
        _ => {}
    });
}

/// What `"main"` is built on, and the native page it then navigates to, for
/// boot's first page `url`. Tauri builds no webview on a `data:` URL without
/// its `webview-data-url` feature, and navigates to one, so a native page
/// is opened by building `"main"` blank and navigating there.
pub(crate) fn main_build_target(url: &url::Url) -> (url::Url, Option<url::Url>) {
    if url.scheme() == "data" {
        let blank = "about:blank".parse().expect("about:blank parses");
        (blank, Some(url.clone()))
    } else {
        (url.clone(), None)
    }
}

/// Open on `"main"` what boot opens once the WebView cache clean-up is done
/// ([`crate::webview_cache`]): the launcher, or the native Computers page and
/// the listener recovery while the listeners are not proved.
pub(crate) fn open_main_after_clear<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &AppState,
    main: &tauri::WebviewWindow<R>,
) {
    match boot_page_url(state) {
        Ok(url) if url.scheme() != "data" => {
            if let Err(error) = crate::mobile_auth::navigate_main_to_launcher(main, state) {
                tracing::warn!(%error, "opening the launcher after the cache clean-up failed");
            }
        }
        _ => {
            crate::show_computers_unavailable(main, state);
            crate::mobile_auth::schedule_listener_recovery(app);
        }
    }
}

/// Record each saved direct devserver's origin as one of chan's own, so a
/// link carrying its bearer in `t` never reaches the system opener, whether
/// or not this process connects it. Read once before `"main"` exists: the
/// navigation filter runs on the UI thread and reads memory only.
fn record_saved_direct_origins(state: &AppState) {
    let config = state.store.lock().unwrap().get();
    let saved = match config {
        Ok(config) => config.devservers,
        Err(error) => {
            tracing::warn!(
                %error,
                "saved devservers unreadable; their origins count as chan's once connected"
            );
            return;
        }
    };
    for row in saved {
        if let Ok(conn) = crate::devserver::direct_conn(&row.url, "") {
            state
                .devservers
                .record_known_origin(crate::devserver::conn_base_origin(&conn));
        }
    }
}

pub(crate) fn launcher_ready(state: &AppState) -> bool {
    state.webview_transport_ready()
        && state.gateway_manager.fabric.get().is_some()
        && state
            .embedded()
            .is_some_and(|server| server.listener_started() && !server.origin_unproved())
}

pub(crate) fn boot_page_url(state: &AppState) -> Result<url::Url, String> {
    if launcher_ready(state) {
        crate::mobile_auth::mobile_launcher_url(state)
    } else {
        Ok(crate::computers_unavailable_url())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Boot hands every page-load event of the WebView to the page hooks, the
    /// starts included: a start retires the page it replaces, so a launcher
    /// that a page script navigates away stops taking notices. The mock
    /// runtime cannot run boot, so the call is pinned as the hook's last
    /// statement, outside any filter.
    #[test]
    fn boot_hands_every_page_load_event_to_the_page_hooks() {
        const BOOT_RS: &str = include_str!("boot.rs");
        let hook = BOOT_RS
            .split_once(".on_page_load(|webview, payload| {")
            .expect("boot installs a page-load hook")
            .1;
        let hook = &hook[..hook.find(".setup(").expect("setup follows")];
        assert!(
            hook.ends_with(
                "\n            crate::on_main_page_load(webview, payload.event(), payload.url());\n        })\n        "
            ),
            "the hook ends by running the page hooks for every event: {hook}"
        );
    }

    #[test]
    fn boot_intercepts_web_content_process_termination_on_apple() {
        const BOOT_RS: &str = include_str!("boot.rs");
        let prod = BOOT_RS.split_once("#[cfg(test)]").unwrap().0;
        assert!(
            prod.contains(".on_web_content_process_terminate(|webview| {"),
            "boot must install on_web_content_process_terminate so Tauri does not reload while WireGuard is suspended"
        );
        assert!(
            prod.contains("crate::on_main_web_content_process_terminated(webview);"),
            "boot must delegate WebContent process termination to crate::on_main_web_content_process_terminated"
        );
    }

    #[test]
    fn boot_rebuilds_main_on_ios_scene_requested() {
        const BOOT_RS: &str = include_str!("boot.rs");
        let prod = BOOT_RS.split_once("#[cfg(test)]").unwrap().0;
        assert!(
            prod.contains("tauri::RunEvent::SceneRequested"),
            "boot must handle iOS SceneRequested to recreate main after sceneDidDisconnect"
        );
        assert!(
            prod.contains("crate::ensure_main_window_for_scene(app);"),
            "boot must rebuild main via crate::ensure_main_window_for_scene"
        );
    }

    /// Boot grants the launcher's commands to the embedded server's origin
    /// once it is bound and before the listeners are proved and the main
    /// webview is built. The mock runtime cannot run boot, so the order is
    /// pinned on the source.
    #[test]
    fn boot_grants_the_launchers_origin_before_any_page() {
        const BOOT_RS: &str = include_str!("boot.rs");
        let setup = BOOT_RS.split_once("#[cfg(test)]").unwrap().0;
        let start = setup
            .find("EmbeddedServer::start(")
            .expect("boot starts the server");
        let grant = setup
            .find("runtime_capability::mint_launcher_origin_grant(")
            .expect("boot grants the launcher's origin");
        let prove = setup
            .find("restart_listeners(")
            .expect("boot proves the listeners");
        let main = setup
            .find("WebviewWindowBuilder::new(")
            .expect("boot builds main");
        assert!(start < grant && grant < prove && prove < main);
    }

    /// Boot keeps the WireGuard key directory out of device backups at each
    /// start, once the platform is installed, which also covers keys an
    /// older build wrote. The mock runtime cannot run boot, so the call is
    /// pinned on the source.
    #[test]
    fn boot_excludes_the_key_directory_from_backups_at_each_start() {
        const BOOT_RS: &str = include_str!("boot.rs");
        let setup = BOOT_RS.split_once("#[cfg(test)]").unwrap().0;
        let install = setup
            .find("crate::platform::install_global(")
            .expect("boot installs the platform");
        let exclude = setup
            .find("crate::wireguard_keys::exclude_from_backup(")
            .expect("boot excludes the key directory from backups");
        assert!(install < exclude);
    }

    /// Boot moves direct devserver tokens into the platform store once the
    /// platform is installed and before setup first reads the config or
    /// starts the server that serves the registry. The mock runtime cannot
    /// run boot, so the order is pinned on the source.
    #[test]
    fn boot_moves_direct_tokens_before_the_first_config_read() {
        const BOOT_RS: &str = include_str!("boot.rs");
        let setup = BOOT_RS.split_once("#[cfg(test)]").unwrap().0;
        let installed = setup
            .find(".platform\n                .set(platform)")
            .expect("boot installs the platform");
        let migrate = setup
            .find("crate::config::migrate_direct_tokens(&state_for_setup.store)?;")
            .expect("boot moves direct devserver tokens");
        let read = setup.find("store.get()?").expect("boot reads the config");
        let start = setup
            .find("EmbeddedServer::start(")
            .expect("boot starts the server");
        assert!(installed < migrate && migrate < read && read < start);
    }

    /// Tauri builds no webview on a `data:` URL without its
    /// `webview-data-url` feature: the build fails, and boot with it. So boot,
    /// which opens the native Computers page while the listeners are not
    /// proved, builds `"main"` blank and then navigates it there. The mock
    /// runtime cannot run boot, so the order is pinned on the source.
    #[test]
    fn boot_builds_main_blank_for_a_native_page() {
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let refused = WebviewWindowBuilder::new(
            &app,
            "refused",
            WebviewUrl::External(crate::computers_unavailable_url()),
        )
        .build();
        assert!(
            refused.is_err(),
            "Tauri builds on a data: URL now; the blank build can go"
        );
        const BOOT_RS: &str = include_str!("boot.rs");
        let setup = BOOT_RS.split_once("#[cfg(test)]").unwrap().0;
        let target = setup
            .find("let (build_url, native_page) = main_build_target(&url);")
            .expect("boot picks what main is built on");
        let build = setup
            .find("WebviewUrl::External(build_url)")
            .expect("main is built on it");
        let built = setup
            .find("let main = builder.build()?;")
            .expect("boot keeps the window it built");
        let navigate = setup
            .find("main.navigate(page)?;")
            .expect("then navigates it to the native page");
        assert!(target < build && build < built && built < navigate);
    }

    /// Only a native page is built blank, and the blank window then shows it.
    #[test]
    fn main_is_built_blank_only_for_a_native_page() {
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let page = crate::computers_unavailable_url();
        let (build_url, native_page) = main_build_target(&page);
        assert_eq!(build_url.as_str(), "about:blank");
        let main = WebviewWindowBuilder::new(&app, "main", WebviewUrl::External(build_url))
            .build()
            .expect("a blank main builds");
        main.navigate(native_page.expect("then the native page"))
            .unwrap();
        assert_eq!(main.url().unwrap(), page);
        let launcher: url::Url = "http://127.0.0.1:8471/?t=tok".parse().unwrap();
        assert_eq!(main_build_target(&launcher), (launcher.clone(), None));
    }

    /// While the one-time WebView cache clean-up is pending, boot builds
    /// main on the native starting page, leaves the listener recovery to the
    /// clean-up's end, and starts the clear only after its setup is done.
    /// The mock runtime cannot run boot, so the order is pinned on the source.
    #[test]
    fn boot_holds_the_launcher_until_the_cache_clean_up() {
        const BOOT_RS: &str = include_str!("boot.rs");
        let setup = BOOT_RS.split_once("#[cfg(test)]").unwrap().0;
        let pending = setup
            .find("let clear_cache = crate::webview_cache::clear_pending(\n                &state_for_setup,")
            .expect("boot asks whether the clean-up is pending");
        let page = setup
            .find("crate::webview_cache::starting_url()")
            .expect("boot opens the starting page while it is");
        let main = setup.find("WebviewWindowBuilder::new(").unwrap();
        let recovery = setup
            .find("let unavailable = !clear_cache && url.scheme() == \"data\";")
            .expect("the clean-up's end, not boot, schedules recovery");
        let clear = setup
            .find("if clear_cache {\n                crate::webview_cache::start_clear(")
            .expect("boot starts the clear when it is pending");
        let end = setup.rfind("Ok(())").unwrap();
        assert!(
            pending < page && page < main && main < recovery && recovery < clear && clear < end
        );
    }

    /// On iOS boot builds main with the download hook, so WebKit saves an
    /// `<a download>` under the app's temporary directory rather than
    /// cancelling it. The mock runtime cannot run boot, so the hook is
    /// pinned on the source: iOS only, on main's builder, before it builds.
    #[test]
    fn boot_hands_mains_downloads_to_the_download_hook_on_ios() {
        const BOOT_RS: &str = include_str!("boot.rs");
        let setup = BOOT_RS.split_once("#[cfg(test)]").unwrap().0;
        let main = setup.find("WebviewWindowBuilder::new(").unwrap();
        let hook = setup
            .find(concat!(
                "#[cfg(target_os = \"ios\")]\n",
                "            let builder = {\n",
                "                let downloads =\n",
                "                    crate::downloads::Downloads::new(std::env::temp_dir().join(\"downloads\"));\n",
                "                builder.on_download(move |webview, event| {\n",
                "                    crate::downloads::on_download(&downloads, webview, event)\n",
            ))
            .expect("boot installs the download hook on iOS");
        let build = setup.find("let main = builder.build()?;").unwrap();
        assert!(main < hook && hook < build);
    }

    /// Boot builds main with the navigation filter, unconditionally and
    /// before it builds, so the build URL and every later load pass it. The
    /// mock runtime never calls a navigation handler, so the filter is
    /// pinned on the source.
    #[test]
    fn boot_filters_every_navigation_of_main() {
        const BOOT_RS: &str = include_str!("boot.rs");
        let setup = BOOT_RS.split_once("#[cfg(test)]").unwrap().0;
        let main = setup.find("WebviewWindowBuilder::new(").unwrap();
        let filter = setup
            .find(concat!(
                "the build URL included, so every native target is on its list.\n",
                "            let builder = {\n",
                "                let app_for_navigation = app.handle().clone();\n",
                "                let state_for_navigation = Arc::clone(&state_for_setup);\n",
                "                let gate = crate::navigation::ExternalOpenGate::default();\n",
                "                builder.on_navigation(move |url| {\n",
                "                    crate::navigation::filter_main(\n",
                "                        &app_for_navigation,\n",
                "                        &state_for_navigation,\n",
                "                        &gate,\n",
                "                        url,\n",
                "                    )\n",
                "                })\n",
                "            };\n",
            ))
            .expect("boot filters main's navigations");
        let build = setup.find("let main = builder.build()?;").unwrap();
        assert!(main < filter && filter < build);
        assert_eq!(
            setup.matches(".on_navigation(").count(),
            1,
            "main has one navigation filter"
        );
    }

    /// The remove hook disconnects at the call, so the connection is
    /// retired before the registry answers, and spawns only the rest. The
    /// mock runtime cannot run boot, so the hook is pinned on the source.
    #[test]
    fn boot_retires_a_removed_devserver_before_the_hook_returns() {
        const BOOT_RS: &str = include_str!("boot.rs");
        let setup = BOOT_RS.split_once("#[cfg(test)]").unwrap().0;
        assert!(
            setup.contains(concat!(
                "            let _ = state_for_setup.devserver_remove_hook.set(Arc::new(\n",
                "                move |id: &str| {\n",
                "                    let state = Arc::clone(&app_for_teardown.state::<Arc<AppState>>());\n",
                "                    tauri::async_runtime::spawn(crate::disconnect_devserver(\n",
                "                        &app_for_teardown,\n",
                "                        &state,\n",
                "                        id,\n",
                "                    ))\n",
                "                },\n",
                "            ));\n",
            )),
            "the remove hook disconnects before it spawns"
        );
    }

    /// Boot hands out the app handle before it builds main, so the
    /// platform's guard can ask the navigation list about main's first
    /// load. The mock runtime cannot run boot, so the order is pinned on the
    /// source.
    #[test]
    fn boot_hands_out_the_app_handle_before_main_exists() {
        const BOOT_RS: &str = include_str!("boot.rs");
        let setup = BOOT_RS.split_once("#[cfg(test)]").unwrap().0;
        let stash = setup
            .find("crate::mobile_auth::stash_mobile_app_handle(app.handle());")
            .expect("boot hands out the app handle");
        let main = setup.find("WebviewWindowBuilder::new(").unwrap();
        assert!(stash < main);
        assert_eq!(setup.matches("stash_mobile_app_handle(").count(), 1);
    }

    /// Boot records the saved direct devservers' origins before it builds
    /// main, whose filter reads memory only. The mock runtime cannot run
    /// boot, so the order is pinned on the source.
    #[test]
    fn boot_records_saved_direct_origins_before_main_exists() {
        const BOOT_RS: &str = include_str!("boot.rs");
        let setup = BOOT_RS.split_once("#[cfg(test)]").unwrap().0;
        let record = setup
            .find("            record_saved_direct_origins(&state_for_setup);\n")
            .expect("boot records the saved direct origins");
        let main = setup.find("WebviewWindowBuilder::new(").unwrap();
        assert!(record < main);
    }

    /// A saved direct devserver's origin is chan's own from boot, connected
    /// or not: a link carrying its bearer never reaches the system opener,
    /// while a link to any other site, or one there without `t`, does.
    #[test]
    fn a_saved_direct_devservers_bearer_link_is_refused_from_boot() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(
            &path,
            r#"{"devservers":[
                {"id":"lan","url":"http://192.168.1.40:8080"},
                {"id":"tail","url":"https://Saved.Tail1234.ts.net:443"}
            ]}"#,
        )
        .unwrap();
        let state = AppState::with_store(Arc::new(Mutex::new(ConfigStore::at_path(path))));
        record_saved_direct_origins(&state);
        assert!(state
            .devservers
            .has_known_origin("http://192.168.1.40:8080"));
        assert!(state
            .devservers
            .has_known_origin("https://saved.tail1234.ts.net"));
        assert!(!state.devservers.is_connected("lan"));

        let gate = crate::navigation::ExternalOpenGate::default();
        let now = std::time::Instant::now();
        let mut opened = Vec::new();
        for text in [
            "http://192.168.1.40:8080/api/notes-1/index.html?t=s3cr3t",
            "https://saved.tail1234.ts.net/?w=w-1&t=s3cr3t",
        ] {
            assert!(!crate::navigation::filter_main_with(
                &state,
                &text.parse().unwrap(),
                now,
                &gate,
                |target| opened.push(target)
            ));
        }
        assert!(opened.is_empty(), "{opened:?}");
        for (n, text) in (0u32..).zip([
            "http://192.168.1.40:8080/api/notes-1/index.html",
            "https://elsewhere.example/watch?t=42s",
        ]) {
            let at = now + crate::navigation::EXTERNAL_OPEN_INTERVAL * n;
            assert!(!crate::navigation::filter_main_with(
                &state,
                &text.parse().unwrap(),
                at,
                &gate,
                |target| opened.push(target)
            ));
        }
        assert_eq!(
            opened,
            [
                "http://192.168.1.40:8080/api/notes-1/index.html",
                "https://elsewhere.example/watch?t=42s"
            ]
        );
    }

    #[tokio::test]
    async fn boot_stays_on_native_page_until_listener_proof_is_set() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(Mutex::new(ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(AppState::with_store(store));
        let embedded = embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state.embedded.set(embedded).ok().unwrap();

        assert_eq!(boot_page_url(&state).unwrap().scheme(), "data");
        // Choosing a URL cannot commit it on a WebView that might fail to build.
        assert!(!state.is_computers_error_page());
        state
            .listeners_proved
            .store(true, std::sync::atomic::Ordering::Release);
        assert_eq!(boot_page_url(&state).unwrap().scheme(), "data");
        let fabric = crate::wireguard::tests::fabric().await;
        state
            .gateway_manager
            .fabric
            .set(Arc::clone(&fabric))
            .ok()
            .unwrap();
        state
            .listeners_proved
            .store(false, std::sync::atomic::Ordering::Release);
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(Arc::clone(&state));
        fabric.queue_proxy_probe_for_test(Ok(true));
        crate::mobile_auth::restart_listeners(app.handle(), &state)
            .await
            .unwrap();
        assert_eq!(
            boot_page_url(&state).unwrap(),
            crate::mobile_auth::mobile_launcher_url(&state).unwrap()
        );
    }

    /// Boot injects the shared key bridge onto `"main"` unconditionally at
    /// construction, before any platform-gated builder step. The mock runtime
    /// does not execute init scripts, so the chained constructor expression is
    /// pinned directly on the source alongside a single builder count and zero
    /// `cfg` gates between `.setup(` and `"main"`'s construction.
    #[test]
    fn boot_installs_mobile_key_bridge_unconditionally_on_main() {
        const BOOT_RS: &str = include_str!("boot.rs");
        let prod = BOOT_RS.split_once("#[cfg(test)]").unwrap().0;
        assert_eq!(
            prod.matches("WebviewWindowBuilder::new(").count(),
            1,
            "boot builds exactly one WebviewWindowBuilder"
        );
        let setup_start = prod
            .find(".setup(move |app| {")
            .expect("boot registers a setup closure");
        let setup_body = &prod[setup_start..];
        let main_ctor = concat!(
            "            let builder =\n",
            "                WebviewWindowBuilder::new(app.handle(), \"main\", WebviewUrl::External(build_url))\n",
            "                    .title(\"Chan\")\n",
            "                    .initialization_script(MOBILE_KEY_BRIDGE_JS);\n",
        );
        let main_pos = setup_body
            .find(main_ctor)
            .expect("main WebviewWindowBuilder chains MOBILE_KEY_BRIDGE_JS directly");
        let before_main = &setup_body[..main_pos];
        assert!(
            !before_main.contains("#[cfg") && !before_main.contains("#![cfg"),
            "no cfg gate may precede main WebviewWindowBuilder construction inside setup"
        );
        let build_pos = setup_body
            .find("let main = builder.build()?;")
            .expect("main builder is built in setup");
        assert!(main_pos < build_pos);
    }

    /// The mobile key bridge prepends the mobile mode flag ahead of the shared
    /// desktop bridge script so layout resolution and guards never fork.
    #[test]
    fn mobile_key_bridge_prepends_mobile_mode_to_shared_bridge() {
        const SHARED_KEY_BRIDGE: &str =
            include_str!("../../../desktop/src-tauri/src/key_bridge.js");
        assert!(
            MOBILE_KEY_BRIDGE_JS.starts_with("window.__CHAN_KEY_BRIDGE_MODE__ = 'mobile';\n"),
            "mobile key bridge must set __CHAN_KEY_BRIDGE_MODE__ before the shared script"
        );
        assert!(
            MOBILE_KEY_BRIDGE_JS.ends_with(SHARED_KEY_BRIDGE),
            "mobile key bridge must embed desktop/src-tauri/src/key_bridge.js verbatim"
        );
        assert!(MOBILE_KEY_BRIDGE_JS.contains("__CHAN_KEY_BRIDGE__"));
        assert!(MOBILE_KEY_BRIDGE_JS.contains("window.top"));
        assert!(MOBILE_KEY_BRIDGE_JS.contains("window.__CHAN_KEY_BRIDGE_MODE__ === 'mobile'"));
    }
}

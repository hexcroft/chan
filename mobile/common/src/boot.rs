//! Shared mobile boot for the embedded loopback stack and single WebView.

use std::sync::{Arc, Mutex};

use tauri::{Manager, WebviewUrl, WebviewWindowBuilder};

use crate::config::ConfigStore;
use crate::embedded;
use crate::AppState;

/// Keyboard chord bridge shared with chan-desktop, prefixed for single-webview
/// mobile mode so hardware keyboard chords dispatch SPA commands without
/// invoking desktop-only Tauri IPC commands.
const MOBILE_KEY_BRIDGE_JS: &str = concat!(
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
        .manage(state)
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
                .and_then(|platform| platform.install_webview_proxy(fabric.address()));
            if let Err(reason) = &capability { tracing::warn!(%reason, "WireGuard WebView routing unavailable"); }
            fabric.set_capability(capability);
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
            match tauri::async_runtime::block_on(
                crate::mobile_auth::restart_listeners(app.handle(), &state_for_setup),
            ) {
                Ok(()) => {}
                Err(error) => {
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
                    .title("Chan");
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
            let builder = builder.initialization_script(MOBILE_KEY_BRIDGE_JS);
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
            *state_for_setup.main_url.lock().unwrap() = Some(url);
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
    app.run(|_app, _event| {
        // The platform owns process lifecycle and foreground delivery.
    });
}

/// What `"main"` is built on, and the native page it then navigates to, for
/// boot's first page `url`. Tauri builds no webview on a `data:` URL without
/// its `webview-data-url` feature, and navigates to one, so a native page
/// is opened by building `"main"` blank and navigating there.
fn main_build_target(url: &url::Url) -> (url::Url, Option<url::Url>) {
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

fn boot_page_url(state: &AppState) -> Result<url::Url, String> {
    if state
        .listeners_proved
        .load(std::sync::atomic::Ordering::Acquire)
        && state.gateway_manager.fabric.get().is_some()
        && state
            .embedded()
            .is_some_and(|server| server.listener_started())
    {
        crate::mobile_auth::mobile_launcher_url(state)
    } else {
        state
            .computers_error_page
            .store(true, std::sync::atomic::Ordering::Release);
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
        assert!(state
            .computers_error_page
            .load(std::sync::atomic::Ordering::Acquire));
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

    #[derive(Debug, Clone, Copy)]
    struct RustTok<'a> {
        text: &'a str,
        is_str: bool,
    }

    /// Minimal Rust lexer for source-pinning tests: skips comments, strings,
    /// raw strings, and char/byte literals while preserving lifetimes and code
    /// tokens so braces or keywords inside literals never confuse block scans.
    fn lex_rust(src: &str) -> Vec<RustTok<'_>> {
        let b = src.as_bytes();
        let n = b.len();
        let mut i = 0;
        let mut out = Vec::new();
        while i < n {
            let c = b[i];
            if c.is_ascii_whitespace() {
                i += 1;
                continue;
            }
            if c == b'/' && i + 1 < n && b[i + 1] == b'/' {
                i += 2;
                while i < n && b[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            if c == b'/' && i + 1 < n && b[i + 1] == b'*' {
                i += 2;
                let mut depth = 1usize;
                while i + 1 < n && depth > 0 {
                    if b[i] == b'/' && b[i + 1] == b'*' {
                        depth += 1;
                        i += 2;
                    } else if b[i] == b'*' && b[i + 1] == b'/' {
                        depth -= 1;
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                continue;
            }
            // Raw strings: r"...", r#"..."#, br#"..."#, cr#"..."#.
            let raw_start = if c == b'r' {
                Some(i + 1)
            } else if matches!(c, b'b' | b'c') && i + 1 < n && b[i + 1] == b'r' {
                Some(i + 2)
            } else {
                None
            };
            if let Some(mut j) = raw_start {
                let mut hashes = 0usize;
                while j < n && b[j] == b'#' {
                    hashes += 1;
                    j += 1;
                }
                if j < n && b[j] == b'"' {
                    let start = i;
                    i = j + 1;
                    while i < n {
                        if b[i] == b'"'
                            && i + hashes < n
                            && b[i + 1..=i + hashes].iter().all(|&h| h == b'#')
                        {
                            i += 1 + hashes;
                            break;
                        }
                        i += 1;
                    }
                    out.push(RustTok {
                        text: &src[start..i],
                        is_str: true,
                    });
                    continue;
                }
            }
            // Normal, byte, or C strings.
            let str_quote = if c == b'"' {
                Some(i)
            } else if matches!(c, b'b' | b'c') && i + 1 < n && b[i + 1] == b'"' {
                Some(i + 1)
            } else {
                None
            };
            if let Some(q) = str_quote {
                let start = i;
                i = q + 1;
                while i < n {
                    if b[i] == b'\\' {
                        i = (i + 2).min(n);
                    } else if b[i] == b'"' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
                out.push(RustTok {
                    text: &src[start..i],
                    is_str: true,
                });
                continue;
            }
            // Byte char literal b'...' or char literal '...' (skip without
            // confusing lifetimes like 'a or 'static).
            if c == b'b' && i + 1 < n && b[i + 1] == b'\'' {
                i += 2;
                while i < n {
                    if b[i] == b'\\' {
                        i = (i + 2).min(n);
                    } else if b[i] == b'\'' {
                        i += 1;
                        break;
                    } else {
                        i += 1;
                    }
                }
                continue;
            }
            if c == b'\'' {
                if i + 2 < n && b[i + 1] == b'\\' {
                    i += 2;
                    while i < n && b[i] != b'\'' {
                        i += 1;
                    }
                    if i < n {
                        i += 1;
                    }
                    continue;
                }
                if let Some(ch) = src[i + 1..].chars().next() {
                    let next = i + 1 + ch.len_utf8();
                    if next < n && b[next] == b'\'' {
                        i = next + 1;
                        continue;
                    }
                }
                // Lifetime token.
                let start = i;
                i += 1;
                while i < n && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                    i += 1;
                }
                out.push(RustTok {
                    text: &src[start..i],
                    is_str: false,
                });
                continue;
            }
            if c == b'r'
                && i + 2 < n
                && b[i + 1] == b'#'
                && (b[i + 2].is_ascii_alphabetic() || b[i + 2] == b'_')
            {
                let start = i;
                i += 2;
                while i < n && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                    i += 1;
                }
                out.push(RustTok {
                    text: &src[start..i],
                    is_str: false,
                });
                continue;
            }
            if c.is_ascii_alphabetic() || c == b'_' {
                let start = i;
                i += 1;
                while i < n && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                    i += 1;
                }
                out.push(RustTok {
                    text: &src[start..i],
                    is_str: false,
                });
                continue;
            }
            if c.is_ascii_digit() {
                let start = i;
                i += 1;
                while i < n && (b[i].is_ascii_alphanumeric() || b[i] == b'_') {
                    i += 1;
                }
                out.push(RustTok {
                    text: &src[start..i],
                    is_str: false,
                });
                continue;
            }
            if i + 1 < n {
                let pair = &src[i..i + 2];
                if matches!(pair, "::" | "==" | "!=" | "<=" | ">=" | "=>" | "->") {
                    out.push(RustTok {
                        text: pair,
                        is_str: false,
                    });
                    i += 2;
                    continue;
                }
            }
            let ch_len = src[i..].chars().next().map_or(1, char::len_utf8);
            out.push(RustTok {
                text: &src[i..i + ch_len],
                is_str: false,
            });
            i += ch_len;
        }
        out
    }

    fn skip_balanced(toks: &[RustTok<'_>], open: usize, open_ch: &str, close_ch: &str) -> usize {
        let mut depth = 0usize;
        let mut i = open;
        while i < toks.len() {
            if !toks[i].is_str {
                if toks[i].text == open_ch {
                    depth += 1;
                } else if toks[i].text == close_ch {
                    depth -= 1;
                    if depth == 0 {
                        return i;
                    }
                }
            }
            i += 1;
        }
        toks.len().saturating_sub(1)
    }

    /// Return the 2nd top-level argument inside `(...)` if it is a single string literal.
    fn second_arg_string<'a>(toks: &[RustTok<'a>], lparen: usize) -> Option<&'a str> {
        let rparen = skip_balanced(toks, lparen, "(", ")");
        let mut depth = 0usize;
        let mut arg_idx = 0usize;
        let mut arg_start = lparen + 1;
        for (i, tok) in toks.iter().enumerate().take(rparen).skip(lparen + 1) {
            if !tok.is_str {
                match tok.text {
                    "(" | "[" | "{" => depth += 1,
                    ")" | "]" | "}" => depth = depth.saturating_sub(1),
                    "," if depth == 0 => {
                        if arg_idx == 1 {
                            let slice = &toks[arg_start..i];
                            return (slice.len() == 1 && slice[0].is_str).then_some(slice[0].text);
                        }
                        arg_idx += 1;
                        arg_start = i + 1;
                    }
                    _ => {}
                }
            }
        }
        if arg_idx == 1 {
            let slice = &toks[arg_start..rparen];
            return (slice.len() == 1 && slice[0].is_str).then_some(slice[0].text);
        }
        None
    }

    /// Verify across the full production prefix `setup` (from byte 0) that:
    /// 1. `const MOBILE_KEY_BRIDGE_JS` is unconditional.
    /// 2. There is exactly one `WebviewWindowBuilder::new(..., "main", ...)`
    ///    binding `let [mut] <var> = ...`, unconditional across all enclosing
    ///    blocks and attributes from byte 0.
    /// 3. In that exact block scope, `<var>` is never overwritten by another
    ///    builder or unrelated value, receives an unconditional
    ///    `.initialization_script(MOBILE_KEY_BRIDGE_JS)` on `<var>`, and is
    ///    built unconditionally after registration.
    fn verify_unconditional_main_key_bridge(setup: &str) -> Result<(), String> {
        #[derive(Clone)]
        struct BlockFrame {
            id: usize,
            gated: Option<String>,
            stmt_cfg: Option<String>,
            pending_cond: Option<String>,
            in_let_rhs: bool,
        }

        let toks = lex_rust(setup);
        let mut next_block_id = 1usize;
        let mut stack = vec![BlockFrame {
            id: 0,
            gated: None,
            stmt_cfg: None,
            pending_cond: None,
            in_let_rhs: false,
        }];
        let mut token_block = vec![0usize; toks.len()];
        let mut token_gated: Vec<Option<String>> = vec![None; toks.len()];
        let mut i = 0usize;
        while i < toks.len() {
            let cur_block = stack.last().unwrap().id;
            let cur_gate = stack
                .iter()
                .rev()
                .find_map(|f| f.gated.clone())
                .or_else(|| stack.last().unwrap().stmt_cfg.clone());
            token_block[i] = cur_block;
            token_gated[i] = cur_gate;
            if toks[i].is_str {
                i += 1;
                continue;
            }
            match toks[i].text {
                "#" if i + 1 < toks.len() && toks[i + 1].text == "[" => {
                    let close = skip_balanced(&toks, i + 1, "[", "]");
                    let is_cfg = toks
                        .get(i + 2)
                        .is_some_and(|t| !t.is_str && matches!(t.text, "cfg" | "cfg_attr"));
                    if is_cfg {
                        let attr: String = toks[i..=close].iter().map(|t| t.text).collect();
                        stack.last_mut().unwrap().stmt_cfg = Some(attr);
                    }
                    for k in i..=close {
                        token_block[k] = cur_block;
                        token_gated[k] = stack
                            .iter()
                            .rev()
                            .find_map(|f| f.gated.clone())
                            .or_else(|| stack.last().unwrap().stmt_cfg.clone());
                    }
                    i = close + 1;
                    continue;
                }
                "#" if i + 2 < toks.len() && toks[i + 1].text == "!" && toks[i + 2].text == "[" => {
                    let close = skip_balanced(&toks, i + 2, "[", "]");
                    let is_cfg = toks
                        .get(i + 3)
                        .is_some_and(|t| !t.is_str && matches!(t.text, "cfg" | "cfg_attr"));
                    if is_cfg {
                        let attr: String = toks[i..=close].iter().map(|t| t.text).collect();
                        stack.last_mut().unwrap().gated = Some(attr);
                    }
                    for k in i..=close {
                        token_block[k] = cur_block;
                        token_gated[k] = stack.iter().rev().find_map(|f| f.gated.clone());
                    }
                    i = close + 1;
                    continue;
                }
                "let" => {
                    stack.last_mut().unwrap().in_let_rhs = true;
                }
                "if" | "match" | "while" => {
                    stack.last_mut().unwrap().pending_cond = Some(toks[i].text.to_string());
                }
                "for" => {
                    let is_hrtb = toks.get(i + 1).is_some_and(|t| !t.is_str && t.text == "<");
                    let is_impl_for = i > 0 && {
                        let mut k = i;
                        let mut found = false;
                        while k > 0 {
                            k -= 1;
                            if token_block[k] != cur_block {
                                break;
                            }
                            if !toks[k].is_str && matches!(toks[k].text, ";" | "{" | "}") {
                                break;
                            }
                            if !toks[k].is_str && toks[k].text == "impl" {
                                found = true;
                                break;
                            }
                        }
                        found
                    };
                    if !is_hrtb && !is_impl_for {
                        stack.last_mut().unwrap().pending_cond = Some("for".to_string());
                    }
                }
                "{" => {
                    let parent = stack.last_mut().unwrap();
                    let block_gate = parent
                        .stmt_cfg
                        .clone()
                        .or_else(|| parent.pending_cond.take());
                    if !parent.in_let_rhs {
                        parent.stmt_cfg = None;
                    }
                    let id = next_block_id;
                    next_block_id += 1;
                    stack.push(BlockFrame {
                        id,
                        gated: block_gate,
                        stmt_cfg: None,
                        pending_cond: None,
                        in_let_rhs: false,
                    });
                }
                "}" => {
                    if stack.len() > 1 {
                        stack.pop();
                    }
                    let parent = stack.last_mut().unwrap();
                    if !parent.in_let_rhs {
                        parent.stmt_cfg = None;
                        parent.pending_cond = None;
                    }
                }
                ";" => {
                    let frame = stack.last_mut().unwrap();
                    frame.stmt_cfg = None;
                    frame.pending_cond = None;
                    frame.in_let_rhs = false;
                }
                _ => {}
            }
            i += 1;
        }

        // 1. `const MOBILE_KEY_BRIDGE_JS` must exist and be unconditional.
        let const_idx = toks
            .windows(2)
            .position(|w| {
                !w[0].is_str
                    && w[0].text == "const"
                    && !w[1].is_str
                    && w[1].text == "MOBILE_KEY_BRIDGE_JS"
            })
            .ok_or_else(|| "missing `const MOBILE_KEY_BRIDGE_JS` definition".to_string())?;
        if let Some(gate) = &token_gated[const_idx] {
            return Err(format!(
                "MOBILE_KEY_BRIDGE_JS definition is gated by {gate}"
            ));
        }

        // 2. Find every `WebviewWindowBuilder::new(..., "main", ...)`.
        let mut main_news = Vec::new();
        for idx in 0..toks.len().saturating_sub(3) {
            if !toks[idx].is_str
                && toks[idx].text == "WebviewWindowBuilder"
                && toks[idx + 1].text == "::"
                && toks[idx + 2].text == "new"
                && toks[idx + 3].text == "("
                && second_arg_string(&toks, idx + 3) == Some("\"main\"")
            {
                main_news.push(idx);
            }
        }
        if main_news.len() != 1 {
            return Err(format!(
                "expected exactly one WebviewWindowBuilder::new(..., \"main\", ...), found {}",
                main_news.len()
            ));
        }
        let main_idx = main_news[0];
        if let Some(gate) = &token_gated[main_idx] {
            return Err(format!("\"main\" WebviewWindowBuilder is gated by {gate}"));
        }
        let target_block = token_block[main_idx];

        // Split `target_block` into top-level statement token ranges `(start..=end)`.
        let mut stmts: Vec<(usize, usize)> = Vec::new();
        let mut stmt_start: Option<usize> = None;
        let mut idx = 0usize;
        while idx < toks.len() {
            if token_block[idx] == target_block {
                if stmt_start.is_none() {
                    stmt_start = Some(idx);
                }
                if !toks[idx].is_str && toks[idx].text == ";" {
                    stmts.push((stmt_start.take().unwrap(), idx));
                }
            }
            idx += 1;
        }
        if let Some(start) = stmt_start {
            stmts.push((start, toks.len() - 1));
        }

        // Strip leading attributes from a statement to find its code start.
        let code_start = |start: usize, end: usize| -> usize {
            let mut k = start;
            while k < end && !toks[k].is_str && toks[k].text == "#" {
                if k < end && toks[k + 1].text == "[" {
                    k = skip_balanced(&toks, k + 1, "[", "]") + 1;
                } else if k + 2 <= end && toks[k + 1].text == "!" && toks[k + 2].text == "[" {
                    k = skip_balanced(&toks, k + 2, "[", "]") + 1;
                } else {
                    break;
                }
            }
            k
        };

        let parse_binding = |start: usize, end: usize| -> Option<(&str, usize, bool)> {
            let k = code_start(start, end);
            if k <= end && !toks[k].is_str && toks[k].text == "let" {
                let mut v = k + 1;
                if v <= end && !toks[v].is_str && toks[v].text == "mut" {
                    v += 1;
                }
                if v < end && !toks[v].is_str && !toks[v + 1].is_str && toks[v + 1].text == "=" {
                    return Some((toks[v].text, v + 2, true));
                }
            } else if k < end && !toks[k].is_str && !toks[k + 1].is_str && toks[k + 1].text == "=" {
                return Some((toks[k].text, k + 2, false));
            }
            None
        };

        let has_init_script_on_same_block = |from: usize, to: usize, var: Option<&str>| -> bool {
            for k in from..=to {
                if token_block[k] != target_block || toks[k].is_str {
                    continue;
                }
                if matches!(toks[k].text, "if" | "match" | "while" | "for") {
                    return false;
                }
                if toks[k].text == "."
                    && k + 4 <= to
                    && toks[k + 1].text == "initialization_script"
                    && toks[k + 2].text == "("
                    && toks[k + 3].text == "MOBILE_KEY_BRIDGE_JS"
                    && toks[k + 4].text == ")"
                {
                    if let Some(expected_var) = var {
                        if k > from && !toks[k - 1].is_str && toks[k - 1].text == expected_var {
                            return true;
                        }
                    } else {
                        return true;
                    }
                }
            }
            false
        };

        let calls_var_build = |from: usize, to: usize, var: &str| -> bool {
            for k in from..=to.saturating_sub(3) {
                if !toks[k].is_str
                    && toks[k].text == var
                    && toks[k + 1].text == "."
                    && toks[k + 2].text == "build"
                    && toks[k + 3].text == "("
                {
                    return true;
                }
            }
            false
        };

        // 3. Locate the `"main"` construction statement and its receiver binding `<var>`.
        let main_stmt_pos = stmts
            .iter()
            .position(|&(s, e)| main_idx >= s && main_idx <= e)
            .ok_or_else(|| "could not locate statement containing \"main\" builder".to_string())?;
        let (ms, me) = stmts[main_stmt_pos];
        let (var, rhs_start, is_let) = parse_binding(ms, me).ok_or_else(|| {
            "\"main\" WebviewWindowBuilder must be bound to a receiver variable".to_string()
        })?;
        if !is_let {
            return Err("\"main\" WebviewWindowBuilder must be introduced with `let`".to_string());
        }
        if let Some(gate) = &token_gated[code_start(ms, me)] {
            return Err(format!("\"main\" builder statement is gated by {gate}"));
        }
        let mut registered = has_init_script_on_same_block(rhs_start, me, None);
        let mut built = false;

        // 4. Walk statements in the exact same block until the first `<var>.build()`.
        for &(s, e) in &stmts[main_stmt_pos + 1..] {
            let cs = code_start(s, e);
            if let Some((lhs, rhs, _)) = parse_binding(s, e) {
                if lhs == var {
                    let constructs_builder = (rhs..=e.saturating_sub(2)).any(|k| {
                        !toks[k].is_str
                            && toks[k].text == "WebviewWindowBuilder"
                            && toks[k + 1].text == "::"
                            && toks[k + 2].text == "new"
                    });
                    if constructs_builder {
                        return Err(format!(
                            "receiver `{var}` rebound to a different WebviewWindowBuilder before build"
                        ));
                    }
                    let uses_var = (rhs..=e).any(|k| !toks[k].is_str && toks[k].text == var);
                    if !uses_var {
                        return Err(format!(
                            "receiver `{var}` overwritten from an unrelated value before build"
                        ));
                    }
                    if calls_var_build(rhs, e, var) {
                        return Err(format!("receiver `{var}` built during rebinding"));
                    }
                    if token_gated[cs].is_none() && has_init_script_on_same_block(rhs, e, Some(var))
                    {
                        registered = true;
                    }
                    continue;
                }
            }
            if calls_var_build(cs, e, var) {
                if let Some(gate) = &token_gated[cs] {
                    return Err(format!("`{var}.build()` is gated by {gate}"));
                }
                if !registered {
                    return Err(format!(
                        "`{var}.build()` ran before unconditional initialization_script(MOBILE_KEY_BRIDGE_JS)"
                    ));
                }
                built = true;
                break;
            }
        }

        if !registered {
            return Err(format!(
                "receiver `{var}` never received unconditional initialization_script(MOBILE_KEY_BRIDGE_JS)"
            ));
        }
        if !built {
            return Err(format!(
                "receiver `{var}` was never built in \"main\" setup scope"
            ));
        }
        Ok(())
    }

    /// Boot installs the mobile key bridge on main unconditionally, before
    /// building the WebView, so hardware keyboard chords work in debug and
    /// release builds on both iOS and Android without depending on diagnostic
    /// features. The mock runtime cannot run boot, so the installation is
    /// pinned on the source.
    #[test]
    fn boot_installs_mobile_key_bridge_unconditionally_on_main() {
        const BOOT_RS: &str = include_str!("boot.rs");
        let setup = BOOT_RS.split_once("#[cfg(test)]").unwrap().0;
        verify_unconditional_main_key_bridge(setup).expect(
            "boot must install MOBILE_KEY_BRIDGE_JS unconditionally on the \"main\" builder",
        );
    }

    #[test]
    fn main_key_bridge_pin_rejects_cfg_and_shadowed_builder_mutations() {
        let valid_direct_chain = r##"
const MOBILE_KEY_BRIDGE_JS: &str = "window.__CHAN_KEY_BRIDGE_MODE__ = 'mobile';";
#[cfg(feature = "diagnostic-log")]
const IGNORED: &str = r#"(function () { if (x) { return '{'; } })();"#;
pub fn run<'a>(app: &'a App) {
    /* nested /* block comment with { and } */ */
    let ch = '{';
    let _ = ch;
    let builder = WebviewWindowBuilder::new(app.handle(), "main", url)
        .initialization_script(MOBILE_KEY_BRIDGE_JS);
    let main = builder.build()?;
}
"##;
        assert!(verify_unconditional_main_key_bridge(valid_direct_chain).is_ok());

        let mutations: &[(&str, &str)] = &[
            (
                "enclosing cfg block starting before main constructor",
                r#"
const MOBILE_KEY_BRIDGE_JS: &str = "x";
pub fn run() {
    #[cfg(target_os = "ios")]
    {
        let builder = WebviewWindowBuilder::new(app.handle(), "main", url);
        let builder = builder.initialization_script(MOBILE_KEY_BRIDGE_JS);
        let main = builder.build()?;
    }
}
"#,
            ),
            (
                "direct cfg on main constructor statement",
                r#"
const MOBILE_KEY_BRIDGE_JS: &str = "x";
pub fn run() {
    #[cfg(target_os = "ios")]
    let builder = WebviewWindowBuilder::new(app.handle(), "main", url);
    let builder = builder.initialization_script(MOBILE_KEY_BRIDGE_JS);
    let main = builder.build()?;
}
"#,
            ),
            (
                "same-line cfg on initialization_script",
                r#"
const MOBILE_KEY_BRIDGE_JS: &str = "x";
pub fn run() {
    let builder = WebviewWindowBuilder::new(app.handle(), "main", url);
    #[cfg(target_os = "ios")] let builder = builder.initialization_script(MOBILE_KEY_BRIDGE_JS);
    let main = builder.build()?;
}
"#,
            ),
            (
                "inner cfg attribute on setup block",
                r#"
const MOBILE_KEY_BRIDGE_JS: &str = "x";
pub fn run() {
    #![cfg(target_os = "ios")]
    let builder = WebviewWindowBuilder::new(app.handle(), "main", url);
    let builder = builder.initialization_script(MOBILE_KEY_BRIDGE_JS);
    let main = builder.build()?;
}
"#,
            ),
            (
                "nested block shadowing builder for another webview",
                r#"
const MOBILE_KEY_BRIDGE_JS: &str = "x";
pub fn run() {
    let builder = WebviewWindowBuilder::new(app.handle(), "main", url);
    {
        let builder = WebviewWindowBuilder::new(app.handle(), "other", url);
        let builder = builder.initialization_script(MOBILE_KEY_BRIDGE_JS);
        let _ = builder;
    }
    let main = builder.build()?;
}
"#,
            ),
            (
                "separate other builder carrying hook while main uses main_builder",
                r#"
const MOBILE_KEY_BRIDGE_JS: &str = "x";
pub fn run() {
    let main_builder = WebviewWindowBuilder::new(app.handle(), "main", url);
    let builder = WebviewWindowBuilder::new(app.handle(), "other", url);
    let builder = builder.initialization_script(MOBILE_KEY_BRIDGE_JS);
    let _ = builder.build()?;
    let main = main_builder.build()?;
}
"#,
            ),
            (
                "main built early before shadowed other builder carries hook",
                r#"
const MOBILE_KEY_BRIDGE_JS: &str = "x";
pub fn run() {
    let builder = WebviewWindowBuilder::new(app.handle(), "main", url);
    let _real_main = builder.build()?;
    let builder = WebviewWindowBuilder::new(app.handle(), "other", url);
    let builder = builder.initialization_script(MOBILE_KEY_BRIDGE_JS);
    let main = builder.build()?;
}
"#,
            ),
            (
                "builder rebound to new main after hook",
                r#"
const MOBILE_KEY_BRIDGE_JS: &str = "x";
pub fn run() {
    let builder = WebviewWindowBuilder::new(app.handle(), "main", url);
    let builder = builder.initialization_script(MOBILE_KEY_BRIDGE_JS);
    let builder = WebviewWindowBuilder::new(app.handle(), "main", url);
    let main = builder.build()?;
}
"#,
            ),
            (
                "commented-out initialization_script",
                r#"
const MOBILE_KEY_BRIDGE_JS: &str = "x";
pub fn run() {
    let builder = WebviewWindowBuilder::new(app.handle(), "main", url);
    // let builder = builder.initialization_script(MOBILE_KEY_BRIDGE_JS);
    let main = builder.build()?;
}
"#,
            ),
            (
                "conditional if wrapping initialization_script",
                r#"
const MOBILE_KEY_BRIDGE_JS: &str = "x";
pub fn run() {
    let builder = WebviewWindowBuilder::new(app.handle(), "main", url);
    let builder = if cond {
        builder.initialization_script(MOBILE_KEY_BRIDGE_JS)
    } else {
        builder
    };
    let main = builder.build()?;
}
"#,
            ),
            (
                "cfg on MOBILE_KEY_BRIDGE_JS const",
                r#"
#[cfg(target_os = "ios")]
const MOBILE_KEY_BRIDGE_JS: &str = "x";
pub fn run() {
    let builder = WebviewWindowBuilder::new(app.handle(), "main", url);
    let builder = builder.initialization_script(MOBILE_KEY_BRIDGE_JS);
    let main = builder.build()?;
}
"#,
            ),
        ];

        for (name, mutated) in mutations {
            assert!(
                verify_unconditional_main_key_bridge(mutated).is_err(),
                "expected mutation to be rejected: {name}"
            );
        }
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

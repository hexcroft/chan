//! WebView and Android download readiness share listener ownership proof.

use std::sync::atomic::Ordering::{AcqRel, Acquire, Release};
use std::sync::Arc;
use std::time::Duration;

use tauri::Manager;

use crate::mobile_auth::ListenerFailure;
use crate::wireguard::Fabric;
use crate::{AppState, MobilePlatform, ProxyClient};

/// The native download worker calls this before making the request and again
/// before answering a proxy challenge. A listener or lifecycle change between
/// calls invalidates the first reading.
pub async fn download_proxy<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    port: u16,
) -> Option<(i64, ProxyClient)> {
    let state = app.try_state::<Arc<AppState>>()?;
    let fabric = state.gateway_manager.fabric.get()?;
    let generation = || {
        if !state.listeners_proved.load(Acquire)
            || state.mobile_suspended.load(Acquire)
            || !fabric.cache_ready.load(Acquire)
            || fabric.address().port() != port
            || fabric.capability().is_err()
        {
            return None;
        }
        let listener = u32::try_from(fabric.proxy_listener_generation()).ok()?;
        let epoch = i32::try_from(state.suspend_epoch.load(Acquire)).ok()?;
        Some((i64::from(epoch) << 32) | i64::from(listener))
    };
    let before = generation()?;
    if fabric.probe_proxy_listener().await.ok()? && generation()? == before {
        Some((before, fabric.proxy_client().clone()))
    } else {
        None
    }
}

async fn check(platform: &Arc<dyn MobilePlatform>, fabric: &Fabric, prime: bool) -> bool {
    let client = fabric.proxy_client().clone();
    let platform = platform.clone();
    tokio::task::spawn_blocking(move || platform.check_proxy_cache(&client, prime))
        .await
        .unwrap_or(false)
}

/// Called under the listener recovery mutex after both listener proofs. No UI
/// dispatch waits on that mutex. The adapter bounds each of the three calls
/// to four seconds, leaving room for the foreground tunnel refresh.
pub(crate) async fn ensure<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &AppState,
    fabric: &Fabric,
    proof_epoch: u64,
) -> Result<(), String> {
    let Some(platform) = state.platform.get() else {
        return Ok(());
    };
    if !platform.needs_proxy_cache() {
        return fabric.capability();
    }
    let current = || *state.listener_proof_epoch.lock().unwrap() == proof_epoch;
    if !current() {
        return Err("WebView proxy check superseded".into());
    }
    if fabric.capability().is_err() {
        let installer = platform.clone();
        let client = fabric.proxy_client().clone();
        let installed =
            tokio::task::spawn_blocking(move || installer.install_webview_proxy(&client))
                .await
                .is_ok_and(|r| r.is_ok());
        if installed {
            fabric.set_capability(Ok(()));
        }
    }
    let installed = fabric.capability().is_ok();
    // The very first view on a fresh endpoint has no cached credential.
    if installed
        && current()
        && fabric.cache_attempted.swap(true, AcqRel)
        && check(platform, fabric, false).await
    {
        return Ok(());
    }
    {
        let epoch = state.listener_proof_epoch.lock().unwrap();
        if *epoch != proof_epoch {
            return Err("WebView proxy check superseded".into());
        }
        fabric.cache_ready.store(false, Release);
        fabric.set_proxy_loopback_allowed(false);
        state.listeners_proved.store(false, Release);
        // A reload cannot repair a missing Chromium proxy credential.
        state.clear_non_parking_reload();
    }
    crate::mobile_auth::park_for_listener_failure(app, state, ListenerFailure::ProxyCache);
    if !installed
        || !current()
        || !check(platform, fabric, true).await
        || !current()
        || !check(platform, fabric, false).await
        || !current()
    {
        return Err("WebView proxy authentication is unavailable".into());
    }
    Ok(())
}

/// The proxy generates these notifications itself. Origin challenges never
/// trigger recovery and an unrelated local request only prompts a cache check.
pub(crate) fn watch<R: tauri::Runtime>(app: &tauri::AppHandle<R>, state: &Arc<AppState>) {
    if !state.platform.get().is_some_and(|p| p.needs_proxy_cache()) {
        return;
    }
    let Some(fabric) = state.gateway_manager.fabric.get() else {
        return;
    };
    let client = fabric.proxy_client().clone();
    let app = app.clone();
    let weak = Arc::downgrade(state);
    tauri::async_runtime::spawn(async move {
        loop {
            client.wait_for_auth_miss().await;
            let Some(state) = weak.upgrade() else { break };
            let delay = recheck_after_miss(&app, &state).await;
            drop(state);
            tokio::time::sleep(delay).await;
        }
    });
}

async fn recheck_after_miss<R: tauri::Runtime>(
    app: &tauri::AppHandle<R>,
    state: &AppState,
) -> Duration {
    let epoch = state.suspend_epoch.load(Acquire);
    if state.mobile_suspended.load(Acquire) || !state.listeners_proved.load(Acquire) {
        // A skipped wake must not suppress a real miss after foregrounding.
        return Duration::from_secs(1);
    }
    if crate::mobile_auth::restart_listeners_for_epoch(app, state, Some(epoch))
        .await
        .is_err()
        && state.suspend_epoch.load(Acquire) == epoch
        && !state.mobile_suspended.load(Acquire)
    {
        crate::mobile_auth::schedule_listener_recovery(app);
    }
    Duration::from_secs(30)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mobile_auth::{restart_listeners, suspend_mobile};
    use crate::platform::FakePlatform;

    #[tokio::test]
    async fn failed_native_install_keeps_the_launcher_unavailable() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(AppState::with_store(store));
        let fabric = Fabric::bind_for_mobile().await.unwrap();
        fabric.set_capability(Err("installation failed".into()));
        state.gateway_manager.fabric.set(fabric).ok().unwrap();
        state
            .platform
            .set(Arc::new(FakePlatform::default()))
            .ok()
            .unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(state.clone());
        assert!(restart_listeners(app.handle(), &state).await.is_err());
        assert!(!state.listeners_proved.load(Acquire));
    }

    async fn recovery_fixture(
        dir: &tempfile::TempDir,
    ) -> (
        tauri::App<tauri::test::MockRuntime>,
        Arc<AppState>,
        Arc<FakePlatform>,
    ) {
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(AppState::with_store(store));
        let embedded = crate::embedded::EmbeddedServer::for_tests_listening(
            chan_workspace::Library::open_at(dir.path().join("library.toml")).unwrap(),
        )
        .await;
        state.embedded.set(embedded).ok().unwrap();
        let fabric = Fabric::bind_for_mobile().await.unwrap();
        fabric.set_capability(Ok(()));
        fabric.cache_attempted.store(true, Release);
        fabric.cache_ready.store(true, Release);
        state.listeners_proved.store(true, Release);
        state.gateway_manager.fabric.set(fabric).ok().unwrap();
        let platform = Arc::new(FakePlatform::default());
        state.platform.set(platform.clone()).ok().unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(state.clone());
        (app, state, platform)
    }

    #[tokio::test]
    async fn only_an_attempted_cache_check_consumes_the_cooldown() {
        let dir = tempfile::tempdir().unwrap();
        let (app, state, platform) = recovery_fixture(&dir).await;
        *platform.proxy_checks.lock().unwrap() = Some([(false, true)].into());
        state.mobile_suspended.store(true, Release);
        let suspended = recheck_after_miss(app.handle(), &state).await;
        state.mobile_suspended.store(false, Release);
        state.listeners_proved.store(false, Release);
        let unproved = recheck_after_miss(app.handle(), &state).await;
        for delay in [suspended, unproved] {
            assert!(!delay.is_zero() && delay < Duration::from_secs(30));
        }
        state.listeners_proved.store(true, Release);
        assert_eq!(
            recheck_after_miss(app.handle(), &state).await,
            Duration::from_secs(30)
        );
        assert!(platform
            .proxy_checks
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .is_empty());
        assert!(state.listeners_proved.load(Acquire));
    }

    #[tokio::test]
    async fn web_content_termination_rechecks_proxy_cache_on_the_ui_thread() {
        let dir = tempfile::tempdir().unwrap();
        let (app, state, platform) = recovery_fixture(&dir).await;
        *platform.proxy_checks.lock().unwrap() = Some([(false, true)].into());
        let main = crate::runtime_capability::tests::window_at(
            &app,
            "main",
            "https://remote.example.test/page?lib=lib-example",
        );
        state.set_committed_url_for_test(Some(main.url().unwrap()));
        state.web_content_termination.lock().unwrap().pending_gen = Some(state.committed_gen());
        let fabric = state.gateway_manager.fabric.get().unwrap().clone();
        *state.main_thread_dispatch_hook.lock().unwrap() = Some(Arc::new(move |job| {
            // Proof can still read true while the proxy is revoking the cache.
            fabric.cache_ready.store(false, Release);
            job();
            Ok(())
        }));

        crate::reload_terminated_main_after_resume(app.handle(), &state).await;
        state.main_thread_dispatch_hook.lock().unwrap().take();
        state.cancel_listener_recovery();
        assert_eq!(main.url().unwrap(), crate::computers_unavailable_url());
        assert!(state.is_computers_error_page());
        assert_eq!(
            crate::boot::boot_page_url(&state).unwrap(),
            crate::computers_unavailable_url()
        );
        restart_listeners(app.handle(), &state).await.unwrap();
        assert!(main.url().unwrap() == crate::mobile_auth::mobile_launcher_url(&state).unwrap());
        assert!(!state.is_computers_error_page());
    }

    #[tokio::test]
    async fn terminated_remote_parks_despite_reload_guard_and_reopens_on_late_commit() {
        let dir = tempfile::tempdir().unwrap();
        let (app, state, platform) = recovery_fixture(&dir).await;
        assert!(!platform.needs_proxy_cache());
        let main = crate::runtime_capability::tests::window_at(
            &app,
            "main",
            "https://remote.example.test/page?lib=lib-example",
        );
        state.set_committed_url_for_test(Some(main.url().unwrap()));
        let ticket = state.capture_navigation_ticket();
        let fabric = state.gateway_manager.fabric.get().unwrap();
        assert!(state.arm_non_parking_reload(
            ticket,
            state.suspend_epoch.load(Acquire),
            Some(fabric.resume_ticket())
        ));
        state.web_content_termination.lock().unwrap().pending_gen = Some(ticket.page_generation);
        state.embedded().unwrap().stop_listener_for_test().await;
        state.set_defer_mock_commit_for_test(true);
        restart_listeners(app.handle(), &state).await.unwrap();
        assert!(state.listeners_proved.load(Acquire));
        assert_eq!(main.url().unwrap(), crate::computers_unavailable_url());
        assert!(state.has_pending_navigation());
        state.set_defer_mock_commit_for_test(false);
        assert!(crate::commit_navigation(
            app.handle(),
            &state,
            &crate::computers_unavailable_url(),
            None
        ));
        assert!(main.url().unwrap() == crate::mobile_auth::mobile_launcher_url(&state).unwrap());
        assert!(!state.is_computers_error_page());
        assert!(!state.has_pending_web_content_termination());
    }

    #[tokio::test]
    async fn ios_late_park_commit_reopens_the_proved_launcher() {
        let dir = tempfile::tempdir().unwrap();
        let (app, state, platform) = recovery_fixture(&dir).await;
        assert!(!platform.needs_proxy_cache());
        let home = crate::mobile_auth::mobile_launcher_url(&state).unwrap();
        let main = crate::runtime_capability::tests::window_at(&app, "main", home.as_str());
        state.embedded().unwrap().stop_listener_for_test().await;
        state.set_defer_mock_commit_for_test(true);
        restart_listeners(app.handle(), &state).await.unwrap();
        assert!(state.listeners_proved.load(Acquire));
        assert!(state.has_pending_navigation());
        assert!(main.url().unwrap() == crate::computers_unavailable_url());
        state.set_defer_mock_commit_for_test(false);
        assert!(crate::commit_navigation(
            app.handle(),
            &state,
            &crate::computers_unavailable_url(),
            None
        ));
        assert!(main.url().unwrap() == crate::mobile_auth::mobile_launcher_url(&state).unwrap());
        assert!(!state.is_computers_error_page());
    }

    #[tokio::test]
    async fn queued_park_does_not_displace_a_recovered_page() {
        let dir = tempfile::tempdir().unwrap();
        let (app, state, _) = recovery_fixture(&dir).await;
        let main = crate::runtime_capability::tests::window_at(
            &app,
            "main",
            "https://remote.example.test/notes",
        );
        let before = main.url().unwrap();
        let (send, queued) = std::sync::mpsc::channel();
        *state.main_thread_dispatch_hook.lock().unwrap() = Some(Arc::new(move |job| {
            send.send(job).unwrap();
            Ok(())
        }));
        let fabric = state.gateway_manager.fabric.get().unwrap();
        fabric.queue_proxy_probe_for_test(Err(std::io::ErrorKind::WouldBlock));
        assert!(restart_listeners(app.handle(), &state).await.is_err());
        let park = queued.try_recv().unwrap();
        restart_listeners(app.handle(), &state).await.unwrap();
        assert!(state.listeners_proved.load(Acquire));
        park();
        assert!(main.url().unwrap() == before);
    }

    #[tokio::test]
    async fn reload_cannot_cancel_parking_after_a_cache_miss() {
        let dir = tempfile::tempdir().unwrap();
        let (app, state, platform) = recovery_fixture(&dir).await;
        *platform.proxy_checks.lock().unwrap() = Some([(false, false), (true, false)].into());
        let main = crate::runtime_capability::tests::window_at(
            &app,
            "main",
            "https://remote.example.test/notes",
        );
        state.set_committed_url_for_test(Some(main.url().unwrap()));
        state.set_committed_last_remote_origin(Some((
            "https://remote.example.test".into(),
            "dev".into(),
        )));
        let fabric = state.gateway_manager.fabric.get().unwrap();
        let ticket = state.capture_navigation_ticket();
        let epoch = state.suspend_epoch.load(Acquire);
        let resume = Some(fabric.resume_ticket());
        assert!(state.arm_non_parking_reload(ticket, epoch, resume));
        let weak = Arc::downgrade(&state);
        let (send, rearmed) = std::sync::mpsc::channel();
        *state.main_thread_dispatch_hook.lock().unwrap() = Some(Arc::new(move |job| {
            let state = weak.upgrade().unwrap();
            send.send(state.arm_non_parking_reload(ticket, epoch, resume))
                .unwrap();
            job();
            Ok(())
        }));
        assert!(restart_listeners(app.handle(), &state).await.is_err());
        assert!(!state.listeners_proved.load(Acquire));
        assert!(!fabric.cache_ready.load(Acquire));
        assert_eq!(main.url().unwrap(), crate::computers_unavailable_url());
        assert!(!rearmed.try_recv().unwrap());
        assert!(!state.is_non_parking_reload_active());
        assert!(platform
            .proxy_checks
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .is_empty());
    }

    #[tokio::test]
    async fn launcher_recovers_when_parking_commits_after_the_cache_check() {
        let dir = tempfile::tempdir().unwrap();
        let (app, state, platform) = recovery_fixture(&dir).await;
        *platform.proxy_checks.lock().unwrap() =
            Some([(false, false), (true, true), (false, true)].into());
        let main = crate::runtime_capability::tests::window_at(
            &app,
            "main",
            "https://remote.example.test/notes",
        );
        state.set_defer_mock_commit_for_test(true);
        restart_listeners(app.handle(), &state).await.unwrap();
        assert!(state.listeners_proved.load(Acquire));
        assert!(platform
            .proxy_checks
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .is_empty());
        assert_eq!(main.url().unwrap(), crate::computers_unavailable_url());
        assert!(state.has_pending_navigation());
        state.set_defer_mock_commit_for_test(false);
        assert!(crate::commit_navigation(
            app.handle(),
            &state,
            &crate::computers_unavailable_url(),
            None
        ));
        assert!(main.url().unwrap() == crate::mobile_auth::mobile_launcher_url(&state).unwrap());
        assert!(!state.is_computers_error_page());
    }

    #[tokio::test]
    async fn failed_install_and_cache_eviction_park_until_proved() {
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(std::sync::Mutex::new(crate::config::ConfigStore::at_path(
            dir.path().join("config.json"),
        )));
        let state = Arc::new(AppState::with_store(store));
        let fabric = Fabric::bind_for_mobile().await.unwrap();
        state
            .gateway_manager
            .fabric
            .set(fabric.clone())
            .ok()
            .unwrap();
        let platform = Arc::new(FakePlatform::default());
        state.platform.set(platform.clone()).ok().unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        app.manage(state.clone());
        let handle = app.handle();
        let port = fabric.address().port();
        let script = |steps: &[(bool, bool)]| {
            *platform.proxy_checks.lock().unwrap() = Some(steps.iter().copied().collect());
        };
        script(&[]);
        platform.fail_install.store(true, Release);
        assert!(restart_listeners(handle, &state).await.is_err());
        assert!(!fabric.cache_attempted.load(Acquire));
        assert!(!state.listeners_proved.load(Acquire));
        assert!(download_proxy(handle, port).await.is_none());
        platform.fail_install.store(false, Release);
        script(&[(true, true), (false, true)]);
        restart_listeners(handle, &state).await.unwrap();
        assert!(state.listeners_proved.load(Acquire));
        assert!(download_proxy(handle, port).await.is_some());
        assert!(download_proxy(handle, 0).await.is_none());
        assert!(state.arm_non_parking_reload(
            state.capture_navigation_ticket(),
            state.suspend_epoch.load(Acquire),
            Some(fabric.resume_ticket())
        ));
        script(&[(false, true)]);
        restart_listeners(handle, &state).await.unwrap();
        assert!(state.is_non_parking_reload_active());
        fabric.cache_ready.store(false, Release);
        assert!(!state.is_non_parking_reload_active());
        fabric.cache_ready.store(true, Release);
        script(&[(false, false), (true, true), (false, false)]);
        assert!(restart_listeners(handle, &state).await.is_err());
        assert!(!state.is_non_parking_reload_active());
        assert!(!state.listeners_proved.load(Acquire));
        assert!(!fabric.cache_ready.load(Acquire));
        assert!(download_proxy(handle, port).await.is_none());
        script(&[(false, false), (true, false)]);
        assert!(restart_listeners(handle, &state).await.is_err());
        assert!(!state.listeners_proved.load(Acquire));
        script(&[(false, true)]);
        restart_listeners(handle, &state).await.unwrap();
        assert!(download_proxy(handle, port).await.is_some());
        suspend_mobile(handle).unwrap();
        assert!(download_proxy(handle, port).await.is_none());
    }
}

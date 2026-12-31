//! WebView and Android download readiness share listener ownership proof.

use std::sync::atomic::Ordering::{Acquire, Release};
use std::sync::Arc;
use std::time::Duration;

use tauri::Manager;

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
    let cold = !fabric
        .cache_attempted
        .swap(true, std::sync::atomic::Ordering::AcqRel);
    if installed && !cold && current() && check(platform, fabric, false).await {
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
    crate::mobile_auth::park_for_listener_failure(app, state, true);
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
            let epoch = state.suspend_epoch.load(Acquire);
            if !state.mobile_suspended.load(Acquire)
                && state.listeners_proved.load(Acquire)
                && crate::mobile_auth::restart_listeners_for_epoch(&app, &state, Some(epoch))
                    .await
                    .is_err()
                && state.suspend_epoch.load(Acquire) == epoch
                && !state.mobile_suspended.load(Acquire)
            {
                crate::mobile_auth::schedule_listener_recovery(&app);
            }
            drop(state);
            tokio::time::sleep(Duration::from_secs(30)).await;
        }
    });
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

    #[tokio::test]
    async fn launcher_recovers_when_parking_commits_after_the_cache_check() {
        let dir = tempfile::tempdir().unwrap();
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
        state.gateway_manager.fabric.set(fabric).ok().unwrap();
        let platform = Arc::new(FakePlatform::default());
        *platform.proxy_checks.lock().unwrap() =
            Some([(false, false), (true, true), (false, true)].into());
        state.platform.set(platform.clone()).ok().unwrap();
        let app = crate::runtime_capability::tests::mock_mobile_app();
        let main = crate::runtime_capability::tests::window_at(
            &app,
            "main",
            "https://remote.example.test/notes",
        );
        app.manage(state.clone());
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
        assert!(!state.listeners_proved.load(Acquire));
        assert!(download_proxy(handle, port).await.is_none());
        platform.fail_install.store(false, Release);
        script(&[(false, false), (true, true), (false, true)]);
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

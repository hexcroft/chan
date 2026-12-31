//! Native operations required by the shared mobile runtime.

use std::path::Path;
use std::sync::{Arc, OnceLock};

use tokio::sync::watch;

use crate::auth::StoredPat;
use crate::gateway::GatewayAttempt;
use crate::wireguard::AccessGuard;

static PLATFORM: OnceLock<Arc<dyn MobilePlatform>> = OnceLock::new();

pub(crate) fn install_global(platform: Arc<dyn MobilePlatform>) -> Result<(), String> {
    PLATFORM
        .set(platform)
        .map_err(|_| "mobile platform initialized more than once".to_string())
}

pub(crate) fn global() -> Result<&'static dyn MobilePlatform, String> {
    PLATFORM
        .get()
        .map(Arc::as_ref)
        .ok_or_else(|| "mobile platform is not initialized".to_string())
}

#[cfg(test)]
thread_local! {
    static TEST_PLATFORM: std::cell::RefCell<Option<Arc<dyn MobilePlatform>>> =
        std::cell::RefCell::new(None);
}

#[cfg(test)]
pub(crate) fn test_global() -> Option<Arc<dyn MobilePlatform>> {
    TEST_PLATFORM.with(|cell| cell.borrow().clone())
}

#[cfg(test)]
pub(crate) fn with_test_platform<T>(
    platform: Arc<dyn MobilePlatform>,
    run: impl FnOnce() -> T,
) -> T {
    struct Restore(Option<Arc<dyn MobilePlatform>>);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_PLATFORM.with(|cell| {
                cell.replace(self.0.take());
            });
        }
    }
    let previous = TEST_PLATFORM.with(|cell| cell.replace(Some(platform)));
    let _restore = Restore(previous);
    run()
}

/// A process-lifetime native adapter. Implementations own their Tauri app
/// handle and dispatch WebView or browser work to the platform UI thread.
/// Setup and page-stop work run on Tauri's event loop. On Android, wry calls
/// page-load hooks on the Java UI thread; lifecycle notifications originate
/// from platform callbacks. Cookie installation and sign-in start run on
/// their callers and may block them; adapters must bound native waits.
/// PAT reads may run inside async tasks,
/// so implementations must avoid unbounded blocking there as well.
pub trait MobilePlatform: Send + Sync + 'static {
    /// Prefix for the credential label shown during gateway sign-in.
    fn client_label_prefix(&self) -> &'static str;

    /// Identifier stamped by the platform crate's build script.
    fn build_id(&self) -> &'static str;

    /// Confirm the native WebView proxy before constructing a WebView.
    fn install_webview_proxy(&self, client: &crate::ProxyClient) -> Result<(), String>;

    /// Whether the WebView needs its own authenticated proxy cache.
    fn needs_proxy_cache(&self) -> bool {
        false
    }

    /// Prove a cached credential or seed one using a disposable view. The
    /// caller runs this off the UI thread after proving the listener.
    fn check_proxy_cache(&self, _client: &crate::ProxyClient, _prime: bool) -> bool {
        false
    }

    /// Confirm both session cookies, retaining the origin writer until the
    /// native completion callback finishes even if the caller times out.
    fn install_cookies(
        &self,
        origin: &str,
        gate: &str,
        csrf: &str,
        access: Option<AccessGuard>,
    ) -> Result<(), String>;

    /// Stop a protected page from Tauri's event loop before returning home.
    fn stop_webview_loading(&self, window_label: &str) -> Result<(), String>;

    /// Schedule browser sign-in; the callback settles the current attempt.
    fn start_signin(
        &self,
        authorize_url: &str,
        gateway_id: &str,
        attempt: Arc<GatewayAttempt>,
        shutdown: watch::Receiver<bool>,
    ) -> Result<(), String>;

    /// Read a credential; an absent or invalidated entry returns `Ok(None)`.
    fn load_pat(&self, account: &str) -> Result<Option<StoredPat>, String>;

    /// Store a credential without including its secret in errors or logs.
    fn store_pat(&self, account: &str, pat: &StoredPat) -> Result<(), String>;

    /// Remove a credential; an already absent entry is success.
    fn clear_pat(&self, account: &str) -> Result<(), String>;

    /// Install a platform Back affordance after main exists and after each
    /// finished main page load.
    fn on_main_webview_ready(&self) {}

    /// Register platform lifecycle delivery after shared setup completes.
    fn install_lifecycle_observer(&self) -> Result<(), String> {
        Ok(())
    }

    /// Keep the directory `dir` and everything in it out of device backups.
    /// A no-op where the app's files are not backed up: Android's backup
    /// and device-transfer rules already exclude them.
    fn exclude_from_backup(&self, _dir: &Path) -> Result<(), String> {
        Ok(())
    }

    /// Clear the WebView's HTTP caches and service workers, keeping local
    /// storage and cookies, and call `done` with the outcome, once. The
    /// default has nothing to clear: Android's activity deletes the
    /// WebView's cache before any WebView exists.
    fn clear_webview_cache(&self, done: Box<dyn FnOnce(Result<(), String>) + Send>) {
        done(Ok(()));
    }

    /// Whether the WebView's cache is cleared from here
    /// ([`Self::clear_webview_cache`]), so boot holds the launcher until the
    /// clear answers. Android's activity deletes the cache before any WebView
    /// exists, so it has nothing to hold for, and its main is built on the
    /// launcher's URL, which a WebView re-created after a configuration change
    /// loads again.
    fn clears_webview_cache(&self) -> bool {
        false
    }

    /// Show `url`, a `cs tunnel` listener on the phone's loopback, in a
    /// native view that carries no IPC and keeps the app in the foreground,
    /// so the tunnel stays open while it shows.
    fn open_tunnel_view(&self, _url: &str) -> Result<(), String> {
        Err("this platform has no view to open a tunnel in".to_string())
    }

    /// Offer `path`, a file the main WebView downloaded, through the
    /// platform's share sheet over the WebView.
    fn share_download(&self, _path: &Path) -> Result<(), String> {
        Err("this platform has no share sheet for downloads".to_string())
    }

    /// Present a native two-button confirmation alert for a Back or swipe
    /// gesture when the current page could not be verified. The platform
    /// settles the prompt asynchronously via `settle_back_confirm`.
    fn show_back_confirm(&self, request_id: u64, title: &str, message: &str) -> Result<(), String> {
        let _ = (request_id, title, message);
        Err("native back confirmation is unavailable on this platform".to_string())
    }

    /// Dismiss a presented native Back confirmation alert for
    /// `request_id` after navigation or destruction invalidates the prompt.
    fn dismiss_back_confirm(&self, request_id: u64) {
        let _ = request_id;
    }
}

#[cfg(test)]
#[derive(Default)]
pub(crate) struct FakePlatform {
    pub(crate) proxy_checks: std::sync::Mutex<Option<std::collections::VecDeque<(bool, bool)>>>,
    pub(crate) fail_install: std::sync::atomic::AtomicBool,
    pub(crate) calls: std::sync::Mutex<Vec<String>>,
    pub(crate) pat: std::sync::Mutex<Option<StoredPat>>,
    pub(crate) fail_signin: std::sync::atomic::AtomicBool,
    pub(crate) fail_stop: std::sync::atomic::AtomicBool,
    pub(crate) fail_back_confirm: std::sync::atomic::AtomicBool,
    pub(crate) back_confirm_requests: std::sync::Mutex<Vec<(u64, String, String)>>,
    pub(crate) dismissed_back_confirms: std::sync::Mutex<Vec<u64>>,
    #[allow(clippy::type_complexity)]
    pub(crate) on_show_back_confirm:
        std::sync::Mutex<Option<Arc<dyn Fn(u64, &str, &str) -> Result<(), String> + Send + Sync>>>,
    #[allow(clippy::type_complexity)]
    pub(crate) on_stop_webview_loading:
        std::sync::Mutex<Option<Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>>>,
    /// Act as a platform that clears nothing from Rust, as Android does.
    pub(crate) no_cache_clear: std::sync::atomic::AtomicBool,
    #[allow(clippy::type_complexity)]
    pub(crate) clear_done: std::sync::Mutex<Option<Box<dyn FnOnce(Result<(), String>) + Send>>>,
}

#[cfg(test)]
impl MobilePlatform for FakePlatform {
    fn client_label_prefix(&self) -> &'static str {
        "fake"
    }
    fn build_id(&self) -> &'static str {
        "fake-build"
    }
    fn needs_proxy_cache(&self) -> bool {
        self.proxy_checks.lock().unwrap().is_some()
    }
    fn check_proxy_cache(&self, _: &crate::ProxyClient, prime: bool) -> bool {
        let (expected, answer) = self
            .proxy_checks
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .pop_front()
            .unwrap();
        assert_eq!(prime, expected);
        answer
    }
    fn install_webview_proxy(&self, _: &crate::ProxyClient) -> Result<(), String> {
        if self.fail_install.load(std::sync::atomic::Ordering::Acquire) {
            return Err("unavailable".into());
        }
        Ok(())
    }
    fn install_cookies(
        &self,
        origin: &str,
        gate: &str,
        csrf: &str,
        _access: Option<AccessGuard>,
    ) -> Result<(), String> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("cookies:{origin}:{gate}:{csrf}"));
        Ok(())
    }
    fn stop_webview_loading(&self, label: &str) -> Result<(), String> {
        self.calls.lock().unwrap().push(format!("stop:{label}"));
        let hook = self.on_stop_webview_loading.lock().unwrap().clone();
        if let Some(hook) = hook {
            return hook(label);
        }
        if self.fail_stop.load(std::sync::atomic::Ordering::Relaxed) {
            Err("fake stop failed".into())
        } else {
            Ok(())
        }
    }
    fn start_signin(
        &self,
        _url: &str,
        id: &str,
        _attempt: Arc<GatewayAttempt>,
        _shutdown: watch::Receiver<bool>,
    ) -> Result<(), String> {
        self.calls.lock().unwrap().push(format!("signin:{id}"));
        if self.fail_signin.load(std::sync::atomic::Ordering::Relaxed) {
            Err("fake signin failed".into())
        } else {
            Ok(())
        }
    }
    fn load_pat(&self, account: &str) -> Result<Option<StoredPat>, String> {
        self.calls.lock().unwrap().push(format!("load:{account}"));
        Ok(self.pat.lock().unwrap().clone())
    }
    fn store_pat(&self, account: &str, pat: &StoredPat) -> Result<(), String> {
        self.calls.lock().unwrap().push(format!("store:{account}"));
        *self.pat.lock().unwrap() = Some(pat.clone());
        Ok(())
    }
    fn clear_pat(&self, account: &str) -> Result<(), String> {
        self.calls.lock().unwrap().push(format!("clear:{account}"));
        self.pat.lock().unwrap().take();
        Ok(())
    }
    fn exclude_from_backup(&self, dir: &Path) -> Result<(), String> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("exclude-from-backup:{}", dir.display()));
        Ok(())
    }
    fn clear_webview_cache(&self, done: Box<dyn FnOnce(Result<(), String>) + Send>) {
        self.calls
            .lock()
            .unwrap()
            .push("clear-webview-cache".into());
        *self.clear_done.lock().unwrap() = Some(done);
    }
    fn clears_webview_cache(&self) -> bool {
        !self
            .no_cache_clear
            .load(std::sync::atomic::Ordering::Relaxed)
    }
    fn open_tunnel_view(&self, url: &str) -> Result<(), String> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("open-tunnel-view:{url}"));
        Ok(())
    }
    fn show_back_confirm(&self, request_id: u64, title: &str, message: &str) -> Result<(), String> {
        self.calls
            .lock()
            .unwrap()
            .push(format!("back-confirm:{request_id}"));
        self.back_confirm_requests.lock().unwrap().push((
            request_id,
            title.to_string(),
            message.to_string(),
        ));
        let hook = self.on_show_back_confirm.lock().unwrap().clone();
        if let Some(hook) = hook {
            return hook(request_id, title, message);
        }
        if self
            .fail_back_confirm
            .load(std::sync::atomic::Ordering::Relaxed)
        {
            Err("fake back confirm failed".into())
        } else {
            Ok(())
        }
    }
    fn dismiss_back_confirm(&self, request_id: u64) {
        self.calls
            .lock()
            .unwrap()
            .push(format!("dismiss-back-confirm:{request_id}"));
        self.dismissed_back_confirms
            .lock()
            .unwrap()
            .push(request_id);
    }
}

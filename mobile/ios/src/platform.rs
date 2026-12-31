//! iOS native operations behind the shared mobile runtime's adapter.

use std::path::Path;
use std::sync::Arc;

use chan_mobile::{AccessGuard, GatewayAttempt, MobilePlatform, StoredPat};
use tauri::Manager;
use tokio::sync::watch;

pub(crate) struct IosPlatform {
    app: tauri::AppHandle,
}

impl IosPlatform {
    pub(crate) fn new(app: tauri::AppHandle) -> Self {
        crate::ios::stash_back_app(&app);
        crate::keyboard::stash_app(&app);
        crate::keyboard::install_main_menu_filter();
        Self { app }
    }
}

impl MobilePlatform for IosPlatform {
    fn client_label_prefix(&self) -> &'static str {
        "chan-ios"
    }

    fn build_id(&self) -> &'static str {
        env!("CHAN_IOS_BUILD_ID")
    }

    fn install_webview_proxy(&self, client: &chan_mobile::ProxyClient) -> Result<(), String> {
        crate::webview_proxy::install(client.address(), client.username(), client.password())
    }

    fn install_cookies(
        &self,
        origin: &str,
        gate: &str,
        csrf: &str,
        access: Option<AccessGuard>,
    ) -> Result<(), String> {
        crate::webview_proxy::install_cookies(&self.app, origin, gate, csrf, access)
    }

    fn stop_webview_loading(&self, window_label: &str) -> Result<(), String> {
        let window = self
            .app
            .get_webview_window(window_label)
            .ok_or_else(|| format!("WebView {window_label} is unavailable"))?;
        window
            .with_webview(|webview| {
                // SAFETY: Tauri supplies the live WKWebView on the UI thread.
                unsafe {
                    let view = &*webview.inner().cast::<objc2::runtime::AnyObject>();
                    let _: () = objc2::msg_send![view, stopLoading];
                }
            })
            .map_err(|error| format!("stopping WebView loading: {error}"))
    }

    fn start_signin(
        &self,
        authorize_url: &str,
        gateway_id: &str,
        attempt: Arc<GatewayAttempt>,
        shutdown: watch::Receiver<bool>,
    ) -> Result<(), String> {
        crate::mobile_auth_ios::start_mobile_signin(
            &self.app,
            authorize_url,
            gateway_id,
            &attempt,
            shutdown,
        )
    }

    fn load_pat(&self, account: &str) -> Result<Option<StoredPat>, String> {
        crate::pat_store::load(account)
    }

    fn store_pat(&self, account: &str, pat: &StoredPat) -> Result<(), String> {
        crate::pat_store::store(account, pat)
    }

    fn clear_pat(&self, account: &str) -> Result<(), String> {
        crate::pat_store::clear(account)
    }

    fn on_main_webview_ready(&self) {
        crate::ios::ensure_back_gesture();
        crate::keyboard::ensure_priority_key_commands();
    }

    fn exclude_from_backup(&self, dir: &Path) -> Result<(), String> {
        use objc2::runtime::AnyObject;
        use objc2_foundation::{NSNumber, NSString, NSURLIsExcludedFromBackupKey, NSURL};

        let path = dir
            .to_str()
            .ok_or_else(|| format!("{} is not UTF-8", dir.display()))?;
        let url = NSURL::fileURLWithPath_isDirectory(&NSString::from_str(path), true);
        let excluded = NSNumber::numberWithBool(true);
        let value: &AnyObject = &excluded;
        // SAFETY: the key is Foundation's own constant, and its value is the
        // NSNumber BOOL the key takes.
        unsafe { url.setResourceValue_forKey_error(Some(value), NSURLIsExcludedFromBackupKey) }
            .map_err(|error| {
                format!(
                    "excluding {} from backups: {}",
                    dir.display(),
                    error.localizedDescription()
                )
            })
    }

    fn clear_webview_cache(&self, done: Box<dyn FnOnce(Result<(), String>) + Send>) {
        crate::webview_cache::clear(done);
    }

    fn clears_webview_cache(&self) -> bool {
        true
    }

    fn open_tunnel_view(&self, url: &str) -> Result<(), String> {
        crate::tunnel_view::open(&self.app, url)
    }

    fn share_download(&self, path: &Path) -> Result<(), String> {
        crate::share_sheet::open(&self.app, path)
    }

    fn install_lifecycle_observer(&self) -> Result<(), String> {
        crate::mobile_auth_ios::ensure_mobile_lifecycle_observer(&self.app);
        Ok(())
    }

    fn show_back_confirm(&self, request_id: u64, title: &str, message: &str) -> Result<(), String> {
        crate::ios::show_back_confirm(&self.app, request_id, title, message)
    }

    fn dismiss_back_confirm(&self, request_id: u64) {
        crate::ios::dismiss_back_confirm(&self.app, request_id);
    }
}

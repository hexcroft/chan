//! Android operations and callbacks for the shared mobile runtime.

use std::sync::{Arc, Mutex, OnceLock};

use chan_mobile::{AccessGuard, GatewayAttempt, MobileAuthOutcome, MobilePlatform, StoredPat};
use jni::objects::{JClass, JString, JValue};
use jni::sys::{jboolean, jint, jlong, jstring, JNI_FALSE, JNI_TRUE};
use jni::JNIEnv;
use tokio::sync::watch;

use crate::cookies::CookieRequests;
use crate::native::{Native, NATIVE_WAIT};

static PLATFORM: OnceLock<Arc<AndroidPlatform>> = OnceLock::new();

struct SignIn {
    id: i64,
    gateway: String,
    attempt: Arc<GatewayAttempt>,
}

pub(crate) struct AndroidPlatform {
    app: tauri::AppHandle,
    native: Arc<Native>,
    signin: Mutex<Option<SignIn>>,
    cookies: CookieRequests,
    proxy_proof: Mutex<Option<chan_mobile::WebViewProof>>,
}

impl AndroidPlatform {
    pub(crate) fn install(app: tauri::AppHandle, native: Arc<Native>) -> Arc<Self> {
        let platform = Arc::new(Self {
            app,
            native,
            signin: Mutex::new(None),
            cookies: CookieRequests::default(),
            proxy_proof: Mutex::new(None),
        });
        assert!(
            PLATFORM.set(Arc::clone(&platform)).is_ok(),
            "Android platform initialized twice"
        );
        platform
    }

    fn finish_signin(&self, id: i64) {
        let Ok(mut slot) = self.signin.lock() else {
            return;
        };
        if slot.as_ref().is_none_or(|slot| slot.id != id) {
            return;
        }
        slot.take();
        drop(slot);
        let native = Arc::clone(&self.native);
        let _ = self.native.post(move |env| {
            let _ = native.bridge(env, "finishSignIn", "(J)V", &[JValue::Long(id)]);
        });
    }

    fn settle(&self, id: i64, outcome: MobileAuthOutcome) {
        let current = {
            let Ok(slot) = self.signin.lock() else {
                return;
            };
            slot.as_ref()
                .filter(|slot| slot.id == id)
                .map(|slot| (slot.gateway.clone(), Arc::clone(&slot.attempt)))
        };
        if let Some((gateway, attempt)) = current {
            if chan_mobile::signin_attempt_is_current(&gateway, &attempt) {
                // Synchronous classify/take preserves Java's FIFO callback order.
                chan_mobile::settle_mobile_outcome(self.app.clone(), &gateway, &attempt, outcome);
            }
            if !chan_mobile::signin_attempt_is_current(&gateway, &attempt) {
                self.finish_signin(id);
            }
        }
    }
}

impl MobilePlatform for AndroidPlatform {
    fn client_label_prefix(&self) -> &'static str {
        crate::PAT_LABEL_PREFIX
    }
    fn build_id(&self) -> &'static str {
        crate::BUILD_ID
    }

    fn install_webview_proxy(&self, client: &chan_mobile::ProxyClient) -> Result<(), String> {
        let addr = client.address();
        self.native.with_env(|env| {
            let host = env
                .new_string(addr.ip().to_string())
                .map_err(|_| "Cannot encode proxy address")?;
            self.native.bridge(
                env,
                "installProxy",
                "(Ljava/lang/String;I)V",
                &[(&host).into(), JValue::Int(i32::from(addr.port()))],
            )?;
            tracing::info!("Android WebView proxy confirmed");
            Ok(())
        })
    }

    fn needs_proxy_cache(&self) -> bool {
        true
    }

    fn check_proxy_cache(&self, client: &chan_mobile::ProxyClient, prime: bool) -> bool {
        let Ok(proof) = client.begin_webview_proof(prime) else {
            return false;
        };
        let url = proof.url().to_owned();
        let Ok(mut slot) = self.proxy_proof.lock() else {
            return false;
        };
        *slot = Some(proof);
        drop(slot);
        let loaded = self
            .native
            .with_env(|env| self.native.check_proxy(env, &url, prime));
        let Ok(mut slot) = self.proxy_proof.lock() else {
            return false;
        };
        slot.take_if(|proof| proof.url() == url)
            .is_some_and(|proof| loaded == Ok(true) && proof.confirmed())
    }

    fn install_cookies(
        &self,
        origin: &str,
        gate: &str,
        csrf: &str,
        access: Option<AccessGuard>,
    ) -> Result<(), String> {
        if let Some(access) = &access {
            access.check(origin)?;
        }
        let writer = match &access {
            Some(access) => access.cookie_writer(origin)?,
            None => chan_mobile::cookie_writer_for_origin(&self.app, origin)?,
        };
        let id = self.native.id();
        let (request, recv) = self.cookies.begin(id, origin.into(), access, writer)?;
        let native = Arc::clone(&self.native);
        let (origin, gate, csrf) = (origin.to_string(), gate.to_string(), csrf.to_string());
        let posted = self.native.post(move |env| {
            let platform = PLATFORM.get().expect("UI dispatch follows platform setup");
            let result = (|| {
                let origin = env
                    .new_string(origin)
                    .map_err(|_| "Cannot encode cookie origin")?;
                let gate = env
                    .new_string(gate)
                    .map_err(|_| "Cannot encode session cookie")?;
                let csrf = env
                    .new_string(csrf)
                    .map_err(|_| "Cannot encode session cookie")?;
                native.bridge(
                    env,
                    "installCookies",
                    "(JLjava/lang/String;Ljava/lang/String;Ljava/lang/String;)V",
                    &[
                        JValue::Long(id),
                        (&origin).into(),
                        (&gate).into(),
                        (&csrf).into(),
                    ],
                )?;
                Ok(())
            })();
            if let Err(error) = result {
                platform.cookies.finish(id, Err(error));
            }
        });
        if let Err(error) = posted {
            self.cookies.finish(id, Err(error.clone()));
            return Err(error);
        }
        request.wait(recv, NATIVE_WAIT)
    }

    fn stop_webview_loading(&self, window_label: &str) -> Result<(), String> {
        if window_label != "main" {
            return Err("Unknown Android WebView".into());
        }
        self.native.on_ui(|native, env, call| {
            call.check()?;
            native.bridge(env, "stopLoading", "()V", &[]).map(|_| ())
        })
    }

    fn start_signin(
        &self,
        authorize_url: &str,
        gateway_id: &str,
        attempt: Arc<GatewayAttempt>,
        mut shutdown: watch::Receiver<bool>,
    ) -> Result<(), String> {
        let id = self.native.id();
        let gateway = gateway_id.to_string();
        let url = authorize_url.to_string();
        let result = self.native.on_ui(move |native, env, call| {
            if !chan_mobile::signin_attempt_is_current(&gateway, &attempt) {
                return Err("Sign-in attempt was superseded".into());
            }
            // Admission and launch share the Java UI queue. A delayed caller
            // must not overwrite the native holder for a newer browser launch.
            let platform = PLATFORM.get().expect("sign-in follows platform setup");
            let mut slot = platform
                .signin
                .lock()
                .map_err(|_| "Android sign-in state is unavailable")?;
            call.check()?;
            *slot = Some(SignIn {
                id,
                gateway,
                attempt,
            });
            drop(slot);
            let url = env
                .new_string(url)
                .map_err(|_| "Cannot encode sign-in URL")?;
            call.check()?;
            match native.bridge(
                env,
                "launchSignIn",
                "(JLjava/lang/String;)Ljava/lang/String;",
                &[JValue::Long(id), (&url).into()],
            )? {
                Some(error) => Err(error),
                None => Ok(()),
            }
        });
        if result.is_err() {
            self.finish_signin(id);
        } else {
            tauri::async_runtime::spawn(async move {
                if !*shutdown.borrow_and_update() {
                    let _ = shutdown.changed().await;
                }
                if let Some(platform) = PLATFORM.get() {
                    platform.finish_signin(id);
                }
            });
        }
        result
    }

    fn load_pat(&self, account: &str) -> Result<Option<StoredPat>, String> {
        let Some(value) = self.native.credential("load", account.into(), None)? else {
            return Ok(None);
        };
        match serde_json::from_str(&value) {
            Ok(pat) => Ok(Some(pat)),
            Err(_) => {
                self.clear_pat(account)?;
                Ok(None)
            }
        }
    }

    fn store_pat(&self, account: &str, pat: &StoredPat) -> Result<(), String> {
        let value = serde_json::to_string(pat).map_err(|_| "Cannot encode gateway credential")?;
        self.native
            .credential("store", account.into(), Some(value))
            .map(|_| ())
    }

    fn clear_pat(&self, account: &str) -> Result<(), String> {
        self.native
            .credential("clear", account.into(), None)
            .map(|_| ())
    }

    fn on_main_webview_ready(&self) {
        let native = Arc::clone(&self.native);
        let _ = self.native.post(move |env| {
            let _ = native.bridge(env, "mainWebViewReady", "()V", &[]);
        });
    }

    fn open_tunnel_view(&self, url: &str) -> Result<(), String> {
        let url = url.to_string();
        self.native.on_ui(move |native, env, call| {
            call.check()?;
            let url = env
                .new_string(url)
                .map_err(|_| "Cannot encode the tunnel's address")?;
            match native.bridge(
                env,
                "openTunnelView",
                "(Ljava/lang/String;)Ljava/lang/String;",
                &[(&url).into()],
            )? {
                Some(error) => Err(error),
                None => Ok(()),
            }
        })
    }

    fn install_lifecycle_observer(&self) -> Result<(), String> {
        let native = Arc::clone(&self.native);
        // First WebView creation can occupy the Java looper. Setup must not wait on it.
        self.native.post(move |env| {
            if native.bridge(env, "enableNative", "()V", &[]).is_err() {
                tracing::error!("Android lifecycle observer installation failed");
            }
        })
    }

    fn show_back_confirm(&self, request_id: u64, title: &str, message: &str) -> Result<(), String> {
        let native = Arc::clone(&self.native);
        let app = self.app.clone();
        let title = title.to_string();
        let message = message.to_string();
        self.native.post(move |env| {
            let shown = (|| -> Result<(), String> {
                let title = env
                    .new_string(title)
                    .map_err(|_| "Cannot encode confirm title")?;
                let message = env
                    .new_string(message)
                    .map_err(|_| "Cannot encode confirm message")?;
                native.bridge(
                    env,
                    "showBackConfirm",
                    "(JLjava/lang/String;Ljava/lang/String;)V",
                    &[
                        JValue::Long(request_id as i64),
                        (&title).into(),
                        (&message).into(),
                    ],
                )?;
                Ok(())
            })();
            // Settle false when UI-looper encoding or bridge invocation fails
            // after post() succeeded so the back state machine never wedges.
            if shown.is_err() {
                chan_mobile::settle_back_confirm(&app, request_id, false);
            }
        })
    }

    fn dismiss_back_confirm(&self, request_id: u64) {
        let native = Arc::clone(&self.native);
        let _ = self.native.post(move |env| {
            let _ = native.bridge(
                env,
                "dismissBackConfirm",
                "(J)V",
                &[JValue::Long(request_id as i64)],
            );
        });
    }
}

#[no_mangle]
extern "system" fn Java_app_chan_android_ChanAndroidBridge_nativeProxyPassword(
    mut env: JNIEnv<'_>,
    _: JClass<'_>,
    url: JString<'_>,
) -> jstring {
    let Some(platform) = PLATFORM.get() else {
        return std::ptr::null_mut();
    };
    let Ok(Some(url)) = crate::native::string(&mut env, url.into()) else {
        return std::ptr::null_mut();
    };
    let password = platform
        .proxy_proof
        .lock()
        .ok()
        .and_then(|slot| slot.as_ref()?.challenge_password(&url).map(str::to_owned));
    password
        .and_then(|s| env.new_string(s).ok())
        .map_or(std::ptr::null_mut(), JString::into_raw)
}

fn download_proxy(port: jint) -> Option<(i64, chan_mobile::ProxyClient)> {
    let platform = PLATFORM.get()?;
    let port = u16::try_from(port).ok()?;
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        tauri::async_runtime::block_on(chan_mobile::download_proxy(&platform.app, port))
    }))
    .ok()
    .flatten()
}

#[no_mangle]
extern "system" fn Java_app_chan_android_ChanAndroidBridge_nativeDownloadGeneration(
    _: JNIEnv<'_>,
    _: JClass<'_>,
    port: jint,
) -> jlong {
    download_proxy(port).map_or(-1, |(generation, _)| generation)
}

#[no_mangle]
extern "system" fn Java_app_chan_android_ChanAndroidBridge_nativeDownloadAuthorization(
    env: JNIEnv<'_>,
    _: JClass<'_>,
    port: jint,
    expected: jlong,
) -> jstring {
    download_proxy(port)
        .filter(|(generation, _)| *generation == expected)
        .and_then(|(_, client)| env.new_string(client.authorization()).ok())
        .map_or(std::ptr::null_mut(), JString::into_raw)
}

#[no_mangle]
extern "system" fn Java_app_chan_android_ChanAndroidBridge_nativeRunUi(
    mut env: JNIEnv<'_>,
    _: JClass<'_>,
    id: jlong,
) {
    if let Some(platform) = PLATFORM.get() {
        platform.native.run_ui(&mut env, id);
    }
}

#[no_mangle]
extern "system" fn Java_app_chan_android_ChanAndroidBridge_nativeResume(
    _: JNIEnv<'_>,
    _: JClass<'_>,
    serial: jlong,
) {
    let Some(platform) = PLATFORM.get() else {
        return;
    };
    // Capture before spawning: a later stop must supersede this generation.
    let ticket = chan_mobile::foreground_resume_ticket(&platform.app);
    tauri::async_runtime::spawn(async move {
        let completed = match ticket {
            Ok(ticket) => crate::lifecycle::resume_completed(
                chan_mobile::complete_mobile_foreground_resume(&platform.app, ticket).await,
            ),
            Err(_) => false,
        };
        let native = Arc::clone(&platform.native);
        let _ = platform.native.post(move |env| {
            let _ = native.bridge(
                env,
                "completeForegroundResume",
                "(JZ)V",
                &[
                    JValue::Long(serial),
                    JValue::Bool(if completed { JNI_TRUE } else { JNI_FALSE }),
                ],
            );
        });
    });
}

#[no_mangle]
extern "system" fn Java_app_chan_android_ChanAndroidBridge_nativeSuspend(
    _: JNIEnv<'_>,
    _: JClass<'_>,
) {
    if let Some(platform) = PLATFORM.get() {
        if let Ok(mut proof) = platform.proxy_proof.lock() {
            proof.take();
        }
        if chan_mobile::suspend_mobile(&platform.app).is_err() {
            tracing::warn!("Android background suspension failed");
        }
    }
}

#[no_mangle]
extern "system" fn Java_app_chan_android_ChanAndroidBridge_nativeAuthCallback(
    mut env: JNIEnv<'_>,
    _: JClass<'_>,
    id: jlong,
    raw: JString<'_>,
) {
    if let Some(platform) = PLATFORM.get() {
        match crate::native::string(&mut env, raw.into()) {
            Ok(Some(raw)) => platform.settle(id, MobileAuthOutcome::CallbackUrl(raw)),
            _ => platform.settle(
                id,
                MobileAuthOutcome::Failed("Cannot read browser callback".into()),
            ),
        }
    }
}

#[no_mangle]
extern "system" fn Java_app_chan_android_ChanAndroidBridge_nativeAuthDismissed(
    _: JNIEnv<'_>,
    _: JClass<'_>,
    id: jlong,
) {
    if let Some(platform) = PLATFORM.get() {
        platform.settle(id, MobileAuthOutcome::Cancelled);
    }
}

#[no_mangle]
extern "system" fn Java_app_chan_android_ChanAndroidBridge_nativeCookieRequestCurrent(
    _: JNIEnv<'_>,
    _: JClass<'_>,
    id: jlong,
) -> jboolean {
    let Some(platform) = PLATFORM.get() else {
        return JNI_FALSE;
    };
    if platform.cookies.current(id) {
        JNI_TRUE
    } else {
        JNI_FALSE
    }
}

#[no_mangle]
extern "system" fn Java_app_chan_android_ChanAndroidBridge_nativeCookiesComplete(
    _: JNIEnv<'_>,
    _: JClass<'_>,
    id: jlong,
    error: JString<'_>,
) {
    if let Some(platform) = PLATFORM.get() {
        platform.cookies.finish(
            id,
            if error.is_null() {
                Ok(())
            } else {
                Err("Android session cookie installation failed".into())
            },
        );
    }
}

#[no_mangle]
extern "system" fn Java_app_chan_android_ChanAndroidBridge_nativeBack(
    _: JNIEnv<'_>,
    _: JClass<'_>,
) -> jboolean {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let Some(platform) = PLATFORM.get() else {
            return JNI_FALSE;
        };
        match chan_mobile::main_is_launcher(&platform.app) {
            Ok(true) => {
                tracing::info!("Android nativeBack: background launcher");
                JNI_TRUE
            }
            Ok(false) => {
                tracing::info!("Android nativeBack: request leave to launcher");
                chan_mobile::request_back_to_computers(&platform.app);
                JNI_FALSE
            }
            Err(_) => {
                tracing::warn!("Android Back has no committed main page");
                JNI_FALSE
            }
        }
    }))
    .unwrap_or(JNI_FALSE)
}

#[no_mangle]
extern "system" fn Java_app_chan_android_ChanAndroidBridge_nativeBackConfirmSettled(
    _: JNIEnv<'_>,
    _: JClass<'_>,
    request_id: jlong,
    proceed: jboolean,
) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if let Some(platform) = PLATFORM.get() {
            chan_mobile::settle_back_confirm(&platform.app, request_id as u64, proceed != 0);
        }
    }));
}

#[no_mangle]
extern "system" fn Java_app_chan_android_ChanAndroidBridge_nativeWebViewAttached(
    _: JNIEnv<'_>,
    _: JClass<'_>,
) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if let Some(platform) = PLATFORM.get() {
            chan_mobile::on_android_webview_attached(&platform.app);
        }
    }));
}

#[no_mangle]
extern "system" fn Java_app_chan_android_ChanAndroidBridge_nativeActivityDestroyed(
    _: JNIEnv<'_>,
    _: JClass<'_>,
) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if let Some(platform) = PLATFORM.get() {
            if let Ok(mut proof) = platform.proxy_proof.lock() {
                proof.take();
            }
            chan_mobile::on_android_activity_destroyed(&platform.app);
        }
    }));
}

#[no_mangle]
extern "system" fn Java_app_chan_android_ChanAndroidBridge_nativeMainPageStarted(
    mut env: JNIEnv<'_>,
    _: JClass<'_>,
    load_seq: jlong,
    url: JString<'_>,
) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if let Some(platform) = PLATFORM.get() {
            if let Ok(Some(url)) = crate::native::string(&mut env, url.into()) {
                chan_mobile::on_android_page_started(&platform.app, load_seq as u64, &url);
            }
        }
    }));
}

#[no_mangle]
extern "system" fn Java_app_chan_android_ChanAndroidBridge_nativeMainPageCommitVisible(
    mut env: JNIEnv<'_>,
    _: JClass<'_>,
    load_seq: jlong,
    url: JString<'_>,
) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if let Some(platform) = PLATFORM.get() {
            if let Ok(Some(url)) = crate::native::string(&mut env, url.into()) {
                chan_mobile::on_android_commit_visible(&platform.app, load_seq as u64, &url);
            }
        }
    }));
}

#[no_mangle]
extern "system" fn Java_app_chan_android_ChanAndroidBridge_nativeMainPageFinished(
    mut env: JNIEnv<'_>,
    _: JClass<'_>,
    load_seq: jlong,
    url: JString<'_>,
) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if let Some(platform) = PLATFORM.get() {
            if let Ok(Some(url)) = crate::native::string(&mut env, url.into()) {
                chan_mobile::on_android_page_finished(&platform.app, load_seq as u64, &url);
            }
        }
    }));
}

#[no_mangle]
extern "system" fn Java_app_chan_android_ChanAndroidBridge_nativeMainFrameError(
    mut env: JNIEnv<'_>,
    _: JClass<'_>,
    load_seq: jlong,
    url: JString<'_>,
    error_code: jint,
    retrying: jboolean,
) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if let Some(platform) = PLATFORM.get() {
            let url_opt = crate::native::string(&mut env, url.into()).ok().flatten();
            chan_mobile::on_android_main_frame_error(
                &platform.app,
                load_seq as u64,
                url_opt.as_deref(),
                error_code,
                retrying != 0,
            );
        }
    }));
}

/// Asks `answer` about a URL from Java. Chromium's request thread calls in too,
/// and a panic unwinding into Java aborts the app, so an unreadable string or a
/// panic answers false.
fn answer_url(env: &mut JNIEnv<'_>, url: JString<'_>, answer: fn(&str) -> bool) -> jboolean {
    let Ok(Some(url)) = crate::native::string(env, url.into()) else {
        return JNI_FALSE;
    };
    match std::panic::catch_unwind(|| answer(&url)) {
        Ok(true) => JNI_TRUE,
        Ok(false) | Err(_) => JNI_FALSE,
    }
}

#[no_mangle]
extern "system" fn Java_app_chan_android_ChanAndroidBridge_nativeMainUrlAllowed(
    mut env: JNIEnv<'_>,
    _: JClass<'_>,
    url: JString<'_>,
) -> jboolean {
    answer_url(&mut env, url, chan_mobile::main_url_allowed)
}

#[no_mangle]
extern "system" fn Java_app_chan_android_ChanAndroidBridge_nativeMainIsHome(
    mut env: JNIEnv<'_>,
    _: JClass<'_>,
    url: JString<'_>,
) -> jboolean {
    answer_url(&mut env, url, chan_mobile::main_is_home)
}

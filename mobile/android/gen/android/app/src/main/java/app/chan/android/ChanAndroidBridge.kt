package app.chan.android

import android.app.AlertDialog
import android.content.ActivityNotFoundException
import android.content.Intent
import android.net.Uri
import android.os.Handler
import android.os.Looper
import android.webkit.CookieManager
import android.webkit.WebView
import androidx.browser.customtabs.CustomTabsClient
import androidx.browser.customtabs.CustomTabsIntent
import androidx.webkit.ProxyConfig
import androidx.webkit.ProxyController
import androidx.webkit.WebViewFeature
import java.lang.ref.WeakReference
import java.util.concurrent.CountDownLatch
import java.util.concurrent.Executor
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit

object ChanAndroidBridge {
    private var activity = WeakReference<MainActivity>(null)
    private var webView = WeakReference<WebView>(null)
    private var currentAlert: AlertDialog? = null
    private var alertOwner: MainActivity? = null
    private var alertRequestId: Long = 0L
    private var alertSettle: ((Boolean) -> Unit)? = null
    private val ui = Handler(Looper.getMainLooper())
    private val auth = AuthBridge(
        nativeResume = ::nativeResume,
        nativeSuspend = ::nativeSuspend,
        nativeAuthCallback = ::nativeAuthCallback,
        nativeAuthDismissed = ::nativeAuthDismissed,
        postDelayed = { delay, callback -> ui.postDelayed({ callback() }, delay) },
    )
    private val proxyExecutor = Executor { command ->
        Thread(command, "chan-proxy-confirm").apply { isDaemon = true }.start()
    }
    private val cookieExecutor = Executors.newSingleThreadExecutor { command ->
        Thread(command, "chan-cookie-flush").apply { isDaemon = true }
    }

    private fun requireMainThread() {
        check(Looper.myLooper() == Looper.getMainLooper()) { "Android UI operation off main thread" }
    }

    /** Tauri's event loop is not Android's UI looper. Never wait here for Rust. */
    @JvmStatic
    fun dispatch(id: Long) {
        check(ui.post { nativeRunUi(id) }) { "Android UI dispatcher is unavailable" }
    }

    internal fun attach(value: MainActivity) {
        requireMainThread()
        activity = WeakReference(value)
    }

    internal fun attachWebView(value: WebView) {
        requireMainThread()
        webView = WeakReference(value)
        nativeWebViewAttached()
        // wry installs its own client after this returns, in the same main-looper
        // turn, and queues the first load through the view, which holds it until
        // the view is first attached. The main looper runs the wrap on its next
        // turn, attached or not: after wry's client and before that load.
        ui.post { guardNavigation(value) }
    }

    private fun guardNavigation(view: WebView) {
        val client = view.webViewClient
        if (client is NavigationGuard) return
        view.webViewClient = NavigationGuard(
            client,
            allowed = { nativeMainUrlAllowed(it.url.toString()) },
            home = ::nativeMainIsHome,
            onStarted = ::nativeMainPageStarted,
            onCommitVisible = ::nativeMainPageCommitVisible,
            onFinished = ::nativeMainPageFinished,
            onMainFrameError = ::nativeMainFrameError,
        )
    }

    internal fun detach(value: MainActivity) {
        requireMainThread()
        if (alertOwner === value) {
            dismissActiveBackAlert()
        }
        if (activity.get() === value) {
            val notifyDestroyed = webView.get() != null || auth.nativeEnabled
            activity.clear()
            webView.clear()
            if (notifyDestroyed) {
                nativeActivityDestroyed()
            }
        }
    }

    /** Enabled by the adapter only after common setup and native app-handle registration. */
    @JvmStatic
    fun enableNative() {
        requireMainThread()
        auth.enableNative()
    }

    internal fun onStart() {
        requireMainThread()
        auth.onStart()
    }

    internal fun onResume() {
        requireMainThread()
        auth.onResume()
    }

    internal fun onPause() {
        requireMainThread()
        auth.onPause()
    }

    internal fun onStop() {
        requireMainThread()
        auth.onStop()
    }

    internal fun queueCallback(value: String) {
        requireMainThread()
        auth.queueCallback(value)
    }

    @JvmStatic
    fun completeForegroundResume(serial: Long, completedCurrent: Boolean) {
        requireMainThread()
        auth.completeForegroundResume(serial, completedCurrent)
    }

    @JvmStatic
    fun finishSignIn(id: Long) {
        requireMainThread()
        auth.finish(id)
    }

    /** Returns a credential-free error; Rust owns final settlement and attempt identity. */
    @JvmStatic
    fun launchSignIn(id: Long, authorizeUrl: String): String? {
        requireMainThread()
        auth.begin(id)
        if (!auth.nativeEnabled) return "Android authentication is unavailable"
        val current = activity.get() ?: return "Android activity is unavailable"
        val uri = Uri.parse(authorizeUrl)
        if (uri.scheme != "https" || uri.host.isNullOrBlank() || uri.userInfo != null) {
            return "Sign-in requires an HTTPS gateway"
        }
        try {
            val provider = CustomTabsClient.getPackageName(current, null)
            if (provider != null) {
                try {
                    CustomTabsIntent.Builder().build().apply { intent.setPackage(provider) }
                        .launchUrl(current, uri)
                    return null
                } catch (_: ActivityNotFoundException) {
                    // A provider can disappear between package lookup and launch.
                }
            }
            current.startActivity(Intent(Intent.ACTION_VIEW, uri).addCategory(Intent.CATEGORY_BROWSABLE))
            return null
        } catch (_: ActivityNotFoundException) {
            auth.finish(id)
            return "No browser is available for gateway sign-in"
        } catch (_: Exception) {
            auth.finish(id)
            return "Cannot open gateway sign-in in a browser"
        }
    }

    /** No direct fallback, including for localhost; ConnectProxy also forwards plain HTTP. */
    @JvmStatic
    fun installProxy(host: String, port: Int) {
        check(Looper.myLooper() != Looper.getMainLooper()) { "Cannot wait for proxy installation on the UI thread" }
        require(host == "127.0.0.1" && port in 1..65535) { "Proxy must use the IPv4 loopback listener" }
        check(WebViewFeature.isFeatureSupported(WebViewFeature.PROXY_OVERRIDE)) {
            "This WebView does not support the required proxy override"
        }
        val config = ProxyConfig.Builder().addProxyRule("http://$host:$port").removeImplicitRules().build()
        val confirmed = CountDownLatch(1)
        ProxyController.getInstance().setProxyOverride(config, proxyExecutor) { confirmed.countDown() }
        try {
            check(confirmed.await(5, TimeUnit.SECONDS)) { "WebView proxy confirmation timed out" }
        } catch (error: InterruptedException) {
            Thread.currentThread().interrupt()
            throw IllegalStateException("WebView proxy installation interrupted", error)
        }
        // The app's own fetch of a WebView download takes the same route.
        WebDownloads.useProxy(host, port)
    }

    /** Rust owns the one-time URL and verifies the authenticated request after this returns. */
    @JvmStatic
    fun checkProxy(url: String, prime: Boolean, timeoutMs: Int): Boolean =
        ProxyProbe.check(url, prime, timeoutMs, ::nativeProxyPassword)

    /** UI dispatch only; the Rust request retains its writer through nativeCookiesComplete. */
    @JvmStatic
    fun installCookies(requestId: Long, origin: String, gate: String, csrf: String) {
        requireMainThread()
        check(auth.nativeEnabled) { "Android cookie bridge is unavailable" }
        val cookies = SessionCookies(origin, gate, csrf)
        val manager = CookieManager.getInstance()
        val store = object : SessionCookieStore {
            override fun set(origin: String, header: String, callback: (Boolean) -> Unit) {
                manager.setCookie(origin, header) { callback(it == true) }
            }
            override fun flush(callback: (Boolean) -> Unit) {
                cookieExecutor.execute {
                    val flushed = try {
                        manager.flush()
                        true
                    } catch (_: Exception) {
                        false
                    }
                    // CookieWrite's state and native completion remain on the UI looper.
                    ui.post { callback(flushed) }
                }
            }
            override fun read(origin: String): String? = manager.getCookie(origin)
        }
        CookieWrite(cookies, store,
            current = { nativeCookieRequestCurrent(requestId) },
            complete = { error -> nativeCookiesComplete(requestId, error) },
        ).start()
    }

    /** Shows a `cs tunnel` listener; returns a credential-free error. */
    @JvmStatic
    fun openTunnelView(url: String): String? {
        requireMainThread()
        val current = activity.get() ?: return "Android activity is unavailable"
        return TunnelView.show(current, url)
    }

    @JvmStatic
    fun stopLoading() {
        requireMainThread()
        checkNotNull(webView.get()) { "Android webview is unavailable" }.stopLoading()
    }

    internal fun onBack() {
        requireMainThread()
        if (auth.nativeEnabled && nativeBack()) activity.get()?.moveTaskToBack(true)
    }

    @JvmStatic
    fun showBackConfirm(requestId: Long, title: String, message: String) {
        requireMainThread()
        dismissActiveBackAlert()
        val current = activity.get()
        if (current == null || current.isFinishing || current.isDestroyed) {
            nativeBackConfirmSettled(requestId, false)
            return
        }
        var settled = false
        val settle: (Boolean) -> Unit = { proceed ->
            if (!settled) {
                settled = true
                nativeBackConfirmSettled(requestId, proceed)
            }
        }
        val dialog = try {
            AlertDialog.Builder(current)
                .setTitle(title)
                .setMessage(message)
                .setCancelable(true)
                .setPositiveButton("Keep editing") { _, _ -> settle(false) }
                .setNegativeButton("Leave without these edits") { _, _ -> settle(true) }
                .setOnCancelListener { settle(false) }
                .create()
        } catch (_: RuntimeException) {
            settle(false)
            return
        }
        dialog.setOnDismissListener {
            if (currentAlert === dialog) {
                currentAlert = null
                alertOwner = null
                alertRequestId = 0L
                alertSettle = null
            }
            settle(false)
        }
        currentAlert = dialog
        alertOwner = current
        alertRequestId = requestId
        alertSettle = settle
        try {
            dialog.show()
        } catch (_: RuntimeException) {
            if (currentAlert === dialog) {
                currentAlert = null
                alertOwner = null
                alertRequestId = 0L
                alertSettle = null
            }
            runCatching { dialog.dismiss() }
            settle(false)
        }
    }

    @JvmStatic
    fun dismissBackConfirm(requestId: Long) {
        requireMainThread()
        if (currentAlert != null && alertRequestId == requestId) {
            dismissActiveBackAlert()
        }
    }

    private fun dismissActiveBackAlert() {
        val dialog = currentAlert ?: return
        val settle = alertSettle
        currentAlert = null
        alertOwner = null
        alertRequestId = 0L
        alertSettle = null
        runCatching { dialog.dismiss() }
        settle?.invoke(false)
    }

    @JvmStatic
    fun mainWebViewReady() {
        requireMainThread()
        activity.get()?.refreshInsets()
    }

    @JvmStatic private external fun nativeRunUi(id: Long)
    @JvmStatic private external fun nativeProxyPassword(url: String): String?
    @JvmStatic external fun nativeDownloadGeneration(port: Int): Long
    @JvmStatic external fun nativeDownloadAuthorization(port: Int, generation: Long): String?
    @JvmStatic private external fun nativeResume(serial: Long)
    @JvmStatic private external fun nativeSuspend()
    @JvmStatic private external fun nativeAuthCallback(id: Long, raw: String)
    @JvmStatic private external fun nativeAuthDismissed(id: Long)
    @JvmStatic private external fun nativeCookieRequestCurrent(id: Long): Boolean
    @JvmStatic private external fun nativeCookiesComplete(id: Long, error: String?)
    @JvmStatic private external fun nativeBack(): Boolean
    @JvmStatic private external fun nativeBackConfirmSettled(requestId: Long, proceed: Boolean)
    @JvmStatic private external fun nativeWebViewAttached()
    @JvmStatic private external fun nativeActivityDestroyed()
    @JvmStatic private external fun nativeMainPageStarted(loadSeq: Long, url: String)
    @JvmStatic private external fun nativeMainPageCommitVisible(loadSeq: Long, url: String)
    @JvmStatic private external fun nativeMainPageFinished(loadSeq: Long, url: String)
    @JvmStatic private external fun nativeMainFrameError(loadSeq: Long, url: String?, errorCode: Int, retrying: Boolean)
    @JvmStatic private external fun nativeMainUrlAllowed(url: String): Boolean
    @JvmStatic private external fun nativeMainIsHome(url: String): Boolean
}

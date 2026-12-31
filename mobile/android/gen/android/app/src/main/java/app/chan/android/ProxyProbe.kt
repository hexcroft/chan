package app.chan.android

import android.os.Handler
import android.os.Looper
import android.webkit.HttpAuthHandler
import android.webkit.WebResourceError
import android.webkit.WebResourceRequest
import android.webkit.WebResourceResponse
import android.webkit.WebSettings
import android.webkit.WebView
import android.webkit.WebViewClient
import java.io.ByteArrayInputStream
import java.lang.ref.WeakReference
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit

/** An unattached WebView owns exactly one synthetic load and never receives page content. */
internal object ProxyProbe {
    private class Foreground(activity: MainActivity) {
        val owner = WeakReference(activity)
        val app = activity.applicationContext
        var pending: Attempt? = null
    }

    private val ui = Handler(Looper.getMainLooper())
    @Volatile private var foreground: Foreground? = null

    fun activate(activity: MainActivity) {
        if (foreground?.owner?.get() !== activity) {
            foreground?.pending?.finish(false)
            foreground = Foreground(activity)
        }
    }

    fun cancel(activity: MainActivity) {
        val current = foreground ?: return
        if (current.owner.get() === activity) {
            foreground = null
            current.pending?.finish(false)
        }
    }

    fun check(url: String, prime: Boolean, timeoutMs: Int, password: (String) -> String?): Boolean {
        if (Looper.myLooper() == ui.looper || timeoutMs !in 1..10_000) return false
        val current = foreground ?: return false
        val attempt = Attempt(current)
        if (!ui.post { attempt.start(url, prime, password) }) return false
        return attempt.await(timeoutMs)
    }

    private class Attempt(private val owner: Foreground) {
        private val done = CountDownLatch(1)
        @Volatile private var cancelled = false
        @Volatile private var view: WebView? = null
        private var passed = false

        fun await(timeoutMs: Int): Boolean {
            try {
                return done.await(timeoutMs.toLong(), TimeUnit.MILLISECONDS) && passed && foreground === owner
            } catch (_: InterruptedException) {
                Thread.currentThread().interrupt()
                return false
            } finally {
                if (done.count != 0L) {
                    cancelled = true
                    ui.post { finish(false) }
                }
            }
        }

        fun start(url: String, prime: Boolean, password: (String) -> String?) {
            if (cancelled || owner !== foreground || owner.pending != null) return finish(false)
            owner.pending = this
            try {
                val probe = WebView(owner.app)
                view = probe
                probe.settings.apply {
                    javaScriptEnabled = false
                    allowFileAccess = false
                    allowContentAccess = false
                    cacheMode = WebSettings.LOAD_NO_CACHE
                }
                probe.webViewClient = ProxyProbeClient(
                    url, prime, { !cancelled && it === view && owner === foreground }, password,
                ) { success ->
                    // Leave the WebView callback before destroying its view.
                    ui.post { finish(success) }
                }
                probe.loadUrl(url)
            } catch (_: RuntimeException) {
                finish(false)
            }
        }

        fun finish(success: Boolean) {
            if (done.count == 0L) return
            if (owner.pending === this) owner.pending = null
            val probe = view
            view = null
            if (probe != null) {
                runCatching { probe.stopLoading() }
                val destroyed = runCatching { probe.destroy() }.isSuccess
                passed = success && destroyed && !cancelled && foreground === owner
            }
            done.countDown()
        }
    }
}

/**
 * HttpAuthHandler cannot distinguish proxy and origin challenges. Only this
 * view can ask native for the password, after the proxy saw this exact GET.
 */
internal class ProxyProbeClient(
    private val target: String,
    private val prime: Boolean,
    private val active: (WebView) -> Boolean,
    private val password: (String) -> String?,
    private val complete: (Boolean) -> Unit,
) : WebViewClient() {
    private var issued = false
    @Volatile private var closed = false

    // Reject any further callback even before the UI turn that destroys the view.
    private fun finish(success: Boolean) {
        if (closed) return
        closed = true
        complete(success)
    }

    override fun shouldOverrideUrlLoading(view: WebView, request: WebResourceRequest) = true

    override fun shouldInterceptRequest(view: WebView, request: WebResourceRequest): WebResourceResponse? {
        if (!closed && active(view) && request.isForMainFrame && request.method == "GET" && !request.isRedirect &&
            request.url.toString() == target
        ) return null
        return WebResourceResponse("text/plain", "utf-8", 403, "Forbidden", emptyMap(), ByteArrayInputStream(ByteArray(0)))
    }

    override fun onReceivedHttpAuthRequest(view: WebView, handler: HttpAuthHandler, host: String?, realm: String?) {
        if (prime && !closed && !issued && active(view) && host == "127.0.0.1" && realm == "chan-proxy") {
            issued = true
            val secret = password(target)
            if (secret != null && active(view)) {
                handler.proceed("chan", secret)
                return
            }
        }
        handler.cancel()
        finish(false)
    }

    override fun onPageFinished(view: WebView, url: String?) {
        finish(active(view) && target == url && issued == prime)
    }

    override fun onReceivedError(view: WebView, request: WebResourceRequest, error: WebResourceError) {
        if (request.isForMainFrame) finish(false)
    }
}

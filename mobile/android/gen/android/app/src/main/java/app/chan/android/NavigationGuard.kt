package app.chan.android

import android.graphics.Bitmap
import android.webkit.WebResourceError
import android.webkit.WebResourceRequest
import android.webkit.WebResourceResponse
import android.webkit.WebView
import android.webkit.WebViewClient
import java.io.ByteArrayInputStream

/**
 * Wraps wry's client on the main WebView so its pages stay on the ones native
 * code allows, including where wry's navigation hook is not asked: a subframe
 * navigation is refused here without the hook, so a disallowed subframe link
 * never reaches the external opener; a main-frame request off the allow list,
 * such as a form's POST or a load of wry's own scheme, is answered empty before
 * wry sees it, so the request never leaves and the page stays; and a home page
 * drops the back and forward list, so Back cannot return to a page that is no
 * longer allowed.
 *
 * Mirrors wry's ERROR_CONNECT retry tracking so native code sees proven
 * replacement signals (onPageCommitVisible and non-errored onPageFinished)
 * without treating provisional onPageStarted or synthetic error pages as
 * committed navigations.
 *
 * Every method wry's client overrides is forwarded to it unchanged; the rest
 * keep WebViewClient's defaults, as in wry's client. [allowed] is asked on
 * Chromium's request thread as well as the UI thread.
 */
internal class NavigationGuard(
    private val delegate: WebViewClient,
    private val allowed: (WebResourceRequest) -> Boolean,
    private val home: (String) -> Boolean,
    private val onStarted: (Long, String) -> Unit = { _, _ -> },
    private val onCommitVisible: (Long, String) -> Unit = { _, _ -> },
    private val onFinished: (Long, String) -> Unit = { _, _ -> },
    private val onMainFrameError: (Long, String?, Int, Boolean) -> Unit = { _, _, _, _ -> },
    private val requestUrl: (WebResourceRequest) -> String? = { runCatching { it.url?.toString() }.getOrNull() },
) : WebViewClient() {
    @Volatile private var loadSeq: Long = 0L
    @Volatile private var lastInterceptedUrl: String? = null
    @Volatile private var pendingUrlRedirect: String? = null
    @Volatile private var lastErroredUrl: String? = null

    override fun shouldOverrideUrlLoading(view: WebView, request: WebResourceRequest): Boolean {
        if (!request.isForMainFrame) return !allowed(request)
        return delegate.shouldOverrideUrlLoading(view, request)
    }

    // The allow list is asked before wry, whose own scheme would otherwise serve
    // a main frame off the list; subresources, wry's IPC and assets among them,
    // stay with wry whatever the list says. Only requests passed through to wry
    // update the shadowed intercept state, mirroring wry's pendingUrlRedirect
    // early return so ERROR_CONNECT retry detection matches RustWebViewClient.
    override fun shouldInterceptRequest(view: WebView, request: WebResourceRequest): WebResourceResponse? {
        if (request.isForMainFrame && !allowed(request)) return noContent()
        if (pendingUrlRedirect != null) {
            pendingUrlRedirect = null
        } else {
            lastInterceptedUrl = requestUrl(request)
        }
        return delegate.shouldInterceptRequest(view, request)
    }

    override fun onPageStarted(view: WebView, url: String?, favicon: Bitmap?) {
        val seq = ++loadSeq
        lastErroredUrl = null
        if (url != null) {
            onStarted(seq, url)
        }
        delegate.onPageStarted(view, url, favicon)
    }

    override fun onPageCommitVisible(view: WebView, url: String?) {
        delegate.onPageCommitVisible(view, url)
        if (url != null && url != lastErroredUrl) {
            onCommitVisible(loadSeq, url)
        }
    }

    override fun onPageFinished(view: WebView, url: String?) {
        // Notify native code before wry's onPageFinished so Tauri's Finished
        // hook observes the committed document state for this load.
        if (url != null && url != lastErroredUrl) {
            onFinished(loadSeq, url)
        }
        delegate.onPageFinished(view, url)
        if (url != null && home(url)) view.clearHistory()
    }

    override fun onReceivedError(view: WebView, request: WebResourceRequest, error: WebResourceError) {
        if (!request.isForMainFrame) {
            delegate.onReceivedError(view, request, error)
            return
        }
        recordMainFrameError(requestUrl(request), error.errorCode) {
            delegate.onReceivedError(view, request, error)
        }
    }

    internal fun recordMainFrameError(reqUrl: String?, errorCode: Int, forward: () -> Unit = {}) {
        val retrying = errorCode == ERROR_CONNECT && reqUrl != null && reqUrl != lastInterceptedUrl
        if (retrying) {
            pendingUrlRedirect = reqUrl
        } else {
            lastErroredUrl = reqUrl
        }
        forward()
        onMainFrameError(loadSeq, reqUrl, errorCode, retrying)
    }

    // A 204 ends a navigation with the current document still in place.
    private fun noContent() = WebResourceResponse(
        "text/plain",
        "utf-8",
        204,
        "No Content",
        emptyMap(),
        ByteArrayInputStream(ByteArray(0)),
    )
}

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
 * never reaches the external opener; a main-frame request wry does not answer,
 * such as a form's POST, is answered empty off the allow list, so the request
 * never leaves and the page stays; and a home page drops the back and forward
 * list, so Back cannot return to a page that is no longer allowed.
 *
 * Every method wry's client overrides is forwarded to it unchanged; the rest
 * keep WebViewClient's defaults, as in wry's client. [allowed] is asked on
 * Chromium's request thread as well as the UI thread.
 */
internal class NavigationGuard(
    private val delegate: WebViewClient,
    private val allowed: (WebResourceRequest) -> Boolean,
    private val home: (String) -> Boolean,
) : WebViewClient() {
    override fun shouldOverrideUrlLoading(view: WebView, request: WebResourceRequest): Boolean {
        if (!request.isForMainFrame) return !allowed(request)
        return delegate.shouldOverrideUrlLoading(view, request)
    }

    // wry answers its own scheme's requests first, whatever the allow list says.
    override fun shouldInterceptRequest(view: WebView, request: WebResourceRequest): WebResourceResponse? =
        delegate.shouldInterceptRequest(view, request)
            ?: if (request.isForMainFrame && !allowed(request)) noContent() else null

    override fun onPageStarted(view: WebView, url: String?, favicon: Bitmap?) =
        delegate.onPageStarted(view, url, favicon)

    override fun onPageFinished(view: WebView, url: String?) {
        delegate.onPageFinished(view, url)
        if (url != null && home(url)) view.clearHistory()
    }

    override fun onReceivedError(view: WebView, request: WebResourceRequest, error: WebResourceError) =
        delegate.onReceivedError(view, request, error)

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

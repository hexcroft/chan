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
    // UI-thread-confined load history binding delayed commit/finish/error
    // callbacks back to the exact load sequence that started their URL.
    private val startedLoads = ArrayDeque<StartedLoad>(MAX_STARTED_LOADS)

    private data class StartedLoad(
        val seq: Long,
        val key: String,
        var errored: Boolean = false,
        var committed: Boolean = false,
        var finished: Boolean = false,
    )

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
        if (url != null) {
            if (startedLoads.size >= MAX_STARTED_LOADS) {
                startedLoads.removeFirst()
            }
            startedLoads.addLast(StartedLoad(seq = seq, key = normalizeUrlForMatch(url)))
            onStarted(seq, url)
        }
        delegate.onPageStarted(view, url, favicon)
    }

    override fun onPageCommitVisible(view: WebView, url: String?) {
        delegate.onPageCommitVisible(view, url)
        if (url != null) {
            val seq = resolveCompletionSeq(url, forFinish = false)
            if (seq != UNMATCHED_SEQ) {
                onCommitVisible(seq, url)
            }
        }
    }

    override fun onPageFinished(view: WebView, url: String?) {
        // Notify native code before wry's onPageFinished so Tauri's Finished
        // hook observes the committed document state for this load.
        if (url != null) {
            val seq = resolveCompletionSeq(url, forFinish = true)
            if (seq != UNMATCHED_SEQ) {
                onFinished(seq, url)
            }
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
        val seq = resolveErrorSeq(reqUrl, markErrored = !retrying)
        forward()
        // Arm pendingUrlRedirect after forwarding so a synchronous intercept
        // triggered inside wry's onReceivedError mirrors RustWebViewClient.
        if (retrying) {
            pendingUrlRedirect = reqUrl
        }
        if (seq != UNMATCHED_SEQ) {
            onMainFrameError(seq, reqUrl, errorCode, retrying)
        }
    }

    internal fun hasPendingUrlRedirect(): Boolean = pendingUrlRedirect != null

    // Bind a commit or finish callback to the single eligible started load that
    // matches its normalized URL. Repeated unfinished loads with identical URLs
    // or callbacks matching no live started load return UNMATCHED_SEQ so a stale
    // load's callback is never mislabeled onto a newer navigation's sequence.
    private fun resolveCompletionSeq(url: String, forFinish: Boolean): Long {
        val key = normalizeUrlForMatch(url)
        var match: StartedLoad? = null
        var matchCount = 0
        for (entry in startedLoads) {
            val eligible = if (forFinish) !entry.finished else (!entry.committed && !entry.finished)
            if (eligible && entry.key == key) {
                match = entry
                matchCount++
            }
        }
        if (matchCount != 1 || match == null) {
            return UNMATCHED_SEQ
        }
        if (forFinish) {
            match.finished = true
        } else {
            match.committed = true
        }
        return if (match.errored) UNMATCHED_SEQ else match.seq
    }

    private fun resolveErrorSeq(url: String?, markErrored: Boolean): Long {
        if (url == null) return loadSeq
        val key = normalizeUrlForMatch(url)
        var latestUnfinished: StartedLoad? = null
        var unfinishedCount = 0
        for (entry in startedLoads) {
            if (!entry.finished && entry.key == key) {
                latestUnfinished = entry
                unfinishedCount++
            }
        }
        if (unfinishedCount == 1 && latestUnfinished != null) {
            if (markErrored) {
                latestUnfinished.errored = true
            }
            return latestUnfinished.seq
        }
        if (unfinishedCount > 1) {
            if (markErrored) {
                startedLoads.firstOrNull { !it.finished && !it.errored && it.key == key }
                    ?.let { it.errored = true }
            }
            return UNMATCHED_SEQ
        }
        val latestAny = startedLoads.lastOrNull { it.key == key }
        if (latestAny != null) {
            if (markErrored) {
                latestAny.errored = true
            }
            return latestAny.seq
        }
        return loadSeq
    }

    // Compare URLs ignoring the fragment and the transient `t` bearer parameter
    // that the workspace SPA strips with history.replaceState, while preserving
    // all other query parameters including unique launcher dispatch markers.
    private fun normalizeUrlForMatch(url: String): String {
        val withoutFragment = url.substringBefore('#')
        val queryStart = withoutFragment.indexOf('?')
        if (queryStart < 0) return withoutFragment
        val base = withoutFragment.substring(0, queryStart)
        val query = withoutFragment.substring(queryStart + 1)
        val kept = query.split('&').filter { it.isNotEmpty() && it.substringBefore('=') != "t" }
        return if (kept.isEmpty()) base else "$base?${kept.joinToString("&")}"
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

    companion object {
        internal const val UNMATCHED_SEQ: Long = 0L
        private const val MAX_STARTED_LOADS = 16
    }
}

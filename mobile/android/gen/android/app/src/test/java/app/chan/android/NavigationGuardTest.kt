package app.chan.android

import android.content.ContextWrapper
import android.graphics.Bitmap
import android.net.Uri
import android.webkit.WebResourceRequest
import android.webkit.WebResourceResponse
import android.webkit.WebView
import android.webkit.WebViewClient
import java.io.ByteArrayInputStream
import java.lang.reflect.Modifier
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNotSame
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test

class NavigationGuardTest {
    private val launcher = "http://127.0.0.1:4000/"
    private val remote = "https://devserver.example/?t=secret"
    private val wryPage = "http://tauri.localhost/"
    private val wryIpc = "http://ipc.localhost/"

    @Test
    fun everyMethodWrysClientOverridesIsForwarded() {
        val overrides = RustWebViewClient::class.java.declaredMethods.filter { method ->
            !Modifier.isPrivate(method.modifiers) && !method.isSynthetic &&
                runCatching { WebViewClient::class.java.getMethod(method.name, *method.parameterTypes) }.isSuccess
        }
        assertTrue("wry's client overrides nothing the test can see", overrides.isNotEmpty())
        for (method in overrides) {
            val forwarded = runCatching {
                NavigationGuard::class.java.getDeclaredMethod(method.name, *method.parameterTypes)
            }
            assertTrue("NavigationGuard drops wry's ${method.name}", forwarded.isSuccess)
        }
    }

    @Test
    fun aSubframeLeavesOnlyForAnAllowedPageAndWryIsNotAsked() {
        val driver = Driver()
        assertTrue(driver.navigate("mailto:a@example.com", main = false))
        assertTrue(driver.navigate(remote, main = false))
        assertFalse(driver.navigate(launcher, main = false))
        assertEquals(emptyList<String>(), driver.calls)
    }

    @Test
    fun aMainFrameNavigationIsWrysDecision() {
        val driver = Driver(overrides = true)
        assertTrue(driver.navigate(remote, main = true))
        assertTrue(driver.navigate(launcher, main = true))
        assertEquals(listOf("override $remote", "override $launcher"), driver.calls)
        assertEquals(emptyList<String>(), driver.asked)
    }

    @Test
    fun aMainFrameRequestOffTheAllowListIsAnsweredEmptyBeforeWryIsAsked() {
        val served = response()
        val driver = Driver(served = served)
        for (target in listOf(wryPage, remote)) {
            val answer = driver.load(target, main = true)
            assertNotNull(answer)
            assertNotSame("wry answered a main frame off the list: $target", served, answer)
        }
        assertEquals(emptyList<String>(), driver.calls)
        assertEquals(listOf(wryPage, remote), driver.asked)
    }

    @Test
    fun anAllowedMainFrameRequestIsWrysToAnswer() {
        val served = response()
        assertSame(served, Driver(served = served).load(launcher, main = true))
        val driver = Driver()
        assertNull(driver.load(launcher, main = true))
        assertEquals(listOf("intercept $launcher"), driver.calls)
        assertEquals(listOf(launcher), driver.asked)
    }

    @Test
    fun aSubresourceRequestIsWrysWhateverTheAllowList() {
        val served = response()
        val driver = Driver(served = served)
        assertSame(served, driver.load(wryIpc, main = false))
        assertSame(served, driver.load(remote, main = false))
        assertNull(Driver().load(remote, main = false))
        assertEquals(listOf("intercept $wryIpc", "intercept $remote"), driver.calls)
        assertEquals(emptyList<String>(), driver.asked)
    }

    @Test
    fun aHomePageClearsHistoryAfterWrySeesItFinish() {
        val driver = Driver()
        driver.guard.onPageFinished(driver.page, remote)
        driver.guard.onPageFinished(driver.page, null)
        driver.guard.onPageFinished(driver.page, launcher)
        assertEquals(listOf("finished $remote", "finished null", "finished $launcher", "clear"), driver.calls)
    }

    @Test
    fun aPageStartReachesWry() {
        val driver = Driver()
        driver.guard.onPageStarted(driver.page, remote, null)
        assertEquals(listOf("started $remote"), driver.calls)
    }

    @Test
    fun loadSequenceIncrementsOnPageStartedAndFlowsToCallbacks() {
        val driver = Driver(recordCallbacks = true, provideRequestUrl = true)
        driver.guard.onPageStarted(driver.page, launcher, null)
        driver.guard.onPageCommitVisible(driver.page, launcher)
        driver.guard.onPageFinished(driver.page, launcher)
        driver.guard.onPageStarted(driver.page, remote, null)
        driver.guard.recordMainFrameError(remote, WebViewClient.ERROR_TIMEOUT) {
            driver.calls += "wry-error"
        }
        assertEquals(
            listOf(
                "cb:started 1 $launcher",
                "started $launcher",
                "commit $launcher",
                "cb:commit 1 $launcher",
                "cb:finished 1 $launcher",
                "finished $launcher",
                "clear",
                "cb:started 2 $remote",
                "started $remote",
                "wry-error",
                "cb:error 2 $remote ${WebViewClient.ERROR_TIMEOUT} false",
            ),
            driver.calls,
        )
    }

    @Test
    fun onFinishedRunsBeforeWryDelegateOnPageFinished() {
        val driver = Driver(recordCallbacks = true)
        driver.guard.onPageStarted(driver.page, remote, null)
        driver.guard.onPageFinished(driver.page, remote)
        val callbackIdx = driver.calls.indexOf("cb:finished 1 $remote")
        val delegateIdx = driver.calls.indexOf("finished $remote")
        assertTrue("onFinished callback must fire", callbackIdx >= 0)
        assertTrue("delegate onPageFinished must fire", delegateIdx > callbackIdx)
    }

    @Test
    fun errorConnectRetryTracksPendingRedirectAndRetiresErroredAttempt() {
        val driver = Driver(recordCallbacks = true, provideRequestUrl = true)
        // Initial allowed request sets lastInterceptedUrl to launcher.
        driver.load(launcher, main = true)
        driver.guard.onPageStarted(driver.page, remote, null)
        // ERROR_CONNECT for remote != launcher mirrors wry's retry path.
        driver.guard.recordMainFrameError(remote, WebViewClient.ERROR_CONNECT) {
            driver.calls += "wry-error-1"
        }
        assertTrue(
            driver.calls.contains("cb:error 1 $remote ${WebViewClient.ERROR_CONNECT} true"),
        )
        assertTrue(driver.guard.hasPendingUrlRedirect())
        // A disallowed main-frame request answered with 204 never reaches wry
        // and must not clear pendingUrlRedirect or update lastInterceptedUrl.
        driver.load(wryPage, main = true)
        assertTrue(driver.guard.hasPendingUrlRedirect())
        // First request passed to wry after retrying clears pendingUrlRedirect
        // without updating lastInterceptedUrl (still launcher).
        driver.load(launcher, main = false)
        assertFalse(driver.guard.hasPendingUrlRedirect())
        // A second ERROR_CONNECT before remote is intercepted still reports retrying.
        driver.guard.recordMainFrameError(remote, WebViewClient.ERROR_CONNECT) {
            driver.calls += "wry-error-2"
        }
        assertEquals(
            2,
            driver.calls.count { it == "cb:error 1 $remote ${WebViewClient.ERROR_CONNECT} true" },
        )
        // Consuming pendingUrlRedirect then intercepting remote updates lastInterceptedUrl.
        driver.load(launcher, main = false)
        driver.load(launcher, main = true)
        driver.load(remote, main = false)
        // The errored attempt is retired immediately, so synthetic error-page
        // commit/finish callbacks for seq 1 are suppressed.
        driver.guard.onPageCommitVisible(driver.page, remote)
        driver.guard.onPageFinished(driver.page, remote)
        assertFalse(driver.calls.any { it.startsWith("cb:commit ") })
        assertFalse(driver.calls.any { it.startsWith("cb:finished ") })
        // Once lastInterceptedUrl equals remote, ERROR_CONNECT on a new attempt
        // is no longer retrying.
        driver.guard.onPageStarted(driver.page, remote, null)
        driver.guard.recordMainFrameError(remote, WebViewClient.ERROR_CONNECT) {
            driver.calls += "wry-error-3"
        }
        assertTrue(
            driver.calls.contains("cb:error 2 $remote ${WebViewClient.ERROR_CONNECT} false"),
        )
    }

    @Test
    fun nonRetryingErrorSuppressesSyntheticErrorPageCommitAndFinishUntilNextStart() {
        val driver = Driver(recordCallbacks = true, provideRequestUrl = true)
        driver.guard.onPageStarted(driver.page, remote, null)
        driver.guard.recordMainFrameError(remote, WebViewClient.ERROR_HOST_LOOKUP) {
            driver.calls += "wry-error"
        }
        driver.calls.clear()
        // Chromium's synthetic error page fires commit/finish for the errored URL.
        driver.guard.onPageCommitVisible(driver.page, remote)
        driver.guard.onPageFinished(driver.page, remote)
        assertEquals(listOf("commit $remote", "finished $remote"), driver.calls)
        // The next real navigation clears lastErroredUrl.
        driver.calls.clear()
        driver.guard.onPageStarted(driver.page, remote, null)
        driver.guard.onPageCommitVisible(driver.page, remote)
        driver.guard.onPageFinished(driver.page, remote)
        assertTrue(driver.calls.contains("cb:commit 2 $remote"))
        assertTrue(driver.calls.contains("cb:finished 2 $remote"))
    }

    @Test
    fun lateFinishedForOutgoingPageKeepsOriginalLoadSeq() {
        val driver = Driver(recordCallbacks = true, provideRequestUrl = true)
        driver.guard.onPageStarted(driver.page, remote, null)
        driver.guard.onPageCommitVisible(driver.page, remote)
        driver.guard.onPageStarted(driver.page, launcher, null)
        driver.guard.onPageFinished(driver.page, remote)
        driver.guard.onPageCommitVisible(driver.page, launcher)
        driver.guard.onPageFinished(driver.page, launcher)
        assertTrue(driver.calls.contains("cb:finished 1 $remote"))
        assertFalse(driver.calls.contains("cb:finished 2 $remote"))
        assertTrue(driver.calls.contains("cb:commit 2 $launcher"))
        assertTrue(driver.calls.contains("cb:finished 2 $launcher"))
    }

    @Test
    fun repeatedLauncherRetryAfterFailureIgnoresStaleSyntheticFinish() {
        val driver = Driver(recordCallbacks = true, provideRequestUrl = true)
        driver.guard.onPageStarted(driver.page, remote, null)
        driver.guard.onPageCommitVisible(driver.page, remote)
        driver.guard.onPageStarted(driver.page, launcher, null)
        driver.guard.recordMainFrameError(launcher, WebViewClient.ERROR_HOST_LOOKUP) {
            driver.calls += "wry-error"
        }
        driver.guard.onPageStarted(driver.page, launcher, null)
        // Delayed synthetic finish for failed seq 2 must not claim retry seq 3.
        driver.guard.onPageFinished(driver.page, launcher)
        assertFalse(driver.calls.contains("cb:finished 3 $launcher"))
        assertFalse(driver.calls.contains("cb:commit 3 $launcher"))

        // With unique dispatch markers, the failed load's synthetic finish is
        // suppressed while the retry's commit and finish correlate cleanly.
        val marked1 = "$launcher?t=tok&chan_dispatch=10"
        val marked2 = "$launcher?t=tok&chan_dispatch=11"
        driver.calls.clear()
        driver.guard.onPageStarted(driver.page, marked1, null)
        driver.guard.recordMainFrameError(marked1, WebViewClient.ERROR_HOST_LOOKUP)
        driver.guard.onPageStarted(driver.page, marked2, null)
        driver.guard.onPageFinished(driver.page, marked1)
        assertFalse(driver.calls.any { it.startsWith("cb:finished ") })
        driver.guard.onPageCommitVisible(driver.page, marked2)
        driver.guard.onPageFinished(driver.page, marked2)
        assertTrue(driver.calls.contains("cb:commit 5 $marked2"))
        assertTrue(driver.calls.contains("cb:finished 5 $marked2"))
    }

    @Test
    fun returningToRepeatedLauncherUrlAfterRemoteIgnoresAmbiguousStaleFinish() {
        val driver = Driver(recordCallbacks = true, provideRequestUrl = true)
        driver.guard.onPageStarted(driver.page, launcher, null)
        driver.guard.onPageCommitVisible(driver.page, launcher)
        driver.guard.onPageStarted(driver.page, remote, null)
        driver.guard.onPageCommitVisible(driver.page, remote)
        driver.guard.onPageStarted(driver.page, launcher, null)
        // Delayed finish from unfinished initial launcher load seq 1 must not
        // relabel onto returning launcher load seq 3.
        driver.guard.onPageFinished(driver.page, launcher)
        assertFalse(driver.calls.contains("cb:finished 3 $launcher"))
        // Genuine commit visible for seq 3 is unambiguous because seq 1 already committed.
        driver.guard.onPageCommitVisible(driver.page, launcher)
        assertTrue(driver.calls.contains("cb:commit 3 $launcher"))
    }

    @Test
    fun strippedTokenQueryLateFinishStillMapsBackToOriginalRemoteSeq() {
        val driver = Driver(recordCallbacks = true, provideRequestUrl = true)
        val remoteWithToken = "https://devserver.example/notes?w=w1&t=tok-secret"
        val remoteStripped = "https://devserver.example/notes?w=w1"
        val computers = "$launcher?t=launcher-tok&chan_dispatch=2"

        driver.guard.onPageStarted(driver.page, remoteWithToken, null)
        driver.guard.onPageCommitVisible(driver.page, remoteStripped)
        driver.guard.onPageStarted(driver.page, computers, null)
        // Workspace SPA stripped ?t= via history.replaceState before Finish(A).
        driver.guard.onPageFinished(driver.page, remoteStripped)
        driver.guard.onPageCommitVisible(driver.page, computers)

        assertTrue(driver.calls.contains("cb:commit 1 $remoteStripped"))
        assertTrue(driver.calls.contains("cb:finished 1 $remoteStripped"))
        assertFalse(driver.calls.contains("cb:finished 2 $remoteStripped"))
        assertTrue(driver.calls.contains("cb:commit 2 $computers"))
    }

    @Test
    fun unknownUrlCompletionIsIgnoredWithoutFallingBackToCurrentStartedSeq() {
        val driver = Driver(recordCallbacks = true, provideRequestUrl = true)
        driver.guard.onPageStarted(driver.page, launcher, null)
        driver.guard.onPageCommitVisible(driver.page, "https://unrelated.example/page")
        driver.guard.onPageFinished(driver.page, "https://unrelated.example/page")
        assertFalse(driver.calls.any { it.startsWith("cb:commit ") })
        assertFalse(driver.calls.any { it.startsWith("cb:finished ") })
    }

    @Test
    fun errorConnectSetsPendingUrlRedirectAfterForwardingToWry() {
        val driver = Driver(recordCallbacks = true, provideRequestUrl = true, allowRemote = true)
        driver.load(launcher, main = true)
        driver.guard.onPageStarted(driver.page, remote, null)
        driver.guard.recordMainFrameError(remote, WebViewClient.ERROR_CONNECT) {
            driver.load(remote, main = true)
        }
        assertTrue(driver.guard.hasPendingUrlRedirect())
        // Consuming pendingUrlRedirect on the next request leaves lastInterceptedUrl
        // on remote rather than overwriting it with launcher.
        driver.load(launcher, main = true)
        assertFalse(driver.guard.hasPendingUrlRedirect())
        driver.guard.onPageStarted(driver.page, launcher, null)
        driver.guard.recordMainFrameError(launcher, WebViewClient.ERROR_CONNECT)
        assertTrue(
            driver.calls.contains("cb:error 2 $launcher ${WebViewClient.ERROR_CONNECT} true"),
        )
    }

    @Test
    fun errorConnectFinishBeforeRetryStartSuppressesSyntheticAndIdenticalMarkerCompletions() {
        val driver = Driver(recordCallbacks = true, provideRequestUrl = true)
        val marked1 = "$launcher?t=tok&chan_dispatch=10"
        val marked2 = "$launcher?t=tok&chan_dispatch=11"

        // Order 1: start -> ERROR_CONNECT (retrying) -> synthetic finish -> retry start.
        driver.guard.onPageStarted(driver.page, marked1, null)
        driver.guard.recordMainFrameError(marked1, WebViewClient.ERROR_CONNECT) {
            driver.calls += "wry-retry"
        }
        assertTrue(
            driver.calls.contains("cb:error 1 $marked1 ${WebViewClient.ERROR_CONNECT} true"),
        )
        driver.guard.onPageFinished(driver.page, marked1)
        assertFalse(
            "synthetic finish of errored attempt must never emit cb:finished",
            driver.calls.any { it.startsWith("cb:finished ") },
        )

        // Wry retries the identical marked URL: fail closed until a fresh dispatch.
        driver.guard.onPageStarted(driver.page, marked1, null)
        driver.guard.onPageCommitVisible(driver.page, marked1)
        driver.guard.onPageFinished(driver.page, marked1)
        assertFalse(
            "identical-marker retry must not emit cb:commit",
            driver.calls.any { it.startsWith("cb:commit ") },
        )
        assertFalse(
            "identical-marker retry must not emit cb:finished",
            driver.calls.any { it.startsWith("cb:finished ") },
        )

        // A fresh dispatch with a new chan_dispatch id proves completion cleanly.
        driver.guard.onPageStarted(driver.page, marked2, null)
        driver.guard.onPageCommitVisible(driver.page, marked2)
        driver.guard.onPageFinished(driver.page, marked2)
        assertTrue(driver.calls.contains("cb:commit 3 $marked2"))
        assertTrue(driver.calls.contains("cb:finished 3 $marked2"))
    }

    @Test
    fun errorConnectRetryStartBeforeFinishFailsClosedUntilFreshDispatch() {
        val driver = Driver(recordCallbacks = true, provideRequestUrl = true)
        val marked1 = "$launcher?t=tok&chan_dispatch=20"
        val marked2 = "$launcher?t=tok&chan_dispatch=21"

        // Order 2: start -> ERROR_CONNECT (retrying) -> retry start -> finish/commit/finish.
        driver.guard.onPageStarted(driver.page, marked1, null)
        driver.guard.recordMainFrameError(marked1, WebViewClient.ERROR_CONNECT) {
            driver.calls += "wry-retry"
        }
        assertTrue(
            driver.calls.contains("cb:error 1 $marked1 ${WebViewClient.ERROR_CONNECT} true"),
        )
        driver.guard.onPageStarted(driver.page, marked1, null)
        driver.guard.onPageFinished(driver.page, marked1)
        driver.guard.onPageCommitVisible(driver.page, marked1)
        driver.guard.onPageFinished(driver.page, marked1)
        assertFalse(
            "ambiguous identical-marker retry must not emit cb:commit",
            driver.calls.any { it.startsWith("cb:commit ") },
        )
        assertFalse(
            "ambiguous identical-marker retry must not emit cb:finished",
            driver.calls.any { it.startsWith("cb:finished ") },
        )

        // A terminal error for the retried URL still reports the latest matching seq.
        driver.guard.recordMainFrameError(marked1, WebViewClient.ERROR_HOST_LOOKUP)
        assertTrue(
            driver.calls.contains("cb:error 2 $marked1 ${WebViewClient.ERROR_HOST_LOOKUP} false"),
        )

        // A fresh dispatch with a new chan_dispatch id proves completion cleanly.
        driver.guard.onPageStarted(driver.page, marked2, null)
        driver.guard.onPageCommitVisible(driver.page, marked2)
        driver.guard.onPageFinished(driver.page, marked2)
        assertTrue(driver.calls.contains("cb:commit 3 $marked2"))
        assertTrue(driver.calls.contains("cb:finished 3 $marked2"))
    }

    @Test
    fun unrelatedOrNullUrlErrorDoesNotTaintActiveLoadSequence() {
        val driver = Driver(recordCallbacks = true, provideRequestUrl = true)
        val marked = "$launcher?t=tok&chan_dispatch=30"

        driver.guard.onPageStarted(driver.page, marked, null)
        driver.guard.recordMainFrameError("https://unrelated.example/fail", WebViewClient.ERROR_TIMEOUT)
        driver.guard.recordMainFrameError(null, WebViewClient.ERROR_CONNECT)
        assertFalse(
            "unknown or null URL error must not emit cb:error for an unrelated load",
            driver.calls.any { it.startsWith("cb:error ") },
        )

        driver.guard.onPageCommitVisible(driver.page, marked)
        driver.guard.onPageFinished(driver.page, marked)
        assertTrue(driver.calls.contains("cb:commit 1 $marked"))
        assertTrue(driver.calls.contains("cb:finished 1 $marked"))
    }

    @Test
    fun unmarkedErrorConnectRetrySuppressesSyntheticFinishAndAmbiguousRetry() {
        // Order 1 on unmarked URL: synthetic finish before retry start is suppressed,
        // and once the errored attempt finished, a subsequent fresh load succeeds.
        val order1 = Driver(recordCallbacks = true, provideRequestUrl = true)
        order1.guard.onPageStarted(order1.page, remote, null)
        order1.guard.recordMainFrameError(remote, WebViewClient.ERROR_CONNECT)
        order1.guard.onPageFinished(order1.page, remote)
        assertFalse(order1.calls.any { it.startsWith("cb:finished ") })
        order1.guard.onPageStarted(order1.page, remote, null)
        order1.guard.onPageCommitVisible(order1.page, remote)
        order1.guard.onPageFinished(order1.page, remote)
        assertTrue(order1.calls.contains("cb:commit 2 $remote"))
        assertTrue(order1.calls.contains("cb:finished 2 $remote"))

        // Order 2 on unmarked URL: retry start before failed attempt finishes is ambiguous
        // and suppresses completion callbacks.
        val order2 = Driver(recordCallbacks = true, provideRequestUrl = true)
        order2.guard.onPageStarted(order2.page, remote, null)
        order2.guard.recordMainFrameError(remote, WebViewClient.ERROR_CONNECT)
        order2.guard.onPageStarted(order2.page, remote, null)
        order2.guard.onPageFinished(order2.page, remote)
        order2.guard.onPageCommitVisible(order2.page, remote)
        order2.guard.onPageFinished(order2.page, remote)
        assertFalse(order2.calls.any { it.startsWith("cb:commit ") })
        assertFalse(order2.calls.any { it.startsWith("cb:finished ") })
    }

    @Test
    fun unmarkedLateErrorCannotFailTheNewestSameUrlStart() {
        val driver = Driver(recordCallbacks = true, provideRequestUrl = true)
        driver.guard.onPageStarted(driver.page, remote, null)
        driver.guard.onPageStarted(driver.page, remote, null)
        driver.guard.recordMainFrameError(remote, WebViewClient.ERROR_HOST_LOOKUP) {
            driver.calls += "wry-error"
        }
        assertTrue(driver.calls.contains("wry-error"))
        assertFalse(
            "ambiguous unmarked error was assigned to a live attempt",
            driver.calls.any { it.startsWith("cb:error ") },
        )
        driver.guard.onPageFinished(driver.page, remote)
        assertFalse(driver.calls.any { it.startsWith("cb:finished ") })
    }

    private fun response() = WebResourceResponse("text/html", "utf-8", ByteArrayInputStream(ByteArray(0)))

    private class Request(val target: String, private val main: Boolean) : WebResourceRequest {
        // The guard asks its predicate; only the bridge reads the Uri.
        override fun getUrl(): Uri = throw UnsupportedOperationException()
        override fun isForMainFrame() = main
        override fun isRedirect() = false
        override fun hasGesture() = false
        override fun getMethod() = "GET"
        override fun getRequestHeaders(): Map<String, String> = emptyMap()
    }

    private class Driver(
        overrides: Boolean = false,
        served: WebResourceResponse? = null,
        recordCallbacks: Boolean = false,
        provideRequestUrl: Boolean = false,
        allowRemote: Boolean = false,
    ) {
        val calls = mutableListOf<String>()
        val asked = mutableListOf<String>()
        val page = Page(calls)
        private val wry = Wry(calls, overrides, served)
        val guard = if (recordCallbacks || provideRequestUrl || allowRemote) {
            NavigationGuard(
                wry,
                allowed = { request ->
                    val target = (request as Request).target
                    asked += target
                    target.startsWith("http://127.0.0.1:4000/") ||
                        (allowRemote && target.startsWith("https://devserver.example/"))
                },
                home = { it == "http://127.0.0.1:4000/" },
                onStarted = { seq, url -> if (recordCallbacks) calls += "cb:started $seq $url" },
                onCommitVisible = { seq, url -> if (recordCallbacks) calls += "cb:commit $seq $url" },
                onFinished = { seq, url -> if (recordCallbacks) calls += "cb:finished $seq $url" },
                onMainFrameError = { seq, url, code, retrying ->
                    if (recordCallbacks) calls += "cb:error $seq $url $code $retrying"
                },
                requestUrl = if (provideRequestUrl) {
                    { request -> (request as Request).target }
                } else {
                    { request -> runCatching { request.url?.toString() }.getOrNull() }
                },
            )
        } else {
            NavigationGuard(
                wry,
                allowed = { request ->
                    val target = (request as Request).target
                    asked += target
                    target.startsWith("http://127.0.0.1:4000/")
                },
                home = { it == "http://127.0.0.1:4000/" },
            )
        }

        fun navigate(target: String, main: Boolean) = guard.shouldOverrideUrlLoading(page, Request(target, main))

        fun load(target: String, main: Boolean) = guard.shouldInterceptRequest(page, Request(target, main))
    }

    // The stub WebView takes no null context; nothing here reads it.
    private class Page(private val calls: MutableList<String>) : WebView(ContextWrapper(null)) {
        override fun clearHistory() {
            calls += "clear"
        }
    }

    private class Wry(
        private val calls: MutableList<String>,
        private val overrides: Boolean,
        private val served: WebResourceResponse?,
    ) : WebViewClient() {
        override fun shouldOverrideUrlLoading(view: WebView, request: WebResourceRequest): Boolean {
            calls += "override ${(request as Request).target}"
            return overrides
        }

        override fun shouldInterceptRequest(view: WebView, request: WebResourceRequest): WebResourceResponse? {
            calls += "intercept ${(request as Request).target}"
            return served
        }

        override fun onPageStarted(view: WebView, url: String?, favicon: Bitmap?) {
            calls += "started $url"
        }

        override fun onPageCommitVisible(view: WebView, url: String?) {
            calls += "commit $url"
        }

        override fun onPageFinished(view: WebView, url: String?) {
            calls += "finished $url"
        }
    }
}

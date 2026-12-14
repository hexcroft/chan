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

    private class Driver(overrides: Boolean = false, served: WebResourceResponse? = null) {
        val calls = mutableListOf<String>()
        val asked = mutableListOf<String>()
        val page = Page(calls)
        private val wry = Wry(calls, overrides, served)
        val guard = NavigationGuard(
            wry,
            allowed = { request ->
                val target = (request as Request).target
                asked += target
                target.startsWith("http://127.0.0.1:4000/")
            },
            home = { it == "http://127.0.0.1:4000/" },
        )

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

        override fun onPageFinished(view: WebView, url: String?) {
            calls += "finished $url"
        }
    }
}

package app.chan.android

import android.content.ContextWrapper
import android.webkit.RecordingAuthHandler
import android.webkit.WebView
import android.webkit.WebViewClient
import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Test

class ProxyProbeTest {
    private val page = WebView(ContextWrapper(null))
    private val url = "http://localhost:4123/.well-known/chan-proxy-start/nonce"

    @Test
    fun contentViewsCancelEvenAChallengeMatchingTheProxy() {
        val main = NavigationGuard(WebViewClient(), { true }, { false })
        for (client in listOf(main, TunnelView.client(4123))) {
            val handler = RecordingAuthHandler()
            client.onReceivedHttpAuthRequest(page, handler, "127.0.0.1", "chan-proxy")
            client.onReceivedHttpAuthRequest(page, handler, "origin.example", "other")
            assertEquals(2, handler.cancellations)
            assertTrue(handler.answers.isEmpty())
        }
    }

    @Test
    fun onlyTheFirstChallengeForTheLivePrimerMayAskNative() {
        val requests = mutableListOf<String>()
        val completions = mutableListOf<Boolean>()
        val client = ProxyProbeClient(url, true, { it === page }, {
            requests += it
            "test"
        }, { completions += it })
        val handler = RecordingAuthHandler()
        client.onReceivedHttpAuthRequest(page, handler, "127.0.0.1", "chan-proxy")
        assertEquals(listOf("chan" to "test"), handler.answers)
        assertTrue(completions.isEmpty())
        client.onReceivedHttpAuthRequest(page, handler, "127.0.0.1", "chan-proxy")
        assertEquals(listOf(url), requests)
        assertEquals(1, handler.answers.size)
        assertEquals(1, handler.cancellations)
        assertEquals(listOf(false), completions)
    }

    @Test
    fun aCacheCheckOrMismatchedChallengeNeverRequestsAPassword() {
        fun denied(prime: Boolean = true, active: Boolean = true, host: String = "127.0.0.1", realm: String = "chan-proxy") {
            val handler = RecordingAuthHandler()
            val client = ProxyProbeClient(url, prime, { active }, { error("asked native") }, { })
            client.onReceivedHttpAuthRequest(page, handler, host, realm)
            client.onReceivedHttpAuthRequest(page, handler, "127.0.0.1", "chan-proxy")
            assertEquals(2, handler.cancellations)
            assertTrue(handler.answers.isEmpty())
        }
        denied(prime = false)
        denied(active = false)
        denied(host = "127.0.0.1:4123")
        denied(host = "localhost")
        denied(realm = "other")
    }

    @Test
    fun aLostOrUnconfirmedAttemptNeverAnswersTheChallenge() {
        for (cancelled in listOf(false, true)) {
            var active = true
            val client = ProxyProbeClient(url, true, { active }, {
                active = !cancelled
                if (cancelled) "test" else null
            }, { })
            val handler = RecordingAuthHandler()
            client.onReceivedHttpAuthRequest(page, handler, "127.0.0.1", "chan-proxy")
            assertEquals(1, handler.cancellations)
            assertTrue(handler.answers.isEmpty())
        }
    }

    @Test
    fun aFinishedLoadAloneCannotConfirmAnUnchallengedPrimer() {
        for (prime in listOf(false, true)) {
            val completions = mutableListOf<Boolean>()
            val client = ProxyProbeClient(url, prime, { true }, { null }, { completions += it })
            client.onPageFinished(page, url)
            assertEquals(listOf(!prime), completions)
        }
    }
}

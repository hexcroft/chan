package app.chan.android

import java.io.IOException
import java.net.InetAddress
import java.net.InetSocketAddress
import java.net.Proxy
import java.net.ServerSocket
import java.util.concurrent.FutureTask
import java.util.concurrent.TimeUnit
import okhttp3.Authenticator
import okhttp3.Protocol
import okhttp3.Request
import okhttp3.Response
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

class DownloadClientTest {
    private val via = InetSocketAddress("127.0.0.1", 4123)
    private val expected = Proxy(Proxy.Type.HTTP, via)
    private val challenge = "Basic realm=\"chan-proxy\""

    @Test
    fun noDownloadWithoutAProvenListener() {
        for (addr in listOf(null, InetSocketAddress("127.0.0.1", 0), InetSocketAddress("127.0.0.2", 4123), via)) {
            assertThrows(IOException::class.java) {
                downloadClient(addr, { -1L }, { _, _ -> error("credential requested") })
            }
        }
    }

    @Test
    fun onlyAnOuterProxyChallengeIsEligible() {
        val first = response()
        val wrong = listOf(
            response("https", "GET"),
            response("http", "CONNECT"),
            response("http", "HEAD"),
            response(code = 401),
            response(challenge = "OkHttp-Preemptive"),
            response(challenge = "Basic realm=\"other\""),
            first.newBuilder().addHeader("Proxy-Authenticate", challenge).build(),
            first.newBuilder().priorResponse(response()).build(),
            first.newBuilder().request(first.request.newBuilder().header("Proxy-Authorization", "answered").build()).build(),
        )
        for (bad in wrong) assertFalse(downloadChallenge(expected, expected, bad))
        assertFalse(downloadChallenge(expected, null, first))
        assertFalse(downloadChallenge(expected, Proxy.NO_PROXY, first))
        assertFalse(downloadChallenge(expected, Proxy(Proxy.Type.HTTP, InetSocketAddress("127.0.0.1", 4124)), first))
        assertTrue(downloadChallenge(expected, expected, first))
        assertTrue(downloadChallenge(expected, expected, response("https", "CONNECT")))
    }

    private fun response(scheme: String = "http", method: String = "GET", code: Int = 407, challenge: String = this.challenge): Response =
        Response.Builder()
            .request(Request.Builder().url("$scheme://download.invalid/path").method(method, null).build())
            .protocol(Protocol.HTTP_1_1)
            .message("Challenge")
            .code(code)
            .header("Proxy-Authenticate", challenge)
            .build()

    @Test
    fun httpAndConnectRetryOnceAfterProofOnTheSameGeneration() {
        exercise("http", true)
        exercise("https", true)
        exercise("http", false)
    }

    // Real OkHttp, including its preemptive CONNECT callback and 407 reconnect.
    // No TLS peer is needed: the fake proxy refuses even the authenticated retry.
    private fun exercise(scheme: String, current: Boolean) {
        ServerSocket(0, 4, InetAddress.getByName("127.0.0.1")).use { server ->
            server.soTimeout = 5_000
            val observed = FutureTask {
                List(if (current) 2 else 1) {
                    server.accept().use { socket ->
                        socket.soTimeout = 5_000
                        val reader = socket.getInputStream().bufferedReader()
                        val lines = generateSequence { reader.readLine() }.takeWhile { it.isNotEmpty() }.toList()
                        socket.getOutputStream().write(
                            ("HTTP/1.1 407 Proxy Authentication Required\r\n" +
                                "Proxy-Authenticate: $challenge\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").toByteArray(),
                        )
                        lines
                    }
                }
            }
            Thread(observed, "download-proxy-test").apply { isDaemon = true }.start()
            val checks = mutableListOf<Pair<Int, Long>>()
            val client = downloadClient(server.localSocketAddress as InetSocketAddress, { port ->
                assertEquals(server.localPort, port)
                8L
            }) { port, generation ->
                checks += port to generation
                if (current) "Basic example" else null
            }
            assertSame(Authenticator.NONE, client.authenticator)
            assertFalse(client.followRedirects)
            assertFalse(client.followSslRedirects)
            val get = Request.Builder().url("$scheme://download.invalid/path").header("Cookie", "a=b").build()
            val call = client.newCall(get)
            call.timeout().timeout(6, TimeUnit.SECONDS)
            if (scheme == "https") {
                assertThrows(IOException::class.java) { call.execute().close() }
            } else {
                call.execute().use { assertEquals(407, it.code) }
            }
            val requests = observed.get(7, TimeUnit.SECONDS)
            assertEquals(listOf(server.localPort to 8L), checks)
            for ((index, headers) in requests.withIndex()) {
                assertTrue(headers.first().startsWith(if (scheme == "https") "CONNECT " else "GET "))
                assertEquals(scheme == "http", headers.contains("Cookie: a=b"))
                val auth = headers.singleOrNull { it.startsWith("Proxy-Authorization:", true) }
                if (index == 0) assertNull(auth) else assertEquals("Proxy-Authorization: Basic example", auth)
            }
        }
    }
}

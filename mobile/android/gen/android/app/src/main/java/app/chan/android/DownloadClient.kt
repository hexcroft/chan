package app.chan.android

import java.io.IOException
import java.net.InetSocketAddress
import java.net.Proxy
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import okhttp3.Authenticator
import okhttp3.ConnectionPool
import okhttp3.OkHttpClient
import okhttp3.Response

// OkHttp also asks before CONNECT and can see a 407 inside a TLS tunnel.
// Neither is a challenge from our loopback listener.
internal fun downloadChallenge(proxy: Proxy, routeProxy: Proxy?, response: Response): Boolean {
    val request = response.request
    val outer = if (request.url.isHttps) "CONNECT" else "GET"
    return routeProxy == proxy && response.code == 407 && request.method == outer &&
        response.priorResponse == null && request.header("Proxy-Authorization") == null &&
        response.headers("Proxy-Authenticate").singleOrNull() == "Basic realm=\"chan-proxy\""
}

/** One download, through the same listener before and after a proxy challenge. */
internal fun downloadClient(
    via: InetSocketAddress?,
    prove: (Int) -> Long,
    authorize: (Int, Long) -> String?,
): OkHttpClient {
    if (via?.address?.hostAddress != "127.0.0.1" || via.port == 0) throw IOException("No download proxy")
    val generation = prove(via.port)
    if (generation < 0) throw IOException("Download proxy unavailable")
    val proxy = Proxy(Proxy.Type.HTTP, via)
    val answered = AtomicBoolean(false)
    return OkHttpClient.Builder()
        .proxy(proxy)
        .connectionPool(ConnectionPool(0, 1, TimeUnit.SECONDS))
        .connectTimeout(30, TimeUnit.SECONDS)
        .readTimeout(60, TimeUnit.SECONDS)
        .followRedirects(false)
        .followSslRedirects(false)
        .retryOnConnectionFailure(false)
        .authenticator(Authenticator.NONE)
        .proxyAuthenticator { route, response ->
            if (!downloadChallenge(proxy, route?.proxy, response)) return@proxyAuthenticator null
            if (!answered.compareAndSet(false, true)) return@proxyAuthenticator null
            val value = authorize(via.port, generation) ?: return@proxyAuthenticator null
            response.request.newBuilder().header("Proxy-Authorization", value).build()
        }
        .build()
}

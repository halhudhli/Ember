package app.ember.bench

import okhttp3.ConnectionPool
import okhttp3.Dispatcher
import okhttp3.Dns
import okhttp3.MediaType.Companion.toMediaType
import okhttp3.OkHttpClient
import okhttp3.Protocol
import okhttp3.Request
import okhttp3.RequestBody.Companion.toRequestBody
import org.json.JSONObject
import java.net.InetAddress
import java.util.concurrent.ConcurrentHashMap
import java.util.concurrent.TimeUnit

/**
 * Thin network shim: OkHttp (HTTP/2 multiplexing, connection pool,
 * TLS session reuse) for catalog/poster/source JSON + images.
 * Rust keeps all logic; this only moves bytes. URLs may carry
 * configured-addon secrets: never logged, never disk-cached.
 *
 * Envelope returned to Rust: [status:2 BE][retry-after-secs:4 BE][body]
 * or null on transport failure.
 */
object Net {
    private class CachingDns : Dns {
        private val cache = ConcurrentHashMap<String, Pair<Long, List<InetAddress>>>()
        override fun lookup(hostname: String): List<InetAddress> {
            val now = System.currentTimeMillis()
            cache[hostname]?.let { (at, addrs) ->
                if (now - at < 60_000) return addrs
            }
            val addrs = Dns.SYSTEM.lookup(hostname)
            cache[hostname] = now to addrs
            return addrs
        }
    }

    private val client: OkHttpClient by lazy {
        val dispatcher = Dispatcher().apply {
            maxRequests = 128
            maxRequestsPerHost = 16
        }
        OkHttpClient.Builder()
            .dispatcher(dispatcher)
            .connectionPool(ConnectionPool(32, 5, TimeUnit.MINUTES))
            .protocols(listOf(Protocol.HTTP_2, Protocol.HTTP_1_1))
            .dns(CachingDns())
            .connectTimeout(5, TimeUnit.SECONDS)
            .readTimeout(20, TimeUnit.SECONDS)
            .writeTimeout(10, TimeUnit.SECONDS)
            .retryOnConnectionFailure(true)
            .build()
    }

    /** Warm DNS+TCP+TLS for hosts (hostnames only, no paths/secrets). */
    @JvmStatic
    fun preconnect(hostsJson: String) {
        try {
            val arr = org.json.JSONArray(hostsJson)
            for (i in 0 until arr.length()) {
                val host = arr.optString(i)
                if (host.isBlank()) continue
                val req = Request.Builder().url("https://$host/").head().build()
                client.newCall(req).enqueue(object : okhttp3.Callback {
                    override fun onFailure(call: okhttp3.Call, e: java.io.IOException) {}
                    override fun onResponse(call: okhttp3.Call, response: okhttp3.Response) {
                        response.close()
                    }
                })
            }
        } catch (_: Exception) {
        }
    }

    @JvmStatic
    fun httpRequest(
        method: String,
        url: String,
        headersJson: String,
        body: ByteArray?,
        timeoutMs: Long,
        cap: Long,
    ): ByteArray? {
        return try {
            val builder = Request.Builder().url(url)
            try {
                val headers = JSONObject(headersJson)
                val keys = headers.keys()
                while (keys.hasNext()) {
                    val k = keys.next()
                    builder.header(k, headers.optString(k))
                }
            } catch (_: Exception) {
            }
            if (method.equals("POST", ignoreCase = true)) {
                val media = "application/json".toMediaType()
                builder.post((body ?: ByteArray(0)).toRequestBody(media))
            } else {
                builder.get()
            }
            val callClient = if (timeoutMs in 1..60_000) {
                client.newBuilder()
                    .callTimeout(timeoutMs, TimeUnit.MILLISECONDS)
                    .build()
            } else {
                client
            }
            callClient.newCall(builder.build()).execute().use { resp ->
                val retryAfter = resp.header("Retry-After")?.trim()?.toLongOrNull() ?: 0L
                val bytes = resp.body?.byteStream()?.use { input ->
                    val out = java.io.ByteArrayOutputStream()
                    val buf = ByteArray(32 * 1024)
                    var total = 0L
                    while (true) {
                        val n = input.read(buf)
                        if (n < 0) break
                        total += n
                        if (total > cap) return byteArrayOf(2, 87, 0, 0, 0, 0) // 599 too-large
                        out.write(buf, 0, n)
                    }
                    out.toByteArray()
                } ?: ByteArray(0)
                val status = resp.code
                val envelope = ByteArray(6 + bytes.size)
                envelope[0] = (status shr 8).toByte()
                envelope[1] = status.toByte()
                envelope[2] = (retryAfter shr 24).toByte()
                envelope[3] = (retryAfter shr 16).toByte()
                envelope[4] = (retryAfter shr 8).toByte()
                envelope[5] = retryAfter.toByte()
                bytes.copyInto(envelope, 6)
                envelope
            }
        } catch (_: Exception) {
            null
        }
    }
}

package com.streamtube.app.data.voiceover

import android.content.Context
import android.util.Log
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import org.chromium.net.CronetEngine
import org.chromium.net.UrlRequest
import org.chromium.net.UrlResponseInfo
import java.io.ByteArrayOutputStream
import java.nio.ByteBuffer
import java.util.concurrent.Executors

/**
 * Chrome's own network stack (embedded Cronet) for the caption fetch: YouTube
 * rate-limits requests by the client's TLS fingerprint, and OkHttp's
 * handshake reads as a bot no matter the user agent — yt-dlp solves the same
 * 429s with curl's impersonation, this is the Android equivalent. Captions
 * are small and rare, so one engine and one request at a time is enough.
 */
object CronetFetcher {
    private const val TAG = "VoiceOver"
    private val executor = Executors.newSingleThreadExecutor { r -> Thread(r, "cronet-vo").apply { isDaemon = true } }

    @Volatile
    private var engine: CronetEngine? = null

    /** Returns (httpStatusCode, bodyBytes). */
    suspend fun get(url: String, headers: Map<String, String>): Pair<Int, ByteArray> = withContext(Dispatchers.IO) {
        val e = engine ?: synchronized(this@CronetFetcher) {
            engine ?: CronetEngine.Builder(cachedContext)
                .enableHttp2(true)
                .enableBrotli(true)
                .build()
                .also { engine = it }
        }
        val done = CompletableDeferred<Pair<Int, ByteArray>>()
        val buf = ByteBuffer.allocateDirect(64 * 1024)
        val sink = ByteArrayOutputStream()
        val builder = e.newUrlRequestBuilder(url, object : UrlRequest.Callback() {
            override fun onRedirectReceived(request: UrlRequest, info: UrlResponseInfo, newLocation: String) {
                request.followRedirect()
            }

            override fun onResponseStarted(request: UrlRequest, info: UrlResponseInfo) {
                request.read(buf)
            }

            override fun onReadCompleted(request: UrlRequest, info: UrlResponseInfo, byteBuffer: ByteBuffer) {
                byteBuffer.flip()
                val chunk = ByteArray(byteBuffer.remaining())
                byteBuffer.get(chunk)
                sink.write(chunk)
                byteBuffer.clear()
                request.read(byteBuffer)
            }

            override fun onSucceeded(request: UrlRequest, info: UrlResponseInfo) {
                done.complete(info.httpStatusCode to sink.toByteArray())
            }

            override fun onFailed(request: UrlRequest, info: UrlResponseInfo?, error: org.chromium.net.CronetException) {
                done.completeExceptionally(error)
            }

            override fun onCanceled(request: UrlRequest, info: UrlResponseInfo?) {
                done.completeExceptionally(java.io.IOException("captions request cancelled"))
            }
        }, executor)
        builder.setHttpMethod("GET")
        for ((k, v) in headers) builder.addHeader(k, v)
        builder.build().start()
        done.await()
    }

    private var cachedContext: Context? = null

    fun init(context: Context) {
        cachedContext = context.applicationContext
    }

    fun shutdown() {
        engine?.shutdown()
        engine = null
    }
}

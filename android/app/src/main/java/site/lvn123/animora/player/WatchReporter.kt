package site.lvn123.animora.player

import java.io.IOException
import java.net.HttpURLConnection
import java.net.URL
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicReference
import org.json.JSONObject
import site.lvn123.animora.bridge.EpisodeRef
import site.lvn123.animora.bridge.FilmRef
import site.lvn123.animora.presence.PresenceSink
import site.lvn123.animora.presence.WatchingState

/**
 * Sends the player's progress and presence to the account API (and the presence sink) on one
 * background thread. Updates that pile up while a request is in flight collapse into the latest.
 *
 * Requests carry the WebView's cookies and the site's `Origin`; without a session cookie the user
 * is a guest and nothing is sent to the server (the sink is still told).
 */
class WatchReporter(
    private val siteOrigin: String,
    private val userAgent: String,
    private val film: FilmRef,
    private val episode: EpisodeRef,
    private val cookies: () -> String?,
    private val sink: () -> PresenceSink,
) {
    private val executor: ExecutorService = Executors.newSingleThreadExecutor { runnable ->
        Thread(runnable, "animora-watch-reporter").apply { isDaemon = true }
    }
    private val latest = AtomicReference<WatchingState?>(null)

    @Volatile
    private var closed = false

    fun report(state: WatchingState) {
        if (closed) return
        if (latest.getAndSet(state) == null) {
            executor.execute {
                val current = latest.getAndSet(null) ?: return@execute
                if (!closed) send(current)
            }
        }
    }

    /** Clears the presence (`DELETE /api/me/presence`) after anything already queued; then stops. */
    fun close() {
        if (closed) return
        closed = true
        executor.execute {
            latest.set(null)
            runCatching { sink().clear() }
            request("DELETE", "/api/me/presence", null)
        }
        executor.shutdown()
    }

    private fun send(state: WatchingState) {
        runCatching { sink().update(state) }
        // Position 0 is the player still starting; it must not overwrite a saved position.
        if (state.positionSec >= 1.0) {
            request("PUT", "/api/me/progress", ReportBodies.progress(film, episode, state.positionSec, state.durationSec))
        }
        request("PUT", "/api/me/presence", ReportBodies.presence(state))
    }

    private fun request(method: String, path: String, body: JSONObject?) {
        val cookie = runCatching { cookies() }.getOrNull()
        if (cookie.isNullOrBlank()) return
        val connection = try {
            URL(siteOrigin + path).openConnection() as HttpURLConnection
        } catch (ignored: IOException) {
            return
        }
        try {
            connection.requestMethod = method
            connection.connectTimeout = TIMEOUT_MS
            connection.readTimeout = TIMEOUT_MS
            connection.instanceFollowRedirects = false
            connection.useCaches = false
            connection.setRequestProperty("Cookie", cookie)
            connection.setRequestProperty("Origin", siteOrigin)
            connection.setRequestProperty("User-Agent", userAgent)
            connection.setRequestProperty("Accept", "application/json")
            if (body != null) {
                val bytes = body.toString().toByteArray(Charsets.UTF_8)
                connection.doOutput = true
                connection.setRequestProperty("Content-Type", "application/json")
                connection.setFixedLengthStreamingMode(bytes.size)
                connection.outputStream.use { it.write(bytes) }
            }
            // 401 is a guest; any other failure is retried by the next tick. Drain to reuse the connection.
            val status = connection.responseCode
            (if (status >= 400) connection.errorStream else connection.inputStream)?.use { it.readBytes() }
        } catch (ignored: IOException) {
            // Offline or the server is unreachable: the next tick tries again.
            connection.disconnect()
        }
    }

    private companion object {
        const val TIMEOUT_MS = 10_000
    }
}

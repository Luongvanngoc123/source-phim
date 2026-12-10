package site.lvn123.animora.media

import android.content.Context
import androidx.annotation.OptIn
import androidx.media3.common.MediaItem
import androidx.media3.common.MimeTypes
import androidx.media3.common.util.UnstableApi
import androidx.media3.datasource.DefaultDataSource
import androidx.media3.datasource.DefaultHttpDataSource
import androidx.media3.exoplayer.hls.HlsMediaSource
import androidx.media3.exoplayer.source.MediaSource
import androidx.media3.exoplayer.source.ProgressiveMediaSource
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors
import java.util.concurrent.ThreadFactory
import java.util.concurrent.atomic.AtomicInteger

/**
 * Builds the player's media sources. Requests go out natively, so there is no CORS and no
 * Origin header: the storage host is asked directly with its player's Referer.
 *
 * Create one per player and [release] it with the player.
 */
@OptIn(UnstableApi::class)
class AnimoraMediaSources(context: Context, userAgent: String) {
    private val appContext = context.applicationContext

    private val partExecutor: ExecutorService = Executors.newFixedThreadPool(PART_THREADS, partThreadFactory())

    /** Site playlists, KKPhim playlists and their segments. */
    private val webHttp = DefaultHttpDataSource.Factory()
        .setUserAgent(userAgent)
        .setConnectTimeoutMs(CONNECT_TIMEOUT_MS)
        .setReadTimeoutMs(READ_TIMEOUT_MS)

    /** The backup server's storage host, which answers only its own player's Referer. */
    private val storageHttp = DefaultHttpDataSource.Factory()
        .setUserAgent(userAgent)
        .setDefaultRequestProperties(mapOf("Referer" to STORAGE_REFERER))
        .setConnectTimeoutMs(CONNECT_TIMEOUT_MS)
        .setReadTimeoutMs(READ_TIMEOUT_MS)

    /**
     * An HLS source. DU playlists carry their AES keys as `data:` URIs, so HTTP goes through a
     * [DefaultDataSource] that reads those too. With [StreamSpec.Hls.adFilter], media playlists
     * lose their ad runs and [onAdsRemoved] hears the removed length once, on a loading thread.
     */
    fun hls(spec: StreamSpec.Hls, onAdsRemoved: (seconds: Double) -> Unit): MediaSource {
        val factory = HlsMediaSource.Factory(DefaultDataSource.Factory(appContext, webHttp))
        if (spec.adFilter) {
            factory.setPlaylistParserFactory(AdFilteringPlaylistParserFactory(onAdsRemoved))
        }
        val item = MediaItem.Builder().setUri(spec.url).setMimeType(MimeTypes.APPLICATION_M3U8).build()
        return factory.createMediaSource(item)
    }

    /** A progressive MP4 source reading [source] straight from the storage host. */
    fun hdx(source: HdxSource): MediaSource = when (source) {
        is HdxWholeFile -> ProgressiveMediaSource.Factory(HdxWholeFileDataSource.Factory(source, storageHttp))
            .createMediaSource(MediaItem.fromUri(source.url))
        is HdxSora -> {
            val store = SoraPartStore(source, storageHttp, partExecutor)
            ProgressiveMediaSource.Factory(SoraDataSource.Factory(store))
                .createMediaSource(MediaItem.fromUri("${source.origin}/sora/${source.size}${source.path}"))
        }
    }

    /** Stop every part fetch; sources built here must not be used afterwards. */
    fun release() {
        partExecutor.shutdownNow()
    }

    private companion object {
        private const val STORAGE_REFERER = "https://abyssplayer.com/"
        private const val CONNECT_TIMEOUT_MS = 10_000
        private const val READ_TIMEOUT_MS = 20_000
        /** The current part plus [SoraPartStore.PREFETCH_AHEAD] ahead, each on its own connection. */
        private const val PART_THREADS = 1 + SoraPartStore.PREFETCH_AHEAD

        fun partThreadFactory(): ThreadFactory {
            val count = AtomicInteger()
            return ThreadFactory { runnable ->
                Thread(runnable, "animora-hdx-part-${count.incrementAndGet()}").apply { isDaemon = true }
            }
        }
    }
}

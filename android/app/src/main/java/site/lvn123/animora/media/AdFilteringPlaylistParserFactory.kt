package site.lvn123.animora.media

import androidx.annotation.OptIn
import androidx.media3.common.util.UnstableApi
import androidx.media3.exoplayer.hls.playlist.DefaultHlsPlaylistParserFactory
import androidx.media3.exoplayer.hls.playlist.HlsMediaPlaylist
import androidx.media3.exoplayer.hls.playlist.HlsMultivariantPlaylist
import androidx.media3.exoplayer.hls.playlist.HlsPlaylist
import androidx.media3.exoplayer.hls.playlist.HlsPlaylistParserFactory
import androidx.media3.exoplayer.upstream.ParsingLoadable
import java.io.ByteArrayInputStream
import java.util.concurrent.atomic.AtomicBoolean

/**
 * Passes every playlist through [AdFilter.stripAdBreaks] before Media3 parses it, as the web
 * player's playlist loader does. Multivariant playlists come through unchanged.
 *
 * [onAdsRemoved] gets the total length of the removed runs, once, on the loading thread.
 */
@OptIn(UnstableApi::class)
internal class AdFilteringPlaylistParserFactory(
    private val onAdsRemoved: (seconds: Double) -> Unit,
) : HlsPlaylistParserFactory {
    private val delegate = DefaultHlsPlaylistParserFactory()
    private val reported = AtomicBoolean(false)

    override fun createPlaylistParser(): ParsingLoadable.Parser<HlsPlaylist> =
        filtering(delegate.createPlaylistParser())

    override fun createPlaylistParser(
        multivariantPlaylist: HlsMultivariantPlaylist,
        previousMediaPlaylist: HlsMediaPlaylist?,
    ): ParsingLoadable.Parser<HlsPlaylist> =
        filtering(delegate.createPlaylistParser(multivariantPlaylist, previousMediaPlaylist))

    private fun filtering(parser: ParsingLoadable.Parser<HlsPlaylist>): ParsingLoadable.Parser<HlsPlaylist> =
        ParsingLoadable.Parser<HlsPlaylist> { uri, inputStream ->
            val result = AdFilter.stripAdBreaks(inputStream.readBytes().toString(Charsets.UTF_8))
            if (result.removed.isNotEmpty() && reported.compareAndSet(false, true)) {
                onAdsRemoved(result.removed.fold(0.0) { total, run -> total + run.duration })
            }
            parser.parse(uri, ByteArrayInputStream(result.playlist.toByteArray(Charsets.UTF_8)))
        }
}

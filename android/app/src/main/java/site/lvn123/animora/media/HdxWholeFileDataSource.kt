package site.lvn123.animora.media

import android.net.Uri
import androidx.annotation.OptIn
import androidx.media3.common.C
import androidx.media3.common.PlaybackException
import androidx.media3.common.util.UnstableApi
import androidx.media3.datasource.BaseDataSource
import androidx.media3.datasource.DataSource
import androidx.media3.datasource.DataSourceException
import androidx.media3.datasource.DataSpec
import androidx.media3.datasource.HttpDataSource
import java.io.IOException
import java.io.InterruptedIOException
import kotlin.math.min

/**
 * Reads an [HdxWholeFile] as one file: each requested range is mapped onto the parts that hold
 * it (`Range` requests through [upstreamFactory], which carries the storage host's Referer), the
 * next part is opened when a read crosses a part's end, and the scrambled head is undone.
 */
@OptIn(UnstableApi::class)
class HdxWholeFileDataSource(
    private val source: HdxWholeFile,
    private val upstreamFactory: DataSource.Factory,
) : BaseDataSource(/* isNetwork= */ true) {

    class Factory(
        private val source: HdxWholeFile,
        private val upstreamFactory: DataSource.Factory,
    ) : DataSource.Factory {
        override fun createDataSource(): DataSource = HdxWholeFileDataSource(source, upstreamFactory)
    }

    private var dataSpec: DataSpec? = null
    private var opened = false
    private var upstream: DataSource? = null
    /** File offset of the next byte handed out. */
    private var position = 0L
    private var bytesRemaining = 0L
    /** Last file byte, inclusive, the open upstream request answers. */
    private var spanEnd = -1L
    private var bytesSinceUpstreamOpen = 0L
    /** Whether the head is scrambled; null until known. */
    private var scrambled: Boolean? = null
    /** The first bytes of the file, read to decide [scrambled], still to be handed out. */
    private var pending: ByteArray? = null
    private var pendingOffset = 0

    override fun open(dataSpec: DataSpec): Long {
        transferInitializing(dataSpec)
        if (dataSpec.position > source.size) {
            throw DataSourceException(PlaybackException.ERROR_CODE_IO_READ_POSITION_OUT_OF_RANGE)
        }
        this.dataSpec = dataSpec
        position = dataSpec.position
        val available = source.size - position
        bytesRemaining = if (dataSpec.length == C.LENGTH_UNSET.toLong()) available else min(dataSpec.length, available)
        if (bytesRemaining > 0) {
            if (position < source.encryptedHead) {
                scrambled = cachedScrambled(source.url)
            }
            openSpan()
            if (position < source.encryptedHead && scrambled == null) {
                decideScrambled()
            }
        }
        opened = true
        transferStarted(dataSpec)
        return bytesRemaining
    }

    override fun read(buffer: ByteArray, offset: Int, length: Int): Int {
        if (length == 0) return 0
        if (bytesRemaining == 0L) return C.RESULT_END_OF_INPUT
        val wanted = min(length.toLong(), bytesRemaining).toInt()
        val read = readUpstream(buffer, offset, wanted)
        if (scrambled == true && position < source.encryptedHead) {
            HdxCrypto.applyHeadKeystream(headKeystream(source), position, buffer, offset, read)
        }
        position += read
        bytesRemaining -= read
        bytesTransferred(read)
        return read
    }

    override fun getUri(): Uri? = dataSpec?.uri

    override fun close() {
        dataSpec = null
        pending = null
        scrambled = null
        try {
            upstream?.close()
        } finally {
            upstream = null
            if (opened) {
                opened = false
                transferEnded()
            }
        }
    }

    /** Read at least one byte of the requested range, moving on to the next part when needed. */
    private fun readUpstream(buffer: ByteArray, offset: Int, length: Int): Int {
        val head = pending
        if (head != null) {
            val count = min(length, head.size - pendingOffset)
            System.arraycopy(head, pendingOffset, buffer, offset, count)
            pendingOffset += count
            if (pendingOffset == head.size) pending = null
            return count
        }
        while (true) {
            val current = upstream ?: throw IOException("The HDX file is not open")
            val toRead = min(length.toLong(), spanEnd - position + 1).toInt()
            val read = if (toRead > 0) current.read(buffer, offset, toRead) else C.RESULT_END_OF_INPUT
            if (read != C.RESULT_END_OF_INPUT) {
                bytesSinceUpstreamOpen += read
                return read
            }
            // The part's answer ended: either its stretch is done, or the host stopped early
            // and the rest of the stretch is asked for again, unless it gave nothing at all.
            if (position <= spanEnd && bytesSinceUpstreamOpen == 0L) {
                throw IOException("The HDX storage host ended a part early")
            }
            closeUpstream()
            openSpan()
        }
    }

    private fun openSpan() {
        val span = WholeFilePlanner.plan(position, position + bytesRemaining - 1, source.size, source.partSize)
        val spec = DataSpec.Builder()
            .setUri(WholeFilePlanner.partUrl(source.url, span.part))
            .setPosition(span.upstreamStart)
            .setLength(span.upstreamEnd - span.upstreamStart + 1)
            .build()
        upstream = openWithRetry(spec)
        spanEnd = span.end
        bytesSinceUpstreamOpen = 0
    }

    private fun closeUpstream() {
        val current = upstream ?: return
        upstream = null
        current.close()
    }

    private fun openWithRetry(spec: DataSpec): DataSource {
        val first = upstreamFactory.createDataSource()
        try {
            first.open(spec)
            return first
        } catch (error: IOException) {
            closeQuietly(first)
            if (!isRetriable(error)) throw error
        }
        val second = upstreamFactory.createDataSource()
        try {
            second.open(spec)
            return second
        } catch (error: IOException) {
            closeQuietly(second)
            throw error
        }
    }

    /**
     * Decide from the file's first 8 bytes whether its head is scrambled. A read from the very
     * start keeps those bytes to hand out; any other read asks for them separately.
     */
    private fun decideScrambled() {
        val probe: ByteArray
        if (position == 0L && spanEnd >= 7) {
            probe = readAtMost(checkNotNull(upstream), 8)
            bytesSinceUpstreamOpen += probe.size
            pending = probe
            pendingOffset = 0
            if (probe.isEmpty()) pending = null
        } else {
            val spec = DataSpec.Builder().setUri(source.url).setPosition(0).setLength(min(8L, source.size)).build()
            val probeSource = openWithRetry(spec)
            try {
                probe = readAtMost(probeSource, 8)
            } finally {
                closeQuietly(probeSource)
            }
        }
        val value = !HdxCrypto.looksLikeMp4(probe)
        scrambled = value
        if (probe.size >= 8) rememberScrambled(source.url, value)
    }

    private fun readAtMost(dataSource: DataSource, count: Int): ByteArray {
        val out = ByteArray(count)
        var filled = 0
        while (filled < count) {
            val read = dataSource.read(out, filled, count - filled)
            if (read == C.RESULT_END_OF_INPUT) break
            filled += read
        }
        return if (filled == count) out else out.copyOf(filled)
    }

    private fun closeQuietly(dataSource: DataSource) {
        try {
            dataSource.close()
        } catch (ignored: IOException) {
            // Already failing or done with it; nothing more to read from it.
        }
    }

    private companion object {
        private const val SCRAMBLE_CACHE_LIMIT = 64
        private const val KEYSTREAM_CACHE_LIMIT = 8

        private val scrambledFiles = boundedMap<String, Boolean>(SCRAMBLE_CACHE_LIMIT)
        private val headKeystreams = boundedMap<String, ByteArray>(KEYSTREAM_CACHE_LIMIT)

        fun cachedScrambled(url: String): Boolean? = synchronized(scrambledFiles) { scrambledFiles[url] }

        fun rememberScrambled(url: String, value: Boolean) {
            synchronized(scrambledFiles) { scrambledFiles[url] = value }
        }

        fun headKeystream(source: HdxWholeFile): ByteArray {
            val cacheKey = "${source.keyHex}:${source.encryptedHead}"
            synchronized(headKeystreams) { headKeystreams[cacheKey] }?.let { return it }
            val keystream = HdxCrypto.keystream(source.keyHex, 0, source.encryptedHead.toInt())
            synchronized(headKeystreams) { headKeystreams[cacheKey] = keystream }
            return keystream
        }

        /** A network failure or server error is worth one more try; a refusal or a cancel is not. */
        fun isRetriable(error: IOException): Boolean = when {
            error is InterruptedIOException || Thread.currentThread().isInterrupted -> false
            error is HttpDataSource.InvalidResponseCodeException -> error.responseCode >= 500
            else -> true
        }

        fun <K, V> boundedMap(limit: Int): LinkedHashMap<K, V> =
            object : LinkedHashMap<K, V>(16, 0.75f, true) {
                override fun removeEldestEntry(eldest: MutableMap.MutableEntry<K, V>?): Boolean = size > limit
            }
    }
}

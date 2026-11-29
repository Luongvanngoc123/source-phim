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
import java.util.concurrent.Callable
import java.util.concurrent.CancellationException
import java.util.concurrent.ExecutionException
import java.util.concurrent.Executor
import java.util.concurrent.Future
import java.util.concurrent.FutureTask
import java.util.concurrent.RejectedExecutionException
import kotlin.math.min

/**
 * The parts of one [HdxSora] file, fetched whole from `/sora/<size>/<token>` with signed tokens
 * and kept in a small LRU cache shared by every [SoraDataSource] reading that file.
 *
 * Fetches run on [executor], so a cancelled read stops waiting at once while the part it asked
 * for still lands in the cache. Each part is fetched by at most one task at a time.
 */
@OptIn(UnstableApi::class)
class SoraPartStore(
    val source: HdxSora,
    private val upstreamFactory: DataSource.Factory,
    private val executor: Executor,
    private val capacity: Int = DEFAULT_CAPACITY,
) {
    val lastPart: Long = (source.size - 1) / source.chunk

    private val lock = Any()
    private val parts = object : LinkedHashMap<Long, ByteArray>(16, 0.75f, true) {
        override fun removeEldestEntry(eldest: MutableMap.MutableEntry<Long, ByteArray>?): Boolean = size > capacity
    }
    private val inFlight = HashMap<Long, Future<ByteArray>>()

    fun partLength(part: Long): Int = min(source.chunk, source.size - part * source.chunk).toInt()

    /** The bytes of [part], fetching them if needed. Interrupting the caller abandons the wait. */
    fun get(part: Long): ByteArray {
        require(part in 0..lastPart) { "Part $part is outside the file" }
        val future = synchronized(lock) {
            parts[part]?.let { return it }
            inFlight[part] ?: submit(part)
        }
        try {
            return future.get()
        } catch (error: InterruptedException) {
            Thread.currentThread().interrupt()
            throw InterruptedIOException("Reading HDX part $part was cancelled")
        } catch (error: ExecutionException) {
            val cause = error.cause
            throw cause as? IOException ?: IOException("Reading HDX part $part failed", cause)
        } catch (error: CancellationException) {
            throw InterruptedIOException("Reading HDX part $part was cancelled")
        }
    }

    /** Start fetching [part] in the background unless it is cached, coming, or outside the file. */
    fun prefetch(part: Long) {
        if (part !in 0..lastPart) return
        synchronized(lock) {
            if (parts.containsKey(part) || inFlight.containsKey(part)) return
            try {
                submit(part)
            } catch (ignored: IOException) {
                // The executor is shut down: nothing is playing any more.
            }
        }
    }

    /** Called with [lock] held. */
    private fun submit(part: Long): Future<ByteArray> {
        val task = FutureTask(Callable<ByteArray> {
            try {
                val bytes = fetchWithRetry(part)
                synchronized(lock) {
                    parts[part] = bytes
                    inFlight.remove(part)
                }
                bytes
            } catch (error: Throwable) {
                synchronized(lock) { inFlight.remove(part) }
                throw error
            }
        })
        inFlight[part] = task
        try {
            executor.execute(task)
        } catch (error: RejectedExecutionException) {
            inFlight.remove(part)
            throw IOException("The HDX player is closed", error)
        }
        return task
    }

    private fun fetchWithRetry(part: Long): ByteArray =
        try {
            fetch(part)
        } catch (error: IOException) {
            if (!isRetriable(error)) throw error
            try {
                Thread.sleep(RETRY_DELAY_MS)
            } catch (interrupted: InterruptedException) {
                Thread.currentThread().interrupt()
                throw InterruptedIOException("Reading HDX part $part was cancelled")
            }
            fetch(part)
        }

    private fun fetch(part: Long): ByteArray {
        val url = "${source.origin}/sora/${source.size}/${HdxCrypto.soraToken(source.path, part, source.size)}"
        val expected = partLength(part)
        val dataSource = upstreamFactory.createDataSource()
        try {
            dataSource.open(DataSpec(Uri.parse(url)))
            val bytes = ByteArray(expected)
            var filled = 0
            while (filled < expected) {
                if (Thread.currentThread().isInterrupted) {
                    throw InterruptedIOException("Reading HDX part $part was cancelled")
                }
                val read = dataSource.read(bytes, filled, min(READ_SIZE, expected - filled))
                if (read == C.RESULT_END_OF_INPUT) {
                    throw IOException("HDX part $part ended after $filled of $expected bytes")
                }
                filled += read
            }
            if (dataSource.read(ByteArray(1), 0, 1) != C.RESULT_END_OF_INPUT) {
                throw IOException("HDX part $part is longer than $expected bytes")
            }
            return bytes
        } finally {
            try {
                dataSource.close()
            } catch (ignored: IOException) {
                // The part is complete or already failing.
            }
        }
    }

    private fun isRetriable(error: IOException): Boolean = when {
        error is InterruptedIOException || Thread.currentThread().isInterrupted -> false
        error is HttpDataSource.InvalidResponseCodeException -> error.responseCode >= 500
        else -> true
    }

    companion object {
        /** Eight 2 MiB parts per file. */
        const val DEFAULT_CAPACITY = 8
        private const val RETRY_DELAY_MS = 100L
        private const val READ_SIZE = 64 * 1024
    }
}

/** Reads an [HdxSora] file as one file from its [SoraPartStore], prefetching the next part. */
@OptIn(UnstableApi::class)
class SoraDataSource(private val store: SoraPartStore) : BaseDataSource(/* isNetwork= */ true) {

    class Factory(private val store: SoraPartStore) : DataSource.Factory {
        override fun createDataSource(): DataSource = SoraDataSource(store)
    }

    private val size = store.source.size
    private val chunk = store.source.chunk

    private var dataSpec: DataSpec? = null
    private var opened = false
    private var position = 0L
    private var bytesRemaining = 0L
    private var partIndex = -1L
    private var partBytes: ByteArray? = null

    override fun open(dataSpec: DataSpec): Long {
        transferInitializing(dataSpec)
        if (dataSpec.position > size) {
            throw DataSourceException(PlaybackException.ERROR_CODE_IO_READ_POSITION_OUT_OF_RANGE)
        }
        this.dataSpec = dataSpec
        position = dataSpec.position
        val available = size - position
        bytesRemaining = if (dataSpec.length == C.LENGTH_UNSET.toLong()) available else min(dataSpec.length, available)
        if (bytesRemaining > 0) load(position / chunk)
        opened = true
        transferStarted(dataSpec)
        return bytesRemaining
    }

    override fun read(buffer: ByteArray, offset: Int, length: Int): Int {
        if (length == 0) return 0
        if (bytesRemaining == 0L) return C.RESULT_END_OF_INPUT
        val part = position / chunk
        if (part != partIndex) load(part)
        val bytes = checkNotNull(partBytes)
        val inPart = (position - part * chunk).toInt()
        val count = min(min(length.toLong(), bytesRemaining), (bytes.size - inPart).toLong()).toInt()
        System.arraycopy(bytes, inPart, buffer, offset, count)
        position += count
        bytesRemaining -= count
        bytesTransferred(count)
        return count
    }

    override fun getUri(): Uri? = dataSpec?.uri

    override fun close() {
        dataSpec = null
        partBytes = null
        partIndex = -1
        if (opened) {
            opened = false
            transferEnded()
        }
    }

    private fun load(part: Long) {
        partBytes = null
        partIndex = -1
        val bytes = store.get(part)
        partBytes = bytes
        partIndex = part
        store.prefetch(part + 1)
    }
}

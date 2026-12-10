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
import java.io.Closeable
import java.io.IOException
import java.io.InterruptedIOException
import java.util.concurrent.Executor
import java.util.concurrent.RejectedExecutionException
import java.util.concurrent.locks.ReentrantLock
import kotlin.concurrent.withLock
import kotlin.math.min

/** One open byte stream of a part. [read] returns [C.RESULT_END_OF_INPUT] at its end. */
interface PartReader : Closeable {
    fun read(buffer: ByteArray, offset: Int, length: Int): Int
}

/** Opens [url] from [position]; [length] is [C.LENGTH_UNSET] for "to the end". */
fun interface PartOpener {
    fun open(url: String, position: Long, length: Long): PartReader
}

/** Opens parts through a Media3 [DataSource.Factory], which carries the storage host's Referer. */
@OptIn(UnstableApi::class)
class DataSourcePartOpener(private val factory: DataSource.Factory) : PartOpener {
    override fun open(url: String, position: Long, length: Long): PartReader {
        val dataSource = factory.createDataSource()
        val spec = DataSpec.Builder().setUri(Uri.parse(url)).setPosition(position).setLength(length).build()
        try {
            dataSource.open(spec)
        } catch (error: IOException) {
            closeQuietly(dataSource)
            throw error
        }
        return object : PartReader {
            override fun read(buffer: ByteArray, offset: Int, length: Int): Int = dataSource.read(buffer, offset, length)
            override fun close() = closeQuietly(dataSource)
        }
    }

    private fun closeQuietly(dataSource: DataSource) {
        try {
            dataSource.close()
        } catch (ignored: IOException) {
            // The part is complete or already failing.
        }
    }
}

/**
 * The parts of one [HdxSora] file, fetched from `/sora/<size>/<token>` with signed tokens and
 * kept in a small LRU cache shared by every [SoraDataSource] reading that file.
 *
 * A cold part comes from the storage host slowly (tens of seconds for 2 MiB), so a part is
 * handed out as its bytes arrive instead of once it is complete, and several parts are fetched
 * at once: the host throttles each connection, not the total. Fetches run on [executor], so a
 * cancelled read stops waiting at once while the part it asked for still lands in the cache.
 * Each part is fetched by at most one task at a time; a connection that drops mid-part is
 * resumed once from the byte it stopped at.
 */
@OptIn(UnstableApi::class)
class SoraPartStore(
    val source: HdxSora,
    private val opener: PartOpener,
    private val executor: Executor,
    private val capacity: Int = DEFAULT_CAPACITY,
) {
    constructor(source: HdxSora, upstreamFactory: DataSource.Factory, executor: Executor) :
        this(source, DataSourcePartOpener(upstreamFactory), executor)

    val lastPart: Long = (source.size - 1) / source.chunk

    private val lock = Any()
    private val parts = object : LinkedHashMap<Long, ByteArray>(16, 0.75f, true) {
        override fun removeEldestEntry(eldest: MutableMap.MutableEntry<Long, ByteArray>?): Boolean = size > capacity
    }
    private val inFlight = HashMap<Long, PartSlot>()

    /** A part being fetched: its bytes so far, and how the fetch ended. */
    private class PartSlot(length: Int) {
        val bytes = ByteArray(length)
        val lock = ReentrantLock()
        val changed = lock.newCondition()
        var filled = 0
        var done = false
        var error: Throwable? = null

        fun append(chunk: ByteArray, count: Int) = lock.withLock {
            System.arraycopy(chunk, 0, bytes, filled, count)
            filled += count
            changed.signalAll()
        }

        fun finish(failure: Throwable?) = lock.withLock {
            error = failure
            done = true
            changed.signalAll()
        }

        fun filledNow(): Int = lock.withLock { filled }
    }

    fun partLength(part: Long): Int = min(source.chunk, source.size - part * source.chunk).toInt()

    /**
     * Copy up to [length] bytes of [part] from [inPart] into [buffer], waiting only until at least
     * one of them has arrived. Interrupting the caller abandons the wait.
     */
    fun read(part: Long, inPart: Int, buffer: ByteArray, offset: Int, length: Int): Int =
        withAvailable(part, inPart) { bytes, available ->
            val count = min(length, available - inPart)
            System.arraycopy(bytes, inPart, buffer, offset, count)
            count
        }

    /** Wait until byte [inPart] of [part] has arrived, starting its fetch if needed. */
    fun awaitByte(part: Long, inPart: Int) = withAvailable(part, inPart) { _, _ -> }

    /** All bytes of [part], waiting for the whole part. */
    fun get(part: Long): ByteArray = withAvailable(part, partLength(part) - 1) { bytes, _ -> bytes }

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

    private fun <T> withAvailable(part: Long, inPart: Int, use: (bytes: ByteArray, available: Int) -> T): T {
        require(part in 0..lastPart) { "Part $part is outside the file" }
        val slot = synchronized(lock) {
            parts[part]?.let { return use(it, it.size) }
            inFlight[part] ?: submit(part)
        }
        return slot.lock.withLock {
            while (slot.filled <= inPart && !slot.done) {
                try {
                    slot.changed.await()
                } catch (error: InterruptedException) {
                    Thread.currentThread().interrupt()
                    throw InterruptedIOException("Reading HDX part $part was cancelled")
                }
            }
            if (slot.filled > inPart) return use(slot.bytes, slot.filled)
            val cause = slot.error
            throw cause as? IOException ?: IOException("Reading HDX part $part failed", cause)
        }
    }

    /** Called with [lock] held. */
    private fun submit(part: Long): PartSlot {
        val slot = PartSlot(partLength(part))
        inFlight[part] = slot
        try {
            executor.execute { fill(part, slot) }
        } catch (error: RejectedExecutionException) {
            inFlight.remove(part)
            throw IOException("The HDX player is closed", error)
        }
        return slot
    }

    private fun fill(part: Long, slot: PartSlot) {
        try {
            download(part, slot)
            synchronized(lock) {
                inFlight.remove(part)
                parts[part] = slot.bytes
            }
            slot.finish(null)
        } catch (error: Throwable) {
            synchronized(lock) { inFlight.remove(part) }
            slot.finish(error)
        }
    }

    private fun download(part: Long, slot: PartSlot) {
        val url = "${source.origin}/sora/${source.size}/${HdxCrypto.soraToken(source.path, part, source.size)}"
        var retries = 0
        while (true) {
            val from = slot.filledNow()
            try {
                readFrom(part, url, from, slot)
                return
            } catch (error: IOException) {
                // A part that never started gets one more try; one that is arriving is resumed
                // from where it stopped for as long as each attempt adds bytes.
                val progressed = slot.filledNow() > from
                if (!isRetriable(error) || retries >= MAX_RETRIES || !(progressed || retries == 0)) throw error
                retries++
                try {
                    Thread.sleep(RETRY_DELAY_MS)
                } catch (interrupted: InterruptedException) {
                    Thread.currentThread().interrupt()
                    throw InterruptedIOException("Reading HDX part $part was cancelled")
                }
            }
        }
    }

    /** Read the rest of [slot] from [from]: the whole part, or after a drop the bytes still missing. */
    private fun readFrom(part: Long, url: String, from: Int, slot: PartSlot) {
        val expected = slot.bytes.size
        val length = if (from == 0) C.LENGTH_UNSET.toLong() else (expected - from).toLong()
        opener.open(url, from.toLong(), length).use { reader ->
            val scratch = ByteArray(READ_SIZE)
            var filled = from
            while (filled < expected) {
                if (Thread.currentThread().isInterrupted) {
                    throw InterruptedIOException("Reading HDX part $part was cancelled")
                }
                val read = reader.read(scratch, 0, min(READ_SIZE, expected - filled))
                if (read == C.RESULT_END_OF_INPUT) {
                    throw IOException("HDX part $part ended after $filled of $expected bytes")
                }
                slot.append(scratch, read)
                filled += read
            }
            if (from == 0 && reader.read(scratch, 0, 1) != C.RESULT_END_OF_INPUT) {
                throw IOException("HDX part $part is longer than $expected bytes")
            }
        }
    }

    private fun isRetriable(error: IOException): Boolean = when {
        error is InterruptedIOException || Thread.currentThread().isInterrupted -> false
        error is HttpDataSource.InvalidResponseCodeException -> error.responseCode >= 500
        else -> true
    }

    companion object {
        /** Twelve 2 MiB parts per file. */
        const val DEFAULT_CAPACITY = 12

        /** Parts fetched ahead of the one being read; with it, one per part thread. */
        const val PREFETCH_AHEAD = 4
        private const val MAX_RETRIES = 4
        private const val RETRY_DELAY_MS = 100L
        private const val READ_SIZE = 32 * 1024
    }
}

/** Reads an [HdxSora] file as one file from its [SoraPartStore], fetching the next parts ahead. */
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
    private var currentPart = -1L

    override fun open(dataSpec: DataSpec): Long {
        transferInitializing(dataSpec)
        if (dataSpec.position > size) {
            throw DataSourceException(PlaybackException.ERROR_CODE_IO_READ_POSITION_OUT_OF_RANGE)
        }
        this.dataSpec = dataSpec
        position = dataSpec.position
        val available = size - position
        bytesRemaining = if (dataSpec.length == C.LENGTH_UNSET.toLong()) available else min(dataSpec.length, available)
        if (bytesRemaining > 0) {
            // A failed connection surfaces here; a slow one only delays its first byte.
            val part = position / chunk
            enterPart(part)
            store.awaitByte(part, (position - part * chunk).toInt())
        }
        opened = true
        transferStarted(dataSpec)
        return bytesRemaining
    }

    override fun read(buffer: ByteArray, offset: Int, length: Int): Int {
        if (length == 0) return 0
        if (bytesRemaining == 0L) return C.RESULT_END_OF_INPUT
        val part = position / chunk
        if (part != currentPart) enterPart(part)
        val toRead = min(length.toLong(), bytesRemaining).toInt()
        val count = store.read(part, (position - part * chunk).toInt(), buffer, offset, toRead)
        position += count
        bytesRemaining -= count
        bytesTransferred(count)
        return count
    }

    override fun getUri(): Uri? = dataSpec?.uri

    override fun close() {
        dataSpec = null
        currentPart = -1
        if (opened) {
            opened = false
            transferEnded()
        }
    }

    private fun enterPart(part: Long) {
        currentPart = part
        for (ahead in 1..SoraPartStore.PREFETCH_AHEAD) store.prefetch(part + ahead)
    }
}

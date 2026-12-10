package site.lvn123.animora.media

import androidx.media3.common.C
import java.io.IOException
import java.util.Collections
import java.util.concurrent.CountDownLatch
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors
import java.util.concurrent.TimeUnit
import org.junit.After
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Assert.fail
import org.junit.Test

class SoraPartStoreTest {
    private val chunk = 8L
    private val source = HdxSora("1080p", 1080, "h264", size = chunk * 6, origin = "https://a1.sssrr.org", path = "/mp4/1/5/48/8", chunk = chunk)
    private val executor: ExecutorService = Executors.newFixedThreadPool(1 + SoraPartStore.PREFETCH_AHEAD)

    @After
    fun tearDown() {
        executor.shutdownNow()
    }

    private fun url(part: Long) = "${source.origin}/sora/${source.size}/${HdxCrypto.soraToken(source.path, part, source.size)}"

    private fun bytes(part: Long) = ByteArray(chunk.toInt()) { (part * 16 + it).toByte() }

    /** Hands out [data] in the given pieces; a piece of null throws, an extra read ends the stream. */
    private class ScriptedReader(private val pieces: List<ByteArray?>, private val beforePiece: (Int) -> Unit = {}) : PartReader {
        private var next = 0

        override fun read(buffer: ByteArray, offset: Int, length: Int): Int {
            if (next == pieces.size) return C.RESULT_END_OF_INPUT
            beforePiece(next)
            val piece = pieces[next++] ?: throw IOException("connection dropped")
            System.arraycopy(piece, 0, buffer, offset, piece.size)
            return piece.size
        }

        override fun close() = Unit
    }

    @Test
    fun aPartIsHandedOutAsItsBytesArrive() {
        val tail = CountDownLatch(1)
        val data = bytes(0)
        val opener = PartOpener { requested, _, _ ->
            assertEquals(url(0), requested)
            ScriptedReader(listOf(data.copyOfRange(0, 4), data.copyOfRange(4, 8))) { piece ->
                if (piece == 1) tail.await(5, TimeUnit.SECONDS)
            }
        }
        val store = SoraPartStore(source, opener, executor)

        val buffer = ByteArray(8)
        val first = store.read(0, 0, buffer, 0, 8)
        assertEquals(4, first)
        assertArrayEquals(data.copyOfRange(0, 4), buffer.copyOfRange(0, 4))

        tail.countDown()
        assertArrayEquals(data, store.get(0))
    }

    @Test
    fun prefetchFetchesInTheBackgroundOnlyWithinTheFile() {
        val opened = Collections.synchronizedList(ArrayList<String>())
        val fetched = CountDownLatch(SoraPartStore.PREFETCH_AHEAD)
        val opener = PartOpener { requested, _, _ ->
            opened += requested
            val part = (0..source.size / chunk).first { url(it.toLong()) == requested }.toLong()
            ScriptedReader(listOf(bytes(part))).also { fetched.countDown() }
        }
        val store = SoraPartStore(source, opener, executor)

        for (ahead in 1..SoraPartStore.PREFETCH_AHEAD) store.prefetch(ahead.toLong())
        store.prefetch(store.lastPart + 1)
        store.prefetch(-1)
        assertTrue(fetched.await(5, TimeUnit.SECONDS))
        for (part in 1L..SoraPartStore.PREFETCH_AHEAD) assertArrayEquals(bytes(part), store.get(part))
        assertEquals((1..SoraPartStore.PREFETCH_AHEAD).map { url(it.toLong()) }.toSet(), opened.toSet())
    }

    @Test
    fun aConnectionThatDropsMidPartResumesFromTheByteItStoppedAt() {
        val data = bytes(2)
        val calls = Collections.synchronizedList(ArrayList<Pair<Long, Long>>())
        val opener = PartOpener { _, position, length ->
            calls += position to length
            if (calls.size == 1) {
                ScriptedReader(listOf(data.copyOfRange(0, 3), null))
            } else {
                ScriptedReader(listOf(data.copyOfRange(3, 8)))
            }
        }
        val store = SoraPartStore(source, opener, executor)

        assertArrayEquals(data, store.get(2))
        assertEquals(listOf(0L to C.LENGTH_UNSET.toLong(), 3L to 5L), calls.toList())
    }

    @Test
    fun aPartKeepsResumingWhileEachConnectionAddsBytes() {
        val data = bytes(3)
        val calls = Collections.synchronizedList(ArrayList<Long>())
        val opener = PartOpener { _, position, _ ->
            calls += position
            when (calls.size) {
                1 -> ScriptedReader(listOf(data.copyOfRange(0, 2), null))
                2 -> ScriptedReader(listOf(data.copyOfRange(2, 5), null))
                else -> ScriptedReader(listOf(data.copyOfRange(5, 8)))
            }
        }
        val store = SoraPartStore(source, opener, executor)

        assertArrayEquals(data, store.get(3))
        assertEquals(listOf(0L, 2L, 5L), calls.toList())
    }

    @Test
    fun aPartThatNeverStartsFailsTheReadAfterOneRetry() {
        val attempts = Collections.synchronizedList(ArrayList<Long>())
        val opener = PartOpener { _, position, _ ->
            attempts += position
            throw IOException("host unreachable")
        }
        val store = SoraPartStore(source, opener, executor)

        try {
            store.read(0, 0, ByteArray(8), 0, 8)
            fail("the read should fail")
        } catch (expected: IOException) {
            assertEquals("host unreachable", expected.message)
        }
        assertEquals(listOf(0L, 0L), attempts.toList())
        assertFalse(Thread.currentThread().isInterrupted)
    }
}

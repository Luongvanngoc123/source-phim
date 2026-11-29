package site.lvn123.animora.player

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

class SourceChoiceTest {
    private val codecs = listOf("av1", "h264", "h264", "h264")
    private val noAv1: (String) -> Boolean = { SourceChoice.videoMime(it) != "video/av01" }
    private val everything: (String) -> Boolean = { true }

    @Test
    fun mapsEngineCodecsToDecoderMimeTypes() {
        assertEquals("video/av01", SourceChoice.videoMime("av1"))
        assertEquals("video/av01", SourceChoice.videoMime("AV1"))
        assertEquals("video/av01", SourceChoice.videoMime("av01.0.08M.08"))
        assertEquals("video/hevc", SourceChoice.videoMime("hevc"))
        assertEquals("video/hevc", SourceChoice.videoMime("h265"))
        assertEquals("video/x-vnd.on2.vp9", SourceChoice.videoMime("vp9"))
        assertNull(SourceChoice.videoMime("h264"))
        assertNull(SourceChoice.videoMime("avc1.640028"))
    }

    @Test
    fun keepsThePagesChoiceWhenDecodable() {
        assertEquals(0, SourceChoice.initial(codecs, 0, everything))
        assertEquals(2, SourceChoice.initial(codecs, 2, noAv1))
    }

    @Test
    fun skipsAnUndecodableDefaultForTheBestDecodable() {
        assertEquals(1, SourceChoice.initial(codecs, 0, noAv1))
    }

    @Test
    fun clampsAnOutOfRangeDefault() {
        assertEquals(3, SourceChoice.initial(codecs, 9, everything))
        assertEquals(0, SourceChoice.initial(codecs, -1, everything))
    }

    @Test
    fun keepsTheChoiceWhenNothingIsDecodable() {
        assertEquals(0, SourceChoice.initial(listOf("av1", "av1"), 0) { false })
    }

    @Test
    fun fallsBackBelowThenAbove() {
        assertEquals(1, SourceChoice.fallback(codecs, 0, noAv1))
        assertEquals(1, SourceChoice.fallback(listOf("h264", "h264", "av1"), 2, noAv1))
        assertNull(SourceChoice.fallback(listOf("av1"), 0, noAv1))
        assertNull(SourceChoice.fallback(listOf("av1", "av1"), 0, noAv1))
    }

    @Test(expected = IllegalArgumentException::class)
    fun refusesAnEmptySourceList() {
        SourceChoice.initial(emptyList(), 0, everything)
    }

    @Test
    fun formatsClockTimes() {
        assertEquals("0:00", TimeFormat.clock(0.0))
        assertEquals("0:09", TimeFormat.clock(9.99))
        assertEquals("12:34", TimeFormat.clock(754.5))
        assertEquals("1:02:03", TimeFormat.clock(3723.0))
        assertEquals("0:00", TimeFormat.clock(Double.NaN))
        assertEquals("0:00", TimeFormat.clock(-5.0))
    }
}

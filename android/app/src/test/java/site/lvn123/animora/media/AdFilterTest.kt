package site.lvn123.animora.media

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import kotlin.math.abs

/** Every assertion of `web/lib/adfilter.test.ts`, against the same fixtures. */
class AdFilterTest {
    private fun fixture(name: String): String =
        checkNotNull(javaClass.getResourceAsStream("/adfilter/$name")) { "Missing fixture $name" }
            .use { it.readBytes().toString(Charsets.UTF_8) }

    private fun segmentUris(playlist: String): List<String> {
        val lines = playlist.split(Regex("\r?\n"))
        val uris = ArrayList<String>()
        var index = 0
        while (index < lines.size) {
            if (lines[index].startsWith("#EXTINF:")) {
                uris += lines.getOrElse(index + 1) { "" }
                index += 1
            }
            index += 1
        }
        return uris
    }

    private fun assertRemovesTheStructuralAdRuns(fixture: String, expectedTotal: Double) {
        val source = fixture(fixture)
        val result = AdFilter.stripAdBreaks(source)
        assertEquals(7, result.removed.size)
        assertEquals(6, result.removed.count { it.duration < 10 })
        assertTrue(result.removed.any { abs(it.duration - 34.7) < 0.01 })
        assertTrue(abs(result.removed.fold(0.0) { sum, run -> sum + run.duration } - expectedTotal) < 0.01)
        assertTrue(result.playlist.contains("#EXT-X-ENDLIST"))

        val originalFilmSegments = segmentUris(source).filter { '/' !in it }
        val filteredFilmSegments = segmentUris(result.playlist).filter { '/' !in it }
        assertEquals(originalFilmSegments, filteredFilmSegments)
        assertFalse(result.playlist.contains("convertv9/"))
        assertFalse(result.playlist.contains("/v9/"))
    }

    @Test
    fun v1RemovesTheStructuralAdRuns() = assertRemovesTheStructuralAdRuns("v1.m3u8", 57.734)

    @Test
    fun v2RemovesTheStructuralAdRuns() = assertRemovesTheStructuralAdRuns("v2.m3u8", 57.534)

    @Test
    fun reEmitsTheKeyAndMapInForceAfterAnEncryptedBreak() {
        val source = listOf(
            "#EXTM3U",
            "#EXT-X-KEY:METHOD=AES-128,URI=\"first.key\"",
            "#EXTINF:100,",
            "film-1.ts",
            "#EXT-X-DISCONTINUITY",
            "#EXT-X-KEY:METHOD=AES-128,URI=\"ad.key\"",
            "#EXTINF:10,",
            "ads/ad.ts",
            "#EXT-X-DISCONTINUITY",
            "#EXT-X-KEY:METHOD=NONE",
            "#EXT-X-MAP:URI=\"film.mp4\"",
            "#EXTINF:100,",
            "film-2.ts",
            "#EXT-X-ENDLIST",
        ).joinToString("\n")
        val result = AdFilter.stripAdBreaks(source)
        assertEquals(1, result.removed.size)
        assertFalse(result.playlist.contains("ads/ad.ts"))
        assertTrue(
            Regex("#EXT-X-DISCONTINUITY\n#EXT-X-KEY:METHOD=NONE\n#EXT-X-MAP:URI=\"film\\.mp4\"\n#EXTINF:100,")
                .containsMatchIn(result.playlist),
        )
    }

    @Test
    fun leavesAPlaylistWithOneUriDirectoryUnchanged() {
        val source = listOf(
            "#EXTM3U",
            "#EXTINF:10,",
            "one.ts",
            "#EXT-X-DISCONTINUITY",
            "#EXTINF:10,",
            "two.ts",
            "#EXT-X-ENDLIST",
        ).joinToString("\n")
        assertEquals(AdFilterResult(source, emptyList()), AdFilter.stripAdBreaks(source))
    }

    @Test
    fun leavesMasterPlaylistsUnchanged() {
        val source = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000\nmedia.m3u8\n"
        assertEquals(AdFilterResult(source, emptyList()), AdFilter.stripAdBreaks(source))
    }

    @Test
    fun doesNotRemoveMoreThanOneFifthOfThePlaylist() {
        val source = listOf(
            "#EXTM3U",
            "#EXTINF:40,",
            "film-1.ts",
            "#EXT-X-DISCONTINUITY",
            "#EXTINF:25,",
            "ads/ad.ts",
            "#EXT-X-DISCONTINUITY",
            "#EXTINF:40,",
            "film-2.ts",
            "#EXT-X-ENDLIST",
        ).joinToString("\n")
        assertEquals(AdFilterResult(source, emptyList()), AdFilter.stripAdBreaks(source))
    }

    @Test
    fun readsDurationsAndDirectoriesLikeTheWebPlayer() {
        assertEquals(4.0, AdFilter.parseFloat("4.0"), 0.0)
        assertEquals(6.367, AdFilter.parseFloat(" 6.367abc"), 0.0)
        assertEquals(0.5, AdFilter.parseFloat(".5"), 0.0)
        assertTrue(AdFilter.parseFloat("abc").isNaN())
        assertTrue(AdFilter.parseFloat("Infinity").isInfinite())
        assertEquals(".", AdFilter.uriDirectory("a.ts"))
        assertEquals("/", AdFilter.uriDirectory("/a.ts"))
        assertEquals("convertv9", AdFilter.uriDirectory("convertv9/a.ts?x=1/2"))
        assertEquals("https://cdn/v9", AdFilter.uriDirectory("https://cdn/v9/a.ts#y/z"))
    }
}

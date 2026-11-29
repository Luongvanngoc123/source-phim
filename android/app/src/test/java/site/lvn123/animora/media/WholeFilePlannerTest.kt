package site.lvn123.animora.media

import org.junit.Assert.assertEquals
import org.junit.Test

class WholeFilePlannerTest {
    private val wholeFile = "https://pxqg0b5k1i0.sssrr.org/f/0/0/792074bbfdcc6117d941d20f34aa4.647632531.5"

    @Test
    fun aRequestIsAnsweredFromThePartHoldingItsFirstByte() {
        assertEquals(WholeFileSpan(0, 3_990, 3_999, 3_990, 3_999), WholeFilePlanner.plan(3_990, 4_100, 10_000, 4_000))
        assertEquals(WholeFileSpan(1, 4_000, 4_100, 0, 100), WholeFilePlanner.plan(4_000, 4_100, 10_000, 4_000))
        assertEquals(WholeFileSpan(2, 9_000, 9_999, 1_000, 1_999), WholeFilePlanner.plan(9_000, 20_000, 10_000, 4_000))
        assertEquals(WholeFileSpan(0, 0, 9_999, 0, 9_999), WholeFilePlanner.plan(0, 9_999, 10_000, 10_000))
    }

    @Test
    fun aRangeAcrossPartsIsCoveredPartByPartUpToTheShorterLastPart() {
        val spans = ArrayList<WholeFileSpan>()
        var position = 3_500L
        val end = 9_999L
        while (position <= end) {
            val span = WholeFilePlanner.plan(position, end, 10_000, 4_000)
            spans += span
            position = span.end + 1
        }
        assertEquals(
            listOf(
                WholeFileSpan(0, 3_500, 3_999, 3_500, 3_999),
                WholeFileSpan(1, 4_000, 7_999, 0, 3_999),
                WholeFileSpan(2, 8_000, 9_999, 0, 1_999),
            ),
            spans,
        )
    }

    @Test
    fun theRealFileSplitsIntoTwoParts() {
        val size = 647_632_531L
        val partSize = 324_009_984L
        assertEquals(
            WholeFileSpan(0, 324_009_000, 324_009_983, 324_009_000, 324_009_983),
            WholeFilePlanner.plan(324_009_000, size - 1, size, partSize),
        )
        assertEquals(
            WholeFileSpan(1, 324_009_984, size - 1, 0, size - 1 - partSize),
            WholeFilePlanner.plan(324_009_984, size - 1, size, partSize),
        )
    }

    @Test
    fun theFirstPartIsTheFileAndTheRestCarryTheirNumber() {
        assertEquals(wholeFile, WholeFilePlanner.partUrl(wholeFile, 0))
        assertEquals("${wholeFile}2", WholeFilePlanner.partUrl(wholeFile, 2))
    }
}

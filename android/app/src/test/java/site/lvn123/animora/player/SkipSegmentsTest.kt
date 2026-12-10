package site.lvn123.animora.player

import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import site.lvn123.animora.bridge.BridgeProtocol
import site.lvn123.animora.bridge.SkipSegment

class SkipSegmentsTest {
    private val origin = "https://phim.lvn123.site"

    private fun hlsStream() = JSONObject()
        .put("kind", "hls")
        .put("url", "https://phim.lvn123.site/stream/master.m3u8")
        .put("adFilter", false)

    private fun request(extra: JSONObject.() -> Unit = {}) = JSONObject()
        .put("requestId", "r1")
        .put(
            "film",
            JSONObject()
                .put("id", "black-clover-a6073")
                .put("source", "avs")
                .put("title", "Black Clover"),
        )
        .put("episode", JSONObject().put("slug", "ep-1").put("name", "01"))
        .put("title", "Black Clover - Tập 01")
        .put("stream", hlsStream())
        .apply(extra)

    @Test
    fun parsesSkipSegmentsAndAutoSkip() {
        val json = request {
            put(
                "skipSegments",
                JSONArray()
                    .put(JSONObject().put("type", "intro").put("start", 84.1).put("end", 97.6))
                    .put(JSONObject().put("type", "outro").put("start", 1340).put("end", 1400)),
            )
            put("autoSkip", true)
        }
        val parsed = BridgeProtocol.parsePlayRequest(json, origin)
        assertTrue(parsed.autoSkip)
        assertEquals(2, parsed.skipSegments.size)
        assertEquals(SkipSegment("intro", 84.1, 97.6), parsed.skipSegments[0])
        assertEquals(SkipSegment("outro", 1340.0, 1400.0), parsed.skipSegments[1])
    }

    @Test
    fun skipFieldsDefaultWhenAbsent() {
        val parsed = BridgeProtocol.parsePlayRequest(request(), origin)
        assertFalse(parsed.autoSkip)
        assertTrue(parsed.skipSegments.isEmpty())
    }

    @Test
    fun invalidSegmentsAreDropped() {
        val json = request {
            put(
                "skipSegments",
                JSONArray()
                    .put(JSONObject().put("type", "bogus").put("start", 1).put("end", 2))
                    .put(JSONObject().put("type", "intro").put("start", 10).put("end", 5)) // end <= start
                    .put(JSONObject().put("type", "intro").put("start", 3).put("end", 9)),
            )
        }
        val parsed = BridgeProtocol.parsePlayRequest(json, origin)
        assertEquals(listOf(SkipSegment("intro", 3.0, 9.0)), parsed.skipSegments)
    }

    private val segments = listOf(
        SkipSegment("intro", 84.0, 98.0),
        SkipSegment("outro", 1340.0, 1400.0),
    )

    @Test
    fun segmentAtInside() {
        assertEquals(segments[0], SkipSegments.segmentAt(90.0, segments))
        assertEquals(segments[1], SkipSegments.segmentAt(1399.9, segments))
    }

    @Test
    fun segmentAtBoundaries() {
        // Start is inclusive, end is exclusive.
        assertEquals(segments[0], SkipSegments.segmentAt(84.0, segments))
        assertNull(SkipSegments.segmentAt(98.0, segments))
    }

    @Test
    fun segmentAtOutside() {
        assertNull(SkipSegments.segmentAt(10.0, segments))
        assertNull(SkipSegments.segmentAt(120.0, segments))
        assertNull(SkipSegments.segmentAt(50.0, emptyList()))
    }
}

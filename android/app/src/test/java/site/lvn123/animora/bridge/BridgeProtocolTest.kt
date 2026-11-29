package site.lvn123.animora.bridge

import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test
import site.lvn123.animora.media.HdxSora
import site.lvn123.animora.media.StreamSpec

class BridgeProtocolTest {
    private val origin = "https://phim.lvn123.site"

    private fun film() = JSONObject()
        .put("id", "naruto-shippuden.a123")
        .put("source", "avs")
        .put("title", "Naruto Shippuden")
        .put("poster", "https://cdn1.lvn123.site/poster.jpg")
        .put("banner", "")
        .put("genres", JSONArray().put(JSONObject().put("slug", "hanh-dong").put("name", "Hành Động")))

    private fun hlsStream() = JSONObject()
        .put("kind", "hls")
        .put("url", "$origin/api/playlist.m3u8?url=abc")
        .put("adFilter", false)

    private fun request(stream: JSONObject = hlsStream()) = JSONObject()
        .put("requestId", "req-1")
        .put("film", film())
        .put("episode", JSONObject().put("slug", "tap-01").put("name", "Tập 01"))
        .put("title", "Naruto Shippuden - Tập 01")
        .put("poster", "https://cdn1.lvn123.site/poster.jpg")
        .put("startAt", 754.5)
        .put("autoNext", true)
        .put("next", JSONObject().put("slug", "tap-02").put("name", "Tập 02"))
        .put("stream", stream)

    private fun play(request: JSONObject): String =
        JSONObject().put("type", "play").put("request", request).toString()

    @Test
    fun helloIsRecognised() {
        assertSame(BridgeMessage.Hello, BridgeProtocol.parseMessage("""{"type":"hello"}""", origin))
    }

    @Test
    fun unknownOrMalformedMessagesAreIgnored() {
        assertSame(BridgeMessage.Ignored, BridgeProtocol.parseMessage("""{"type":"bogus"}""", origin))
        assertSame(BridgeMessage.Ignored, BridgeProtocol.parseMessage("not json", origin))
        assertSame(BridgeMessage.Ignored, BridgeProtocol.parseMessage("[1,2]", origin))
        assertSame(BridgeMessage.Ignored, BridgeProtocol.parseMessage(null, origin))
        assertSame(BridgeMessage.Ignored, BridgeProtocol.parseMessage("{}", origin))
    }

    @Test
    fun hlsPlayRequestParses() {
        val message = BridgeProtocol.parseMessage(play(request()), origin) as BridgeMessage.Play
        val parsed = message.request
        assertEquals("req-1", parsed.requestId)
        assertEquals("naruto-shippuden.a123", parsed.film.id)
        assertEquals("avs", parsed.film.source)
        assertEquals(listOf(Genre("hanh-dong", "Hành Động")), parsed.film.genres)
        assertEquals(EpisodeRef("tap-01", "Tập 01"), parsed.episode)
        assertEquals("Naruto Shippuden - Tập 01", parsed.title)
        assertEquals("https://cdn1.lvn123.site/poster.jpg", parsed.poster)
        assertEquals(754.5, parsed.startAt!!, 0.0)
        assertTrue(parsed.autoNext)
        assertEquals(EpisodeRef("tap-02", "Tập 02"), parsed.next)
        assertEquals(StreamSpec.Hls("$origin/api/playlist.m3u8?url=abc", false), parsed.stream)
        // The player re-reads exactly what was validated.
        assertEquals(parsed, BridgeProtocol.parsePlayRequest(JSONObject(message.requestJson), origin))
    }

    @Test
    fun hdxPlayRequestParsesProxiedSoraSource() {
        val proxy = "/api/hdx?o=https%3A%2F%2Fabc123.sssrr.org" +
            "&pa=%2Fmp4%2F27621160%2F2%2F253594379%2F2097152&s=253594379&p=2097152"
        val source = JSONObject()
            .put("label", "720p")
            .put("height", 720)
            .put("codec", "h264")
            .put("size", 253594379L)
            .put("proxy", proxy)
        val stream = JSONObject()
            .put("kind", "hdx")
            .put("server", "HDX(ADS)")
            .put("sources", JSONArray().put(source))
            .put("defaultIndex", 0)
        val parsed = (BridgeProtocol.parseMessage(play(request(stream)), origin) as BridgeMessage.Play).request
        val hdx = parsed.stream as StreamSpec.Hdx
        assertEquals("HDX(ADS)", hdx.server)
        val sora = hdx.sources.single() as HdxSora
        assertEquals("https://abc123.sssrr.org", sora.origin)
        assertEquals("/mp4/27621160/2/253594379/2097152", sora.path)
    }

    @Test
    fun unsafeStreamIsRefusedWithTheRequestId() {
        val stream = hlsStream().put("url", "http://evil.example/playlist.m3u8")
        val message = BridgeProtocol.parseMessage(play(request(stream)), origin) as BridgeMessage.Invalid
        assertEquals("req-1", message.requestId)
        assertTrue(message.message.startsWith("Yêu cầu phát không hợp lệ"))
    }

    @Test
    fun unknownStreamKindIsRefused() {
        val stream = JSONObject().put("kind", "dash").put("url", "$origin/x.mpd")
        assertTrue(BridgeProtocol.parseMessage(play(request(stream)), origin) is BridgeMessage.Invalid)
    }

    @Test
    fun filmMustHaveAValidIdAndSource() {
        val badId = request().put("film", film().put("id", "../etc/passwd"))
        assertTrue(BridgeProtocol.parseMessage(play(badId), origin) is BridgeMessage.Invalid)
        val badSource = request().put("film", film().put("source", "other"))
        assertTrue(BridgeProtocol.parseMessage(play(badSource), origin) is BridgeMessage.Invalid)
        val noFilm = request().apply { remove("film") }
        assertTrue(BridgeProtocol.parseMessage(play(noFilm), origin) is BridgeMessage.Invalid)
    }

    @Test
    fun missingRequestIdIsRefusedWithoutId() {
        val message = BridgeProtocol.parseMessage(play(request().apply { remove("requestId") }), origin)
        assertNull((message as BridgeMessage.Invalid).requestId)
        val noRequest = BridgeProtocol.parseMessage("""{"type":"play"}""", origin) as BridgeMessage.Invalid
        assertNull(noRequest.requestId)
    }

    @Test
    fun episodeNeedsASlug() {
        val noSlug = request().put("episode", JSONObject().put("slug", "").put("name", "Tập 1"))
        assertTrue(BridgeProtocol.parseMessage(play(noSlug), origin) is BridgeMessage.Invalid)
        val noName = request().put("episode", JSONObject().put("slug", "tap-01"))
        val parsed = (BridgeProtocol.parseMessage(play(noName), origin) as BridgeMessage.Play).request
        assertEquals(EpisodeRef("tap-01", "tap-01"), parsed.episode)
    }

    @Test
    fun filmIsNormalisedForTheProgressApi() {
        val genres = JSONArray()
        repeat(12) { genres.put(JSONObject().put("slug", "g$it").put("name", "Genre $it")) }
        genres.put(JSONObject().put("slug", "").put("name", "empty slug"))
        val film = film()
            .put("title", "x".repeat(400))
            .put("poster", "http://insecure.example/p.jpg")
            .put("banner", "https://cdn1.lvn123.site/with space.jpg")
            .put("genres", JSONArray().put("not an object").also { array ->
                for (i in 0 until genres.length()) array.put(genres.get(i))
            })
        val parsed = (BridgeProtocol.parseMessage(play(request().put("film", film)), origin) as BridgeMessage.Play).request
        assertEquals(300, parsed.film.title.length)
        assertEquals("", parsed.film.poster)
        assertEquals("", parsed.film.banner)
        assertEquals(10, parsed.film.genres.size)
        assertEquals("g0", parsed.film.genres.first().slug)
        val json = parsed.film.toJson()
        assertEquals(10, json.getJSONArray("genres").length())
        assertEquals("avs", json.getString("source"))
    }

    @Test
    fun optionalFieldsFallBackSafely() {
        val req = request()
            .put("startAt", -5)
            .put("poster", "javascript:alert(1)")
            .put("autoNext", "yes")
            .put("next", JSONObject().put("name", "no slug"))
            .put("title", "   ")
        val parsed = (BridgeProtocol.parseMessage(play(req), origin) as BridgeMessage.Play).request
        assertNull(parsed.startAt)
        assertNull(parsed.poster)
        assertFalse(parsed.autoNext)
        assertNull(parsed.next)
        assertEquals("Naruto Shippuden", parsed.title)

        val nulls = request().put("startAt", JSONObject.NULL).put("next", JSONObject.NULL).put("poster", JSONObject.NULL)
        val parsedNulls = (BridgeProtocol.parseMessage(play(nulls), origin) as BridgeMessage.Play).request
        assertNull(parsedNulls.startAt)
        assertNull(parsedNulls.next)
        assertNull(parsedNulls.poster)
    }

    @Test
    fun repliesMatchTheContract() {
        val hello = JSONObject(BridgeProtocol.hello("1.0.0"))
        assertEquals("hello", hello.getString("type"))
        assertEquals("1.0.0", hello.getString("version"))
        assertEquals("player", hello.getJSONArray("features").getString(0))

        val opened = JSONObject(BridgeProtocol.playerOpened("req-1"))
        assertEquals("player-opened", opened.getString("type"))
        assertEquals("req-1", opened.getString("requestId"))

        val closed = JSONObject(BridgeProtocol.playerClosed("req-1", 12.34567, Double.NaN, ended = true, next = false))
        assertEquals("player-closed", closed.getString("type"))
        assertEquals("req-1", closed.getString("requestId"))
        assertEquals(12.346, closed.getDouble("position"), 0.0)
        assertEquals(0.0, closed.getDouble("duration"), 0.0)
        assertTrue(closed.getBoolean("ended"))
        assertFalse(closed.getBoolean("next"))

        val error = JSONObject(BridgeProtocol.playerError(null, "lỗi"))
        assertEquals("player-error", error.getString("type"))
        assertTrue(error.isNull("requestId"))
        assertEquals("lỗi", error.getString("message"))
    }

    @Test
    fun userAgentSuffixNamesTheApp() {
        assertEquals(" AnimoraApp/1.0.0", BridgeProtocol.userAgentSuffix("1.0.0"))
    }
}

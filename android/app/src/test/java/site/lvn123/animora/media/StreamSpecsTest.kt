package site.lvn123.animora.media

import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test

class StreamSpecsTest {
    private val site = "https://phim.lvn123.site"
    private val wholeFileUrl = "https://pxqg0b5k1i0.sssrr.org/f/0/0/792074bbfdcc6117d941d20f34aa4.647632531.5"
    private val proxy =
        "/api/hdx?o=https%3A%2F%2Fgi7owxbf32.sssrr.org&pa=%2Fmp4%2F27621160%2F2%2F253594379%2F2097152&s=253594379&p=2097152"

    private fun wholeFileJson(
        url: String = wholeFileUrl,
        size: Long = 647_632_531,
        partSize: Long = 324_009_984,
        key: String = "1dc16b5aceec6a7e9f7b51b235b1149b",
        codec: String = "h264",
    ) = """{"label":"1080p","height":1080,"codec":"$codec","size":$size,"part_size":$partSize,
        |"url":"$url","key":"$key","encrypted_head":65536}""".trimMargin()

    private fun proxyJson(proxy: String = this.proxy, size: Long = 253_594_379, codec: String = "av1") =
        """{"label":"720p","height":720,"codec":"$codec","size":$size,"proxy":"$proxy"}"""

    private fun hdx(vararg sources: String, defaultIndex: String = "0") = JSONObject(
        """{"kind":"hdx","server":"HDX(ADS)","sources":[${sources.joinToString(",")}],"defaultIndex":$defaultIndex}""",
    )

    private fun hls(url: String, adFilter: String = "false") =
        JSONObject("""{"kind":"hls","url":"$url","adFilter":$adFilter}""")

    private fun parse(stream: JSONObject) = StreamSpecs.parse(stream, site)

    private fun assertRejected(stream: JSONObject) {
        assertThrows(IllegalArgumentException::class.java) { parse(stream) }
    }

    @Test
    fun acceptsAbsoluteHttpsPlaylists() {
        val du = "https://phim.lvn123.site/api/playlist.m3u8?url=https%3A%2F%2Fanimevietsub.mx%2Fphim%2Fa-1%2Ftap-01-2.html"
        assertEquals(StreamSpec.Hls(du, false), parse(hls(du)))
        val kk = "https://s4.phim1280.tv/20250101/abc/index.m3u8"
        assertEquals(StreamSpec.Hls(kk, true), parse(hls(kk, "true")))
    }

    @Test
    fun rejectsUnsafePlaylists() {
        assertRejected(hls("http://phim.lvn123.site/api/playlist.m3u8"))
        assertRejected(hls("/api/playlist.m3u8?url=x"))
        assertRejected(hls("//phim.lvn123.site/api/playlist.m3u8"))
        assertRejected(hls("https://user:pass@phim.lvn123.site/api/playlist.m3u8"))
        assertRejected(hls("https://user@phim.lvn123.site/api/playlist.m3u8"))
        assertRejected(hls("javascript:alert(1)"))
        assertRejected(hls("https:///index.m3u8"))
        assertRejected(hls("https://phim.lvn123.site/a b.m3u8"))
        assertRejected(JSONObject("""{"kind":"hls","url":"https://phim.lvn123.site/a.m3u8"}"""))
        assertRejected(JSONObject("""{"kind":"hls","url":"https://phim.lvn123.site/a.m3u8","adFilter":"yes"}"""))
        assertRejected(JSONObject("""{"kind":"dash","url":"https://phim.lvn123.site/a.mpd"}"""))
        assertRejected(JSONObject("{}"))
    }

    @Test
    fun acceptsTheEngineWholeFileShape() {
        val spec = parse(hdx(wholeFileJson())) as StreamSpec.Hdx
        assertEquals("HDX(ADS)", spec.server)
        assertEquals(0, spec.defaultIndex)
        assertEquals(
            listOf(
                HdxWholeFile(
                    label = "1080p",
                    height = 1080,
                    codec = "h264",
                    size = 647_632_531,
                    partSize = 324_009_984,
                    url = wholeFileUrl,
                    keyHex = "1dc16b5aceec6a7e9f7b51b235b1149b",
                    encryptedHead = 65_536,
                ),
            ),
            spec.sources,
        )
    }

    @Test
    fun acceptsTheEngineProxyShape() {
        val expected = HdxSora(
            label = "720p",
            height = 720,
            codec = "av1",
            size = 253_594_379,
            origin = "https://gi7owxbf32.sssrr.org",
            path = "/mp4/27621160/2/253594379/2097152",
            chunk = 2_097_152,
        )
        assertEquals(listOf<HdxSource>(expected), (parse(hdx(proxyJson())) as StreamSpec.Hdx).sources)
        val absolute = parse(hdx(proxyJson(proxy = "$site$proxy"))) as StreamSpec.Hdx
        assertEquals(listOf<HdxSource>(expected), absolute.sources)
    }

    @Test
    fun keepsSourceOrderUnknownCodecsAndClampsTheDefaultIndex() {
        val sources = arrayOf(wholeFileJson(codec = "av1"), proxyJson(codec = "vp10-experimental"))
        val spec = parse(hdx(*sources, defaultIndex = "1")) as StreamSpec.Hdx
        assertEquals(listOf("av1", "vp10-experimental"), spec.sources.map { it.codec })
        assertTrue(spec.sources[0] is HdxWholeFile)
        assertTrue(spec.sources[1] is HdxSora)
        assertEquals(1, spec.defaultIndex)
        assertEquals(1, (parse(hdx(*sources, defaultIndex = "7")) as StreamSpec.Hdx).defaultIndex)
        assertEquals(0, (parse(hdx(*sources, defaultIndex = "-3")) as StreamSpec.Hdx).defaultIndex)
        assertEquals(1, (parse(hdx(*sources, defaultIndex = "1.9")) as StreamSpec.Hdx).defaultIndex)
        assertEquals(0, (parse(hdx(*sources, defaultIndex = "null")) as StreamSpec.Hdx).defaultIndex)
    }

    @Test
    fun rejectsForeignHosts() {
        assertRejected(hdx(wholeFileJson(url = "https://evil.example/f/0/0/792074bbfdcc6117d941d20f34aa4.647632531.5")))
        assertRejected(
            hdx(wholeFileJson(url = "https://pxqg0b5k1i0.sssrr.org.evil.example/f/792074bbfdcc6117d941d20f34aa4.647632531.5")),
        )
        assertRejected(hdx(proxyJson(proxy = proxy.replace("gi7owxbf32.sssrr.org", "evil.example"))))
        assertRejected(hdx(proxyJson(proxy = proxy.replace("gi7owxbf32.sssrr.org", "gi7owxbf32.sssrr.org%2Fx"))))
        assertRejected(hdx(proxyJson(proxy = "https://evil.example$proxy")))
        assertRejected(hdx(proxyJson(proxy = "//evil.example$proxy")))
        assertRejected(hdx(proxyJson(proxy = proxy.replace("/api/hdx?", "/api/other?"))))
    }

    @Test
    fun rejectsPlainHttp() {
        assertRejected(hdx(wholeFileJson(url = wholeFileUrl.replace("https://", "http://"))))
        assertRejected(hdx(proxyJson(proxy = proxy.replace("https%3A", "http%3A"))))
    }

    @Test
    fun rejectsABadChunk() {
        assertRejected(hdx(proxyJson(proxy = proxy.replace("&p=2097152", "&p=1048576"))))
        assertRejected(
            hdx(proxyJson(proxy = proxy.replace("%2F2097152", "%2F1048576").replace("&p=2097152", "&p=1048576"))),
        )
        assertRejected(hdx(proxyJson(proxy = proxy.replace("&p=2097152", ""))))
        assertRejected(hdx(proxyJson(proxy = proxy.replace("%2Fmp4%2F", "%2Fmp3%2F"))))
        assertRejected(hdx(proxyJson(proxy = proxy.replace("%2F27621160%2F", "%2F2762x160%2F"))))
    }

    @Test
    fun rejectsASizeMismatch() {
        assertRejected(hdx(wholeFileJson(size = 647_632_530, partSize = 324_009_984)))
        assertRejected(hdx(wholeFileJson(partSize = 647_632_532)))
        assertRejected(hdx(wholeFileJson(partSize = 0)))
        assertRejected(hdx(proxyJson(size = 253_594_378)))
        assertRejected(hdx(proxyJson(proxy = proxy.replace("&s=253594379", "&s=253594378"))))
    }

    @Test
    fun rejectsAKeyThatDoesNotOpenTheFile() {
        assertRejected(hdx(wholeFileJson(key = "00000000000000000000000000000000")))
        assertRejected(hdx(wholeFileJson(key = "1DC16B5ACEEC6A7E9F7B51B235B1149B")))
    }

    @Test
    fun rejectsMalformedSourceLists() {
        assertRejected(JSONObject("""{"kind":"hdx","server":"HDX","sources":[],"defaultIndex":0}"""))
        assertRejected(JSONObject("""{"kind":"hdx","server":"HDX","defaultIndex":0}"""))
        assertRejected(JSONObject("""{"kind":"hdx","sources":[${proxyJson()}],"defaultIndex":0}"""))
        assertRejected(hdx("1"))
        assertRejected(hdx(proxyJson().replace("\"height\":720", "\"height\":\"720\"")))
        assertRejected(hdx(proxyJson().replace("\"size\":253594379", "\"size\":253594379.5")))
        assertRejected(hdx(proxyJson().replace("\"label\":\"720p\"", "\"label\":null")))
        assertRejected(hdx(wholeFileJson().replace("\"encrypted_head\":65536", "\"encrypted_head\":0")))
    }

    @Test
    fun onlyStorageHostWholeFilesPass() {
        val size = 647_632_531L
        assertTrue(StreamSpecs.wholeFileSourceOk(wholeFileUrl, size, size))
        assertTrue(StreamSpecs.wholeFileSourceOk(wholeFileUrl, size, 2_097_152))
        assertFalse(StreamSpecs.wholeFileSourceOk(wholeFileUrl, size - 1, size - 1))
        assertFalse(StreamSpecs.wholeFileSourceOk(wholeFileUrl, size, 0))
        assertFalse(StreamSpecs.wholeFileSourceOk(wholeFileUrl, size, size + 1))
        assertFalse(StreamSpecs.wholeFileSourceOk(wholeFileUrl, 0, 0))
        for (url in listOf(
            "http://pxqg0b5k1i0.sssrr.org/f/0/0/792074bbfdcc6117d941d20f34aa4.647632531.5",
            "https://evil.example/f/0/0/792074bbfdcc6117d941d20f34aa4.647632531.5",
            "https://pxqg0b5k1i0.sssrr.org.evil.example/f/792074bbfdcc6117d941d20f34aa4.647632531.5",
            "https://a-b.sssrr.org/f/792074bbfdcc6117d941d20f34aa4.647632531.5",
            "https://.sssrr.org/f/792074bbfdcc6117d941d20f34aa4.647632531.5",
            "https://x@pxqg0b5k1i0.sssrr.org/f/792074bbfdcc6117d941d20f34aa4.647632531.5",
            "https://pxqg0b5k1i0.sssrr.org:8443/f/792074bbfdcc6117d941d20f34aa4.647632531.5",
            "https://pxqg0b5k1i0.sssrr.org/f/../792074bbfdcc6117d941d20f34aa4.647632531.5",
            "https://pxqg0b5k1i0.sssrr.org/f/792074bbfdcc6117d941d20f34aa4.647632531.5?x=1",
            "https://pxqg0b5k1i0.sssrr.org/f/792074bbfdcc6117d941d20f34aa4.647632531.5#x",
            "https://pxqg0b5k1i0.sssrr.org/f/0/0/647632531.5/name.mp4",
            "https://pxqg0b5k1i0.sssrr.org",
        )) {
            assertFalse(url, StreamSpecs.wholeFileSourceOk(url, size, size))
        }
        assertFalse(StreamSpecs.wholeFileSourceOk("https://pxqg0b5k1i0.sssrr.org/f/0/0/a.1.5", 8_000_000_001, 8_000_000_001))
    }

    @Test
    fun onlyStorageHostSoraFilesPass() {
        val path = "/mp4/27621160/2/253594379/2097152"
        assertTrue(StreamSpecs.hdxParamsOk("https://gi7owxbf32.sssrr.org", path, 253_594_379, 2_097_152))
        assertFalse(StreamSpecs.hdxParamsOk("https://gi7owxbf32.sssrr.org/", path, 253_594_379, 2_097_152))
        assertFalse(StreamSpecs.hdxParamsOk("https://gi7owxbf32.sssrr.org:443", path, 253_594_379, 2_097_152))
        assertFalse(StreamSpecs.hdxParamsOk("https://g-i.sssrr.org", path, 253_594_379, 2_097_152))
        assertFalse(StreamSpecs.hdxParamsOk("https://gi7owxbf32.sssrr.org", "$path/", 253_594_379, 2_097_152))
        assertFalse(StreamSpecs.hdxParamsOk("https://gi7owxbf32.sssrr.org", path, 253_594_378, 2_097_152))
        val small = "/mp4/27621160/2/1000/2097152"
        assertFalse(StreamSpecs.hdxParamsOk("https://gi7owxbf32.sssrr.org", small, 1_000, 2_097_152))
        val huge = "/mp4/27621160/2/8000000001/2097152"
        assertFalse(StreamSpecs.hdxParamsOk("https://gi7owxbf32.sssrr.org", huge, 8_000_000_001, 2_097_152))
    }

    @Test
    fun proxyQueriesArePercentDecodedLikeTheEngine() {
        assertEquals("https://a.b/c d+e", StreamSpecs.percentDecode("https%3A%2F%2Fa.b%2Fc+d%2Be"))
        assertEquals("100%", StreamSpecs.percentDecode("100%"))
        assertEquals("%zz", StreamSpecs.percentDecode("%zz"))
        assertEquals("2", StreamSpecs.queryParam("p=2&p=3", "p"))
        assertEquals(null, StreamSpecs.queryParam("pa=2", "p"))
    }
}

package site.lvn123.animora.player

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import site.lvn123.animora.bridge.EpisodeRef
import site.lvn123.animora.bridge.FilmRef
import site.lvn123.animora.bridge.Genre
import site.lvn123.animora.presence.WatchingState

class ReportBodiesTest {
    private val film = FilmRef(
        id = "one-piece.a1",
        source = "avs",
        title = "One Piece",
        poster = "https://cdn1.lvn123.site/p.jpg",
        banner = "",
        genres = listOf(Genre("phieu-luu", "Phiêu Lưu")),
    )

    private fun state(
        filmId: String = "one-piece.a1",
        filmTitle: String = "One Piece",
        posterUrl: String? = "https://cdn1.lvn123.site/p.jpg",
        episodeSlug: String = "tap-1000",
        episodeName: String = "Tập 1000",
        position: Double = 61.25,
        duration: Double = 1440.0,
        playing: Boolean = true,
    ) = WatchingState(filmId, filmTitle, posterUrl, episodeSlug, episodeName, position, duration, playing)

    @Test
    fun progressBodyCarriesFilmEpisodeAndTimes() {
        val body = ReportBodies.progress(film, EpisodeRef("tap-1000", "Tập 1000"), 61.2504, 1440.0)
        val filmJson = body.getJSONObject("film")
        assertEquals("one-piece.a1", filmJson.getString("id"))
        assertEquals("avs", filmJson.getString("source"))
        assertEquals("One Piece", filmJson.getString("title"))
        assertEquals("https://cdn1.lvn123.site/p.jpg", filmJson.getString("poster"))
        assertEquals("", filmJson.getString("banner"))
        assertEquals("phieu-luu", filmJson.getJSONArray("genres").getJSONObject(0).getString("slug"))
        assertEquals("tap-1000", body.getJSONObject("episode").getString("slug"))
        assertEquals("Tập 1000", body.getJSONObject("episode").getString("name"))
        assertEquals(61.25, body.getDouble("position"), 0.0)
        assertEquals(1440.0, body.getDouble("duration"), 0.0)
    }

    @Test
    fun progressBodyClipsEpisodeAndSanitisesTimes() {
        val body = ReportBodies.progress(film, EpisodeRef("s".repeat(250), "n".repeat(350)), -3.0, Double.POSITIVE_INFINITY)
        assertEquals(200, body.getJSONObject("episode").getString("slug").length)
        assertEquals(300, body.getJSONObject("episode").getString("name").length)
        assertEquals(0.0, body.getDouble("position"), 0.0)
        assertEquals(0.0, body.getDouble("duration"), 0.0)
    }

    @Test
    fun presenceBodyMatchesTheContract() {
        val body = ReportBodies.presence(state())
        assertEquals("one-piece.a1", body.getString("film_id"))
        assertEquals("One Piece", body.getString("film_title"))
        assertEquals("https://cdn1.lvn123.site/p.jpg", body.getString("film_poster"))
        assertEquals("tap-1000", body.getString("episode_slug"))
        assertEquals("Tập 1000", body.getString("episode_name"))
        assertEquals(61.25, body.getDouble("position"), 0.0)
        assertEquals(1440.0, body.getDouble("duration"), 0.0)
        assertTrue(body.getBoolean("playing"))
        assertEquals(8, body.length())
    }

    @Test
    fun presenceBodyClipsToTheEngineLimits() {
        val body = ReportBodies.presence(
            state(
                filmId = "f".repeat(170),
                filmTitle = "t".repeat(250),
                posterUrl = "https://cdn1.lvn123.site/" + "p".repeat(600),
                episodeSlug = "e".repeat(170),
                episodeName = "n".repeat(130),
                playing = false,
            ),
        )
        assertEquals(160, body.getString("film_id").length)
        assertEquals(200, body.getString("film_title").length)
        assertEquals("", body.getString("film_poster"))
        assertEquals(160, body.getString("episode_slug").length)
        assertEquals(120, body.getString("episode_name").length)
        assertFalse(body.getBoolean("playing"))
    }

    @Test
    fun presenceBodyCountsCodePointsAndFillsEmptyNames() {
        // 130 two-unit code points: the limit is 120 characters as the engine counts them.
        val emoji = "\uD83C\uDF38".repeat(130)
        val body = ReportBodies.presence(state(episodeName = emoji, filmTitle = "  ", posterUrl = null))
        val name = body.getString("episode_name")
        assertEquals(120, name.codePointCount(0, name.length))
        assertEquals("one-piece.a1", body.getString("film_title"))
        assertEquals("", body.getString("film_poster"))

        val noName = ReportBodies.presence(state(episodeName = ""))
        assertEquals("tap-1000", noName.getString("episode_name"))
    }

    @Test
    fun presenceBodyRejectsNonHttpsPosters() {
        assertEquals("", ReportBodies.presence(state(posterUrl = "http://cdn1.lvn123.site/p.jpg")).getString("film_poster"))
        assertEquals("", ReportBodies.presence(state(posterUrl = "data:image/png;base64,AAAA")).getString("film_poster"))
    }

    @Test
    fun presenceBodySanitisesTimes() {
        val body = ReportBodies.presence(state(position = Double.NaN, duration = -1.0))
        assertEquals(0.0, body.getDouble("position"), 0.0)
        assertEquals(0.0, body.getDouble("duration"), 0.0)
    }
}

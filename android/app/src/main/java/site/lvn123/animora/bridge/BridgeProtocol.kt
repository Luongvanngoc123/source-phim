package site.lvn123.animora.bridge

import org.json.JSONArray
import org.json.JSONException
import org.json.JSONObject
import site.lvn123.animora.media.StreamSpec
import site.lvn123.animora.media.StreamSpecs

data class EpisodeRef(val slug: String, val name: String) {
    fun toJson(): JSONObject = JSONObject().put("slug", slug).put("name", name)
}

data class Genre(val slug: String, val name: String)

/** The account API's FilmRef, normalised so the engine's `validate_film` accepts it. */
data class FilmRef(
    val id: String,
    val source: String,
    val title: String,
    val poster: String,
    val banner: String,
    val genres: List<Genre>,
) {
    fun toJson(): JSONObject {
        val genreArray = JSONArray()
        genres.forEach { genreArray.put(JSONObject().put("slug", it.slug).put("name", it.name)) }
        return JSONObject()
            .put("id", id)
            .put("source", source)
            .put("title", title)
            .put("poster", poster)
            .put("banner", banner)
            .put("genres", genreArray)
    }
}

/** A skip-intro/recap/outro segment on the playback timeline, in seconds. */
data class SkipSegment(val type: String, val start: Double, val end: Double)

data class PlayRequest(
    val requestId: String,
    val film: FilmRef,
    val episode: EpisodeRef,
    val title: String,
    val poster: String?,
    val startAt: Double?,
    val autoNext: Boolean,
    val next: EpisodeRef?,
    val stream: StreamSpec,
    val skipSegments: List<SkipSegment>,
    val autoSkip: Boolean,
)

sealed interface BridgeMessage {
    data object Hello : BridgeMessage

    /** [requestJson] is the validated request as the page sent it; the player re-reads it. */
    data class Play(val request: PlayRequest, val requestJson: String) : BridgeMessage

    /** A `play` the app refuses; answered with `player-error`. */
    data class Invalid(val requestId: String?, val message: String) : BridgeMessage

    /** Not a message for this bridge (unknown type, not JSON, too large): no reply. */
    data object Ignored : BridgeMessage
}

/** The JSON messages exchanged with the page's `window.AnimoraNative`. */
object BridgeProtocol {
    const val OBJECT_NAME = "AnimoraNative"
    val FEATURES: List<String> = listOf("player")

    private const val MAX_MESSAGE_CHARS = 512 * 1024
    private const val MAX_REQUEST_ID = 128
    private const val MAX_FILM_ID = 200
    private const val MAX_TITLE = 300
    private const val MAX_SLUG = 200
    private const val MAX_NAME = 300
    private const val MAX_GENRES = 10
    private const val MAX_FILM_URL_BYTES = 500
    private const val MAX_POSTER_CHARS = 512
    private const val MAX_SKIP_SEGMENTS = 16

    fun userAgentSuffix(versionName: String): String = " AnimoraApp/$versionName"

    fun parseMessage(text: String?, siteOrigin: String): BridgeMessage {
        if (text == null || text.length > MAX_MESSAGE_CHARS) return BridgeMessage.Ignored
        val message = try {
            JSONObject(text)
        } catch (ignored: JSONException) {
            return BridgeMessage.Ignored
        }
        return when (message.opt("type")) {
            "hello" -> BridgeMessage.Hello
            "play" -> {
                val request = message.opt("request") as? JSONObject
                    ?: return BridgeMessage.Invalid(null, invalidMessage("thiếu request"))
                try {
                    BridgeMessage.Play(parsePlayRequest(request, siteOrigin), request.toString())
                } catch (error: IllegalArgumentException) {
                    BridgeMessage.Invalid(requestIdOf(request), invalidMessage(error.message))
                }
            }
            else -> BridgeMessage.Ignored
        }
    }

    /** @throws IllegalArgumentException when the request is malformed or unsafe. */
    fun parsePlayRequest(request: JSONObject, siteOrigin: String): PlayRequest {
        val requestId = requestIdOf(request) ?: throw IllegalArgumentException("requestId")
        val film = parseFilm(request.opt("film") as? JSONObject ?: throw IllegalArgumentException("film"))
        val episode = parseEpisode(request.opt("episode")) ?: throw IllegalArgumentException("episode")
        val title = (request.opt("title") as? String)?.trim()?.takeIf { it.isNotEmpty() }
            ?.let { Limits.clip(it, MAX_TITLE) }
            ?: film.title.ifEmpty { film.id }
        val poster = (request.opt("poster") as? String)?.trim()
            ?.takeIf { Limits.isHttpsUrl(it) && it.length <= MAX_POSTER_CHARS }
        val startAt = (request.opt("startAt") as? Number)?.toDouble()?.takeIf { it.isFinite() && it >= 0.0 }
        val autoNext = request.opt("autoNext") == true
        val next = request.opt("next").let { if (it == null || it == JSONObject.NULL) null else parseEpisode(it) }
        val streamJson = request.opt("stream") as? JSONObject ?: throw IllegalArgumentException("stream")
        val stream = StreamSpecs.parse(streamJson, siteOrigin)
        val skipSegments = parseSkipSegments(request.opt("skipSegments"))
        val autoSkip = request.opt("autoSkip") == true
        return PlayRequest(requestId, film, episode, title, poster, startAt, autoNext, next, stream, skipSegments, autoSkip)
    }

    private val SKIP_TYPES = setOf("intro", "recap", "outro")

    private fun parseSkipSegments(value: Any?): List<SkipSegment> {
        val array = value as? JSONArray ?: return emptyList()
        return (0 until array.length()).mapNotNull { index ->
            val segment = array.opt(index) as? JSONObject ?: return@mapNotNull null
            val type = (segment.opt("type") as? String)?.takeIf { it in SKIP_TYPES } ?: return@mapNotNull null
            val start = (segment.opt("start") as? Number)?.toDouble()?.takeIf { it.isFinite() && it >= 0.0 }
                ?: return@mapNotNull null
            val end = (segment.opt("end") as? Number)?.toDouble()?.takeIf { it.isFinite() && it > start }
                ?: return@mapNotNull null
            SkipSegment(type, start, end)
        }.take(MAX_SKIP_SEGMENTS)
    }

    fun hello(versionName: String, features: List<String> = FEATURES): String =
        JSONObject()
            .put("type", "hello")
            .put("version", versionName)
            .put("features", JSONArray(features))
            .toString()

    fun playerOpened(requestId: String): String =
        JSONObject().put("type", "player-opened").put("requestId", requestId).toString()

    fun playerClosed(requestId: String, position: Double, duration: Double, ended: Boolean, next: Boolean): String =
        JSONObject()
            .put("type", "player-closed")
            .put("requestId", requestId)
            .put("position", Limits.seconds(position))
            .put("duration", Limits.seconds(duration))
            .put("ended", ended)
            .put("next", next)
            .toString()

    fun playerError(requestId: String?, message: String): String =
        JSONObject()
            .put("type", "player-error")
            .put("requestId", requestId ?: JSONObject.NULL)
            .put("message", message)
            .toString()

    private fun invalidMessage(detail: String?): String =
        if (detail.isNullOrBlank()) "Yêu cầu phát không hợp lệ" else "Yêu cầu phát không hợp lệ: $detail"

    private fun requestIdOf(request: JSONObject): String? =
        (request.opt("requestId") as? String)?.takeIf { id ->
            id.isNotEmpty() && id.length <= MAX_REQUEST_ID && id.none { it.isISOControl() }
        }

    private fun parseFilm(film: JSONObject): FilmRef {
        val id = (film.opt("id") as? String)?.takeIf(::validFilmId) ?: throw IllegalArgumentException("film.id")
        val source = when (film.opt("source")) {
            "avs" -> "avs"
            "kk" -> "kk"
            "mc" -> "mc"
            else -> throw IllegalArgumentException("film.source")
        }
        val title = Limits.clip((film.opt("title") as? String)?.trim().orEmpty(), MAX_TITLE)
        val genres = (film.opt("genres") as? JSONArray)?.let { array ->
            (0 until array.length()).mapNotNull { index ->
                val genre = array.opt(index) as? JSONObject ?: return@mapNotNull null
                val slug = (genre.opt("slug") as? String)?.takeIf { it.isNotEmpty() && Limits.length(it) <= MAX_SLUG }
                val name = (genre.opt("name") as? String)?.takeIf { it.isNotEmpty() && Limits.length(it) <= MAX_NAME }
                if (slug != null && name != null) Genre(slug, name) else null
            }.take(MAX_GENRES)
        }.orEmpty()
        return FilmRef(id, source, title, filmUrl(film.opt("poster")), filmUrl(film.opt("banner")), genres)
    }

    private fun parseEpisode(value: Any?): EpisodeRef? {
        val episode = value as? JSONObject ?: return null
        val slug = (episode.opt("slug") as? String)?.trim()
            ?.takeIf { it.isNotEmpty() && Limits.length(it) <= MAX_SLUG } ?: return null
        val name = (episode.opt("name") as? String)?.trim()?.takeIf { it.isNotEmpty() } ?: slug
        return EpisodeRef(slug, Limits.clip(name, MAX_NAME))
    }

    /** `bounded_url`: "" or an https URL of at most 500 bytes without whitespace or controls. */
    private fun filmUrl(value: Any?): String {
        val url = (value as? String)?.trim() ?: return ""
        return if (Limits.isHttpsUrl(url) && url.toByteArray(Charsets.UTF_8).size <= MAX_FILM_URL_BYTES) url else ""
    }

    /** `valid_film_id`. */
    private fun validFilmId(id: String): Boolean =
        id.isNotEmpty() && id.length <= MAX_FILM_ID &&
            id.all { it in 'a'..'z' || it in 'A'..'Z' || it in '0'..'9' || it == '_' || it == '.' || it == '-' }
}

/** Length limits as the engine counts them (Unicode scalar values). */
object Limits {
    fun length(text: String): Int = text.codePointCount(0, text.length)

    fun clip(text: String, max: Int): String =
        if (length(text) <= max) text else text.substring(0, text.offsetByCodePoints(0, max))

    /** An https URL with a host and no whitespace or control characters. */
    fun isHttpsUrl(text: String): Boolean =
        text.startsWith("https://") && text.length > "https://".length &&
            text.none { it.isWhitespace() || it.isISOControl() }

    /** A finite, non-negative number of seconds rounded to milliseconds; anything else is 0. */
    fun seconds(value: Double): Double =
        if (value.isFinite() && value > 0.0) Math.round(value * 1000.0) / 1000.0 else 0.0
}

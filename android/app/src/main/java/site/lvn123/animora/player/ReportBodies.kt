package site.lvn123.animora.player

import org.json.JSONObject
import site.lvn123.animora.bridge.EpisodeRef
import site.lvn123.animora.bridge.FilmRef
import site.lvn123.animora.bridge.Limits
import site.lvn123.animora.presence.WatchingState

/** Request bodies of the account API, trimmed to the engine's limits so they are never refused. */
object ReportBodies {
    private const val PROGRESS_SLUG = 200
    private const val PROGRESS_NAME = 300
    private const val PRESENCE_FILM_ID = 160
    private const val PRESENCE_FILM_TITLE = 200
    private const val PRESENCE_POSTER = 512
    private const val PRESENCE_EPISODE_SLUG = 160
    private const val PRESENCE_EPISODE_NAME = 120

    /** `PUT /api/me/progress`. */
    fun progress(film: FilmRef, episode: EpisodeRef, positionSec: Double, durationSec: Double): JSONObject {
        val slug = Limits.clip(episode.slug.trim(), PROGRESS_SLUG)
        val name = Limits.clip(episode.name.trim().ifEmpty { slug }, PROGRESS_NAME)
        return JSONObject()
            .put("film", film.toJson())
            .put("episode", JSONObject().put("slug", slug).put("name", name))
            .put("position", Limits.seconds(positionSec))
            .put("duration", Limits.seconds(durationSec))
    }

    /** `PUT /api/me/presence`. */
    fun presence(state: WatchingState): JSONObject {
        val filmId = Limits.clip(state.filmId.trim(), PRESENCE_FILM_ID)
        val episodeSlug = Limits.clip(state.episodeSlug.trim(), PRESENCE_EPISODE_SLUG)
        val poster = state.posterUrl?.trim()
            ?.takeIf { Limits.isHttpsUrl(it) && Limits.length(it) <= PRESENCE_POSTER }
            .orEmpty()
        return JSONObject()
            .put("film_id", filmId)
            .put("film_title", Limits.clip(state.filmTitle.trim().ifEmpty { filmId }, PRESENCE_FILM_TITLE))
            .put("film_poster", poster)
            .put("episode_slug", episodeSlug)
            .put("episode_name", Limits.clip(state.episodeName.trim().ifEmpty { episodeSlug }, PRESENCE_EPISODE_NAME))
            .put("position", Limits.seconds(state.positionSec))
            .put("duration", Limits.seconds(state.durationSec))
            .put("playing", state.playing)
    }
}

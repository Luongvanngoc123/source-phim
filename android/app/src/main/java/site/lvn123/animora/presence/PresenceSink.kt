package site.lvn123.animora.presence

/** What the native player is showing, as the presence sinks see it. */
data class WatchingState(
    val filmId: String,
    val filmTitle: String,
    val posterUrl: String?,
    val episodeSlug: String,
    val episodeName: String,
    val positionSec: Double,
    val durationSec: Double,
    val playing: Boolean,
)

/**
 * Receives the player's watching state. The player calls [update] every reporting tick and on
 * play/pause/seek, and [clear] once when it closes. Calls arrive on the player's reporting
 * thread, never the main thread.
 */
interface PresenceSink {
    fun update(state: WatchingState)
    fun clear()
}

object NoopPresenceSink : PresenceSink {
    override fun update(state: WatchingState) = Unit
    override fun clear() = Unit
}

object PresenceSinks {
    /** Replaced by the Discord Social SDK integration once it exists. */
    @Volatile
    var discord: PresenceSink = NoopPresenceSink
}

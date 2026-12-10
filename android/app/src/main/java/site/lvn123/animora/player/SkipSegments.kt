package site.lvn123.animora.player

import site.lvn123.animora.bridge.SkipSegment

/** Pure, unit-testable skip-segment lookup for the native player. */
object SkipSegments {
    /**
     * The first segment whose half-open interval `[start, end)` contains [positionSec], or null.
     * Start is inclusive so the button appears exactly when a segment begins; end is exclusive so
     * it disappears once playback reaches `end`.
     */
    fun segmentAt(positionSec: Double, segments: List<SkipSegment>): SkipSegment? =
        segments.firstOrNull { positionSec >= it.start && positionSec < it.end }
}

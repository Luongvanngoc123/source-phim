package site.lvn123.animora.media

data class RemovedAdBreak(val start: Double, val duration: Double)

data class AdFilterResult(val playlist: String, val removed: List<RemovedAdBreak>)

/** A port of `web/lib/adfilter.ts`: the same rules, the same output text, the same removed list. */
object AdFilter {
    private const val DISCONTINUITY = "#EXT-X-DISCONTINUITY"
    private const val EXTINF = "#EXTINF:"
    private const val MAX_AD_RUN_SECONDS = 120.0

    private val LINE_BREAK = Regex("\r?\n")
    /** What JavaScript's `Number.parseFloat` reads from the start of a string. */
    private val FLOAT_PREFIX = Regex("^[+-]?(?:Infinity|(?:\\d+\\.?\\d*|\\.\\d+)(?:[eE][+-]?\\d+)?)")

    private class Segment(
        val duration: Double,
        val directory: String,
        val extinfIndex: Int,
        val blockStart: Int,
        val blockEnd: Int,
        val timelineStart: Double,
    )

    private class State {
        var key: String? = null
        var map: String? = null
    }

    private class Run(
        val first: Int,
        val last: Int,
        val duration: Double,
        val start: Double,
        val directories: Set<String>,
    )

    internal fun uriDirectory(uri: String): String {
        val cut = uri.indexOfFirst { it == '?' || it == '#' }
        val withoutQuery = if (cut < 0) uri else uri.substring(0, cut)
        val slash = withoutQuery.lastIndexOf('/')
        return if (slash < 0) "." else withoutQuery.substring(0, slash).ifEmpty { "/" }
    }

    internal fun parseFloat(text: String): Double {
        val match = FLOAT_PREFIX.find(text.trimStart()) ?: return Double.NaN
        val value = match.value
        return when {
            value.endsWith("Infinity") -> if (value.startsWith("-")) Double.NEGATIVE_INFINITY else Double.POSITIVE_INFINITY
            else -> value.toDouble()
        }
    }

    private fun isMasterPlaylist(lines: List<String>): Boolean =
        lines.any {
            it.startsWith("#EXT-X-STREAM-INF:") ||
                it.startsWith("#EXT-X-I-FRAME-STREAM-INF:") ||
                it.startsWith("#EXT-X-MEDIA:")
        }

    private fun parseSegments(lines: List<String>): List<Segment> {
        val segments = ArrayList<Segment>()
        var previousUriIndex = -1
        var timelineStart = 0.0
        var index = 0
        while (index < lines.size) {
            val line = lines[index]
            if (!line.startsWith(EXTINF)) {
                index += 1
                continue
            }
            val duration = parseFloat(line.substring(EXTINF.length).substringBefore(','))
            val uriIndex = index + 1
            val uri = lines.getOrNull(uriIndex)
            if (!duration.isFinite() || uri == null || uri.startsWith("#")) {
                index += 1
                continue
            }
            segments += Segment(
                duration = duration,
                directory = uriDirectory(uri),
                extinfIndex = index,
                blockStart = if (previousUriIndex < 0) index else previousUriIndex + 1,
                blockEnd = uriIndex + 1,
                timelineStart = timelineStart,
            )
            timelineStart += duration
            previousUriIndex = uriIndex
            index = uriIndex + 1
        }
        return segments
    }

    private fun updateState(lines: List<String>, state: State) {
        for (line in lines) {
            if (line.startsWith("#EXT-X-KEY:")) {
                state.key = line
            } else if (line.startsWith("#EXT-X-MAP:")) {
                state.map = line
            }
        }
    }

    private fun isStateTag(line: String) = line.startsWith("#EXT-X-KEY:") || line.startsWith("#EXT-X-MAP:")

    private fun blockAfterRemoval(block: List<String>, state: State): List<String> {
        val withoutBreakState = block.filterTo(ArrayList()) { it != DISCONTINUITY && !isStateTag(it) }
        val segmentIndex = withoutBreakState.indexOfFirst { it.startsWith(EXTINF) }
        val insertion = if (segmentIndex < 0) withoutBreakState.size else segmentIndex
        val tags = arrayListOf(DISCONTINUITY)
        state.key?.let(tags::add)
        state.map?.let(tags::add)
        withoutBreakState.addAll(insertion, tags)
        return withoutBreakState
    }

    /** Remove short, discontinuity-delimited URI-directory runs that are not film content. */
    fun stripAdBreaks(playlist: String): AdFilterResult {
        val unchanged = AdFilterResult(playlist, emptyList())
        val lines = playlist.split(LINE_BREAK)
        if (isMasterPlaylist(lines)) return unchanged

        val segments = parseSegments(lines)
        if (segments.isEmpty() || DISCONTINUITY !in lines) return unchanged

        val durations = LinkedHashMap<String, Double>()
        for (segment in segments) {
            durations[segment.directory] = (durations[segment.directory] ?: 0.0) + segment.duration
        }
        // A stable sort, like JavaScript's: the first directory wins a tie.
        val filmDirectory = durations.entries.sortedByDescending { it.value }.first().key

        val runs = ArrayList<Run>()
        var first = 0
        for (index in 1..segments.size) {
            val startsRun = index < segments.size &&
                lines.subList(segments[index].blockStart, segments[index].extinfIndex).contains(DISCONTINUITY)
            if (!startsRun && index < segments.size) continue
            val run = segments.subList(first, index)
            runs += Run(
                first = first,
                last = index - 1,
                duration = run.fold(0.0) { total, segment -> total + segment.duration },
                start = run[0].timelineStart,
                directories = run.mapTo(LinkedHashSet()) { it.directory },
            )
            first = index
        }

        val removedRuns = runs.filter { run ->
            run.directories.all { it != filmDirectory } && run.duration <= MAX_AD_RUN_SECONDS
        }
        val totalDuration = segments.fold(0.0) { total, segment -> total + segment.duration }
        val removedDuration = removedRuns.fold(0.0) { total, run -> total + run.duration }
        if (removedRuns.isEmpty() || removedDuration > totalDuration / 5) return unchanged

        val removedIndexes = HashSet<Int>()
        for (run in removedRuns) {
            for (index in run.first..run.last) removedIndexes += index
        }

        val output = ArrayList(lines.subList(0, segments[0].blockStart))
        val state = State()
        // A key or init section declared in the header stays in force until a segment replaces it.
        updateState(output, state)
        var removedPending = false
        for ((index, segment) in segments.withIndex()) {
            val block = lines.subList(segment.blockStart, segment.blockEnd)
            updateState(block, state)
            if (index in removedIndexes) {
                removedPending = true
                continue
            }
            if (removedPending) {
                output += blockAfterRemoval(block, state)
                removedPending = false
            } else {
                output += block
            }
        }
        output += lines.subList(segments.last().blockEnd, lines.size)

        return AdFilterResult(
            playlist = output.joinToString("\n"),
            removed = removedRuns.map { RemovedAdBreak(it.start, it.duration) },
        )
    }
}

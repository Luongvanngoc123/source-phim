package site.lvn123.animora.player

/** Picks among a backup server's sources (best first) by whether the device decodes their codec. */
object SourceChoice {
    /** The MIME type to look a decoder up for, or null for codecs every device decodes (H.264). */
    fun videoMime(codec: String): String? {
        val normalized = codec.trim().lowercase()
        return when {
            normalized == "av1" || normalized.startsWith("av01") -> "video/av01"
            normalized == "hevc" || normalized == "h265" || normalized.startsWith("hvc1") ||
                normalized.startsWith("hev1") -> "video/hevc"
            normalized == "vp9" || normalized.startsWith("vp09") -> "video/x-vnd.on2.vp9"
            else -> null
        }
    }

    /** The page's choice when decodable, else the best decodable source, else the page's choice. */
    fun initial(codecs: List<String>, requested: Int, decodable: (String) -> Boolean): Int {
        require(codecs.isNotEmpty()) { "No sources" }
        val choice = requested.coerceIn(0, codecs.lastIndex)
        if (decodable(codecs[choice])) return choice
        return codecs.indices.firstOrNull { decodable(codecs[it]) } ?: choice
    }

    /**
     * The source to fall back to after [current] failed to decode: the next decodable one below
     * it, else the closest decodable one above it; null when there is none.
     */
    fun fallback(codecs: List<String>, current: Int, decodable: (String) -> Boolean): Int? =
        (current + 1..codecs.lastIndex).firstOrNull { decodable(codecs[it]) }
            ?: (current - 1 downTo 0).firstOrNull { decodable(codecs[it]) }
}

object TimeFormat {
    /** `m:ss`, or `h:mm:ss` from an hour on. */
    fun clock(seconds: Double): String {
        val total = if (seconds.isFinite() && seconds > 0.0) seconds.toLong() else 0L
        val hours = total / 3600
        val minutes = (total % 3600) / 60
        val secs = total % 60
        return if (hours > 0) "$hours:${twoDigits(minutes)}:${twoDigits(secs)}" else "$minutes:${twoDigits(secs)}"
    }

    private fun twoDigits(value: Long): String = value.toString().padStart(2, '0')
}

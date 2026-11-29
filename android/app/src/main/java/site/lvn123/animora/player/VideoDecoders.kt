package site.lvn123.animora.player

import android.media.MediaCodecList

/** Whether this device has a video decoder for an engine codec name (AV1, HEVC, VP9). */
object VideoDecoders {
    private val cache = HashMap<String, Boolean>()

    @Synchronized
    fun canDecode(codec: String): Boolean {
        val mime = SourceChoice.videoMime(codec) ?: return true
        return cache.getOrPut(mime) {
            MediaCodecList(MediaCodecList.REGULAR_CODECS).codecInfos.any { info ->
                !info.isEncoder && info.supportedTypes.any { it.equals(mime, ignoreCase = true) }
            }
        }
    }
}

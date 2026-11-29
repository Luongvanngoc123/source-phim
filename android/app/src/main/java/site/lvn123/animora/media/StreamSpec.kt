package site.lvn123.animora.media

import java.net.URI
import java.net.URISyntaxException
import org.json.JSONArray
import org.json.JSONException
import org.json.JSONObject
import kotlin.math.floor

/** What the page asks the native player to play. */
sealed interface StreamSpec {
    /** An HLS playlist; [adFilter] strips the structural ad runs from its media playlists. */
    data class Hls(val url: String, val adFilter: Boolean) : StreamSpec

    /** The backup server's files, best first; [defaultIndex] is always a valid index of [sources]. */
    data class Hdx(val server: String, val sources: List<HdxSource>, val defaultIndex: Int) : StreamSpec
}

/** One quality of a backup-server film. */
sealed interface HdxSource {
    val label: String
    val height: Int
    /** As the engine names it (`h264`, `av1`, …); unknown codecs are kept as they are. */
    val codec: String
    /** The whole file's length in bytes. */
    val size: Long
}

/**
 * A whole MP4 on the storage host, cut into [partSize] parts (part `i > 0` is [url] with `i`
 * appended), whose first [encryptedHead] bytes may be scrambled with AES-256-CTR under [keyHex].
 */
data class HdxWholeFile(
    override val label: String,
    override val height: Int,
    override val codec: String,
    override val size: Long,
    val partSize: Long,
    val url: String,
    val keyHex: String,
    val encryptedHead: Long,
) : HdxSource

/** A path-addressed ("newer form") file read part by part from `[origin]/sora/<size>/<token>`. */
data class HdxSora(
    override val label: String,
    override val height: Int,
    override val codec: String,
    override val size: Long,
    val origin: String,
    val path: String,
    val chunk: Long,
) : HdxSource

/**
 * Reads the `stream` object of a page's play request.
 *
 * Everything the player will fetch is checked here with the engine's own rules (`hdx_params_ok`
 * and `whole_file_source_ok`), so a page can never make the app fetch an arbitrary URL with the
 * storage host's Referer.
 */
object StreamSpecs {
    /** The only part size the storage host signs `/sora/` tokens for. */
    const val SORA_CHUNK: Long = 2_097_152

    private const val MAX_FILE_SIZE: Long = 8_000_000_000
    private const val MAX_ENCRYPTED_HEAD: Long = 1L shl 20
    private const val HDX_PROXY_PATH = "/api/hdx"
    private const val STORAGE_HOST_SUFFIX = ".sssrr.org"

    /** @throws IllegalArgumentException when [stream] is malformed or names anything unsafe. */
    fun parse(stream: JSONObject, siteOrigin: String): StreamSpec =
        try {
            when (val kind = stream.opt("kind")) {
                "hls" -> parseHls(stream)
                "hdx" -> parseHdx(stream, siteOrigin)
                else -> throw IllegalArgumentException("Unknown stream kind: $kind")
            }
        } catch (error: JSONException) {
            throw IllegalArgumentException("Malformed stream: ${error.message}", error)
        }

    private fun parseHls(stream: JSONObject): StreamSpec.Hls {
        val url = string(stream, "url")
        require(isAbsoluteHttpsUrl(url)) { "The playlist URL is not an absolute https URL" }
        return StreamSpec.Hls(url, boolean(stream, "adFilter"))
    }

    private fun parseHdx(stream: JSONObject, siteOrigin: String): StreamSpec.Hdx {
        val server = string(stream, "server")
        val array = stream.opt("sources") as? JSONArray
            ?: throw IllegalArgumentException("The stream has no source list")
        require(array.length() > 0) { "The stream has no sources" }
        val sources = (0 until array.length()).map { index ->
            val source = array.opt(index) as? JSONObject
                ?: throw IllegalArgumentException("Source $index is not an object")
            parseSource(source, siteOrigin)
        }
        val requested = (stream.opt("defaultIndex") as? Number)?.toDouble()
            ?.takeUnless { it.isNaN() } ?: 0.0
        val defaultIndex = requested.coerceIn(0.0, (sources.size - 1).toDouble()).toInt()
        return StreamSpec.Hdx(server, sources, defaultIndex)
    }

    private fun parseSource(source: JSONObject, siteOrigin: String): HdxSource {
        val label = string(source, "label")
        val height = long(source, "height")
        require(height <= Int.MAX_VALUE) { "The source height is out of range" }
        val codec = string(source, "codec")
        val size = long(source, "size")
        val proxy = source.opt("proxy")
        if (proxy != null && proxy != JSONObject.NULL) {
            val text = proxy as? String ?: throw IllegalArgumentException("The source proxy is not a string")
            return parseProxy(text, siteOrigin, label, height.toInt(), codec, size)
        }
        val partSize = long(source, "part_size")
        val url = string(source, "url")
        val key = string(source, "key")
        val encryptedHead = long(source, "encrypted_head")
        require(wholeFileSourceOk(url, size, partSize)) { "The source is not a storage-host file" }
        require(key == HdxCrypto.wholeFileKey(url)) { "The source key does not belong to its file" }
        require(encryptedHead in 1..minOf(size, MAX_ENCRYPTED_HEAD)) { "The scrambled head is out of range" }
        return HdxWholeFile(label, height.toInt(), codec, size, partSize, url, key, encryptedHead)
    }

    /** Reads the engine's `/api/hdx?o=&pa=&s=&p=` proxy link into the file it names. */
    private fun parseProxy(
        proxy: String,
        siteOrigin: String,
        label: String,
        height: Int,
        codec: String,
        size: Long,
    ): HdxSora {
        val relative = when {
            proxy.startsWith("/") && !proxy.startsWith("//") -> proxy
            proxy.startsWith("$siteOrigin/") -> proxy.substring(siteOrigin.length)
            else -> throw IllegalArgumentException("The source proxy is not on this site")
        }
        val questionMark = relative.indexOf('?')
        require(questionMark > 0 && relative.substring(0, questionMark) == HDX_PROXY_PATH && '#' !in relative) {
            "The source proxy is not the engine's HDX proxy"
        }
        val query = relative.substring(questionMark + 1)
        val origin = queryParam(query, "o")
        val path = queryParam(query, "pa")
        val proxiedSize = queryParam(query, "s")?.let(::decimal)
        val chunk = queryParam(query, "p")?.let(::decimal)
        require(origin != null && path != null && proxiedSize != null && chunk != null) {
            "The source proxy is missing a parameter"
        }
        require(hdxParamsOk(origin, path, proxiedSize, chunk)) { "The source proxy names no storage-host file" }
        require(proxiedSize == size) { "The source proxy is for a file of another size" }
        return HdxSora(label, height, codec, size, origin, path, chunk)
    }

    /** `main.rs` `hdx_params_ok`: a real storage-host file and nothing else. */
    fun hdxParamsOk(origin: String, path: String, size: Long, chunk: Long): Boolean {
        if (!origin.startsWith("https://")) return false
        val host = origin.removePrefix("https://")
        if (!isStorageHost(host)) return false
        val segments = path.split('/')
        return segments.size == 6 &&
            segments[0].isEmpty() &&
            segments[1] == "mp4" &&
            isDigits(segments[2]) &&
            isDigits(segments[3]) &&
            segments[4] == size.toString() &&
            segments[5] == chunk.toString() &&
            chunk == SORA_CHUNK &&
            size >= chunk &&
            size <= MAX_FILE_SIZE
    }

    /** `abyss.rs` `whole_file_source_ok`: a whole file of [size] bytes on the storage host. */
    fun wholeFileSourceOk(url: String, size: Long, partSize: Long): Boolean {
        if (size !in 1..MAX_FILE_SIZE || partSize !in 1..size) return false
        if (!url.startsWith("https://")) return false
        val rest = url.removePrefix("https://")
        val slash = rest.indexOf('/')
        if (slash < 0) return false
        val host = rest.substring(0, slash)
        val path = rest.substring(slash + 1)
        if (!isStorageHost(host)) return false
        if (path.contains("..") || !path.all { isAsciiAlphanumeric(it) || it == '/' || it == '.' || it == '_' || it == '-' }) {
            return false
        }
        return path.substringAfterLast('/').contains(".$size.")
    }

    private fun isStorageHost(host: String): Boolean {
        if (!host.endsWith(STORAGE_HOST_SUFFIX)) return false
        val label = host.removeSuffix(STORAGE_HOST_SUFFIX)
        return label.isNotEmpty() && label.all(::isAsciiAlphanumeric)
    }

    private fun isAbsoluteHttpsUrl(url: String): Boolean {
        if (!url.startsWith("https://")) return false
        val uri = try {
            URI(url)
        } catch (error: URISyntaxException) {
            return false
        }
        return uri.isAbsolute && !uri.isOpaque && uri.rawUserInfo == null && !uri.host.isNullOrEmpty()
    }

    /** The first `key=value` pair's value, percent-decoded like the engine's `parse_query_param`. */
    internal fun queryParam(query: String, key: String): String? {
        for (pair in query.split('&')) {
            val equals = pair.indexOf('=')
            if (equals >= 0 && pair.substring(0, equals) == key) {
                return percentDecode(pair.substring(equals + 1))
            }
        }
        return null
    }

    internal fun percentDecode(input: String): String {
        val raw = input.toByteArray(Charsets.UTF_8)
        val out = java.io.ByteArrayOutputStream(raw.size)
        var i = 0
        while (i < raw.size) {
            val byte = raw[i]
            if (byte == '%'.code.toByte() && i + 2 < raw.size) {
                val high = Character.digit(raw[i + 1].toInt(), 16)
                val low = Character.digit(raw[i + 2].toInt(), 16)
                if (high >= 0 && low >= 0) {
                    out.write(high * 16 + low)
                    i += 3
                    continue
                }
            } else if (byte == '+'.code.toByte()) {
                out.write(' '.code)
                i += 1
                continue
            }
            out.write(byte.toInt())
            i += 1
        }
        return out.toString(Charsets.UTF_8.name())
    }

    private fun decimal(text: String): Long? =
        if (isDigits(text) && text.length <= 18) text.toLong() else null

    private fun isDigits(text: String) = text.isNotEmpty() && text.all { it in '0'..'9' }

    private fun isAsciiAlphanumeric(c: Char) = c in 'a'..'z' || c in 'A'..'Z' || c in '0'..'9'

    private fun string(json: JSONObject, name: String): String =
        json.opt(name) as? String ?: throw IllegalArgumentException("\"$name\" is not a string")

    private fun boolean(json: JSONObject, name: String): Boolean =
        json.opt(name) as? Boolean ?: throw IllegalArgumentException("\"$name\" is not a boolean")

    /** A non-negative whole JSON number. */
    private fun long(json: JSONObject, name: String): Long {
        val value = json.opt(name) as? Number ?: throw IllegalArgumentException("\"$name\" is not a number")
        val asDouble = value.toDouble()
        require(asDouble.isFinite() && asDouble == floor(asDouble) && asDouble >= 0 && asDouble <= 9.0e15) {
            "\"$name\" is not a non-negative whole number"
        }
        return value.toLong()
    }
}

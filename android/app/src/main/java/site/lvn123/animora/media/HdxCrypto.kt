package site.lvn123.animora.media

import java.security.MessageDigest
import javax.crypto.Cipher
import javax.crypto.spec.IvParameterSpec
import javax.crypto.spec.SecretKeySpec
import kotlin.math.min

/**
 * The backup server's keys, tokens and head scrambling, as `abyss.rs` and `hdx-sw.js` do them.
 *
 * Every cipher here is AES-256-CTR whose key is the ASCII text of a 32-character hex string and
 * whose initial counter block is that text's first 16 bytes, counted as one 128-bit big-endian
 * number.
 */
object HdxCrypto {
    private const val HEX = "0123456789abcdef"
    private const val BASE64 = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/"

    /** Lowercase hexadecimal MD5 of [input]'s UTF-8 bytes. */
    fun md5Hex(input: String): String = md5Hex(input.toByteArray(Charsets.UTF_8))

    fun md5Hex(input: ByteArray): String {
        val digest = MessageDigest.getInstance("MD5").digest(input)
        val out = StringBuilder(digest.size * 2)
        for (byte in digest) {
            val value = byte.toInt() and 0xff
            out.append(HEX[value ushr 4]).append(HEX[value and 0x0f])
        }
        return out.toString()
    }

    /** The key `/sora/` tokens are signed with: MD5 of the size's decimal digits as byte values 0..9. */
    fun sizeTokenKey(size: Long): String {
        require(size >= 0) { "A file size is never negative" }
        val digits = size.toString().map { (it - '0').toByte() }.toByteArray()
        return md5Hex(digits)
    }

    /** The signed token for part [part] of the path-addressed file at [path] of [size] bytes. */
    fun soraToken(path: String, part: Long, size: Long): String {
        val data = "$path/$part".toByteArray(Charsets.UTF_8)
        val encrypted = keystream(sizeTokenKey(size), 0, data.size)
        for (i in data.indices) {
            encrypted[i] = (encrypted[i].toInt() xor data[i].toInt()).toByte()
        }
        val inner = base64(encrypted).trimEnd('=')
        return base64(inner.toByteArray(Charsets.US_ASCII)).trimEnd('=')
    }

    /** The key that opens a whole file's head: MD5 of the URL's last path segment. */
    fun wholeFileKey(url: String): String = md5Hex(url.substringAfterLast('/'))

    /** [length] keystream bytes of the cipher under [keyHex], starting [streamOffset] bytes in. */
    fun keystream(keyHex: String, streamOffset: Long, length: Int): ByteArray {
        require(streamOffset >= 0 && length >= 0) { "Keystream offsets are never negative" }
        val key = keyHex.toByteArray(Charsets.US_ASCII)
        require(key.size == 32) { "An HDX key is 32 characters long" }
        if (length == 0) return ByteArray(0)
        val counter = key.copyOf(16)
        var carry = streamOffset / 16
        var index = 15
        while (index >= 0 && carry != 0L) {
            val sum = (counter[index].toInt() and 0xff) + (carry and 0xff).toInt()
            counter[index] = sum.toByte()
            carry = (carry ushr 8) + (sum ushr 8)
            index -= 1
        }
        val skip = (streamOffset % 16).toInt()
        val cipher = Cipher.getInstance("AES/CTR/NoPadding")
        cipher.init(Cipher.ENCRYPT_MODE, SecretKeySpec(key, "AES"), IvParameterSpec(counter))
        val stream = cipher.doFinal(ByteArray(skip + length))
        return if (skip == 0) stream else stream.copyOfRange(skip, skip + length)
    }

    /**
     * Unscramble `data[offset, offset + length)`, which starts [fileOffset] bytes into the file, in
     * place. Only bytes before [encryptedHead] are scrambled; later ones are left alone.
     */
    fun unscrambleHead(
        keyHex: String,
        fileOffset: Long,
        data: ByteArray,
        offset: Int,
        length: Int,
        encryptedHead: Long,
    ) {
        if (fileOffset >= encryptedHead || length <= 0) return
        val limit = min(length.toLong(), encryptedHead - fileOffset).toInt()
        xor(keystream(keyHex, fileOffset, limit), 0, data, offset, limit)
    }

    /**
     * Unscramble with a precomputed [headKeystream] (`keystream(key, 0, encryptedHead)`), as the
     * service worker's `unscramble` does: only the bytes the keystream covers change.
     */
    fun applyHeadKeystream(headKeystream: ByteArray, fileOffset: Long, data: ByteArray, offset: Int, length: Int) {
        if (fileOffset >= headKeystream.size || length <= 0) return
        val limit = min(length.toLong(), headKeystream.size - fileOffset).toInt()
        xor(headKeystream, fileOffset.toInt(), data, offset, limit)
    }

    /** Bytes 4 to 8 of an MP4 name its type; a file that already reads as one is not scrambled. */
    fun looksLikeMp4(head: ByteArray, offset: Int = 0, length: Int = head.size - offset): Boolean =
        length >= 8 &&
            head[offset + 4] == 'f'.code.toByte() &&
            head[offset + 5] == 't'.code.toByte() &&
            head[offset + 6] == 'y'.code.toByte() &&
            head[offset + 7] == 'p'.code.toByte()

    private fun xor(stream: ByteArray, streamOffset: Int, data: ByteArray, offset: Int, length: Int) {
        for (i in 0 until length) {
            data[offset + i] = (data[offset + i].toInt() xor stream[streamOffset + i].toInt()).toByte()
        }
    }

    /** Standard padded base64 (`java.util.Base64` needs API 26). */
    internal fun base64(data: ByteArray): String {
        val out = StringBuilder((data.size + 2) / 3 * 4)
        var i = 0
        while (i < data.size) {
            val b0 = data[i].toInt() and 0xff
            val b1 = if (i + 1 < data.size) data[i + 1].toInt() and 0xff else 0
            val b2 = if (i + 2 < data.size) data[i + 2].toInt() and 0xff else 0
            out.append(BASE64[b0 ushr 2])
            out.append(BASE64[((b0 and 0x03) shl 4) or (b1 ushr 4)])
            out.append(if (i + 1 < data.size) BASE64[((b1 and 0x0f) shl 2) or (b2 ushr 6)] else '=')
            out.append(if (i + 2 < data.size) BASE64[b2 and 0x3f] else '=')
            i += 3
        }
        return out.toString()
    }
}

/** The stretch of a whole-file read one upstream request answers (`plan_whole_file_span`). */
data class WholeFileSpan(
    /** The part holding the first requested byte. */
    val part: Long,
    /** First and last bytes served, inclusive, counted in the whole file. */
    val start: Long,
    val end: Long,
    /** The same bytes counted within the part. */
    val upstreamStart: Long,
    val upstreamEnd: Long,
)

object WholeFilePlanner {
    /**
     * Plan the answer to a request for `start..=end`: the part holding [start], up to the end of
     * that part, exactly as the service worker's `planRequest` does. [start] lies within [size].
     */
    fun plan(start: Long, end: Long, size: Long, partSize: Long): WholeFileSpan {
        val part = start / partSize
        val partStart = part * partSize
        val partEnd = min(size, partStart + partSize) - 1
        val last = min(end, partEnd)
        return WholeFileSpan(part, start, last, start - partStart, last - partStart)
    }

    /** The URL of one part: the first is the file itself, the rest carry their number. */
    fun partUrl(url: String, part: Long): String = if (part == 0L) url else "$url$part"
}

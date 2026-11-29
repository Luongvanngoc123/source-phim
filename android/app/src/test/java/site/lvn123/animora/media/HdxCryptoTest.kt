package site.lvn123.animora.media

import javax.crypto.Cipher
import javax.crypto.spec.IvParameterSpec
import javax.crypto.spec.SecretKeySpec
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class HdxCryptoTest {
    private val wholeFile = "https://pxqg0b5k1i0.sssrr.org/f/0/0/792074bbfdcc6117d941d20f34aa4.647632531.5"

    /** `decrypt_with_hex_key`: one AES-256-CTR pass over the whole buffer from the file's start. */
    private fun referenceCtr(keyHex: String, data: ByteArray): ByteArray {
        val key = keyHex.toByteArray(Charsets.US_ASCII)
        val cipher = Cipher.getInstance("AES/CTR/NoPadding")
        cipher.init(Cipher.ENCRYPT_MODE, SecretKeySpec(key, "AES"), IvParameterSpec(key.copyOf(16)))
        return cipher.doFinal(data)
    }

    @Test
    fun md5HexMatchesTheWholeFileKeyVector() {
        assertEquals(
            "eae413ce2b802e76c2bc2aeb599626aa",
            HdxCrypto.md5Hex("ad14fc01f0c8fc4439df1fad8afae.131941583.3"),
        )
    }

    @Test
    fun sizeTokenKeyHashesTheDigitsAsByteValues() {
        assertEquals("b4b056630031d54e7abb3c9606292557", HdxCrypto.sizeTokenKey(253_594_379))
    }

    @Test
    fun soraTokenMatchesTheOneTheStorageHostAccepts() {
        assertEquals(
            "MTE5QzhLcnUzQXVqYWtwcm5KVk53c3h6SmRuc3RET3orVzY3MFpvRU9hKzBxUjFB",
            HdxCrypto.soraToken("/mp4/27621160/2/253594379/2097152", 40, 253_594_379),
        )
    }

    @Test
    fun wholeFileKeyIsTheMd5OfTheLastPathSegment() {
        assertEquals("1dc16b5aceec6a7e9f7b51b235b1149b", HdxCrypto.wholeFileKey(wholeFile))
        assertEquals(
            HdxCrypto.md5Hex("792074bbfdcc6117d941d20f34aa4.647632531.5"),
            HdxCrypto.wholeFileKey(wholeFile),
        )
    }

    @Test
    fun base64IsStandardAndPadded() {
        assertEquals("", HdxCrypto.base64(ByteArray(0)))
        assertEquals("Zg==", HdxCrypto.base64("f".toByteArray()))
        assertEquals("Zm8=", HdxCrypto.base64("fo".toByteArray()))
        assertEquals("Zm9v", HdxCrypto.base64("foo".toByteArray()))
        assertEquals("+/8=", HdxCrypto.base64(byteArrayOf(0xfb.toByte(), 0xff.toByte())))
    }

    @Test
    fun keystreamFromAnyOffsetMatchesTheStreamFromTheStart() {
        val key = HdxCrypto.wholeFileKey(wholeFile)
        val full = referenceCtr(key, ByteArray(80_000))
        for (offset in intArrayOf(0, 1, 15, 16, 17, 4_095, 65_530, 70_000)) {
            assertArrayEquals(
                "offset $offset",
                full.copyOfRange(offset, offset + 1_000),
                HdxCrypto.keystream(key, offset.toLong(), 1_000),
            )
        }
    }

    @Test
    fun theHeadUnscramblesFromAnyOffset() {
        val key = HdxCrypto.wholeFileKey(wholeFile)
        val head = 65_536L
        val original = ByteArray(80_000) { (it * 7 % 251).toByte() }
        val whole = referenceCtr(key, original)
        val headKeystream = HdxCrypto.keystream(key, 0, head.toInt())
        for (offset in intArrayOf(0, 13, 65_530, 70_000)) {
            val expected = ByteArray(1_000) { index ->
                val at = offset + index
                if (at < head) whole[at] else original[at]
            }

            val chunk = original.copyOfRange(offset, offset + 1_000)
            HdxCrypto.unscrambleHead(key, offset.toLong(), chunk, 0, chunk.size, head)
            assertArrayEquals("unscrambleHead at $offset", expected, chunk)

            val padded = ByteArray(1_010)
            System.arraycopy(original, offset, padded, 5, 1_000)
            HdxCrypto.applyHeadKeystream(headKeystream, offset.toLong(), padded, 5, 1_000)
            assertArrayEquals("applyHeadKeystream at $offset", expected, padded.copyOfRange(5, 1_005))
            assertEquals(0, padded[0].toInt())
            assertEquals(0, padded[1_009].toInt())
        }
    }

    @Test
    fun onlyAFileThatReadsAsMp4IsPlain() {
        assertTrue(HdxCrypto.looksLikeMp4("\u0000\u0000\u0000\u0020ftypisom".toByteArray(Charsets.ISO_8859_1)))
        assertFalse(HdxCrypto.looksLikeMp4("\u0000\u0000\u0000\u0020ftu".toByteArray(Charsets.ISO_8859_1)))
        assertFalse(HdxCrypto.looksLikeMp4("\u0000\u0000\u0000\u0020ftyq".toByteArray(Charsets.ISO_8859_1)))
        val shifted = "xx\u0000\u0000\u0000\u0020ftyp".toByteArray(Charsets.ISO_8859_1)
        assertTrue(HdxCrypto.looksLikeMp4(shifted, 2, 8))
        assertFalse(HdxCrypto.looksLikeMp4(shifted, 2, 7))
    }
}

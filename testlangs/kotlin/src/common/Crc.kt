package vitals

// CRC-32 (ISO-HDLC, zlib's; std.hash.Crc32) and CRC-64/XZ, table driven.
// CRC-32 is the platform's: java.util.zip.CRC32 on the JVM (the standard
// library has one), the hand-written slicing-by-8 below on native (the same
// algorithm as the other ports without a standard-library CRC-32).

/** The platform CRC-32 of b[off until off+len], finished (unsigned, in a Long). */
internal expect fun platformCrc32(b: ByteArray, off: Int, len: Int): Long

object Crc {
    /** Slicing-by-8 tables, flat: table k is s8[k*256 until (k+1)*256]. */
    private val s8 = IntArray(8 * 256).also { t ->
        for (i in 0 until 256) {
            var c = i
            for (k in 0 until 8) c = if (c and 1 != 0) -0x12477ce0 xor (c ushr 1) else c ushr 1
            t[i] = c
        }
        for (k in 1 until 8) for (i in 0 until 256) {
            val p = t[(k - 1) * 256 + i]
            t[k * 256 + i] = (p ushr 8) xor t[p and 0xff]
        }
    }

    private val t64 = LongArray(256).also { t ->
        for (i in 0 until 256) {
            var c = i.toLong()
            for (k in 0 until 8) c = if (c and 1L != 0L) -0x3693a86a2878f0beL xor (c ushr 1) else c ushr 1
            t[i] = c
        }
    }

    /** CRC-32 of b[off until off+len] as an unsigned value in a Long. */
    fun crc32(b: ByteArray, off: Int = 0, len: Int = b.size - off): Long = platformCrc32(b, off, len)

    /** The hand-written slicing-by-8 CRC-32 (native's platformCrc32; on the JVM only for tests). */
    fun crc32Slice8(b: ByteArray, off: Int = 0, len: Int = b.size - off): Long {
        val t = s8
        var c = -1
        var i = off
        val end = off + len
        while (end - i >= 8) {
            val lo = c xor ((b[i].toInt() and 0xff) or ((b[i + 1].toInt() and 0xff) shl 8) or
                ((b[i + 2].toInt() and 0xff) shl 16) or (b[i + 3].toInt() shl 24))
            val hi = (b[i + 4].toInt() and 0xff) or ((b[i + 5].toInt() and 0xff) shl 8) or
                ((b[i + 6].toInt() and 0xff) shl 16) or (b[i + 7].toInt() shl 24)
            c = t[7 * 256 + (lo and 0xff)] xor t[6 * 256 + ((lo ushr 8) and 0xff)] xor
                t[5 * 256 + ((lo ushr 16) and 0xff)] xor t[4 * 256 + (lo ushr 24)] xor
                t[3 * 256 + (hi and 0xff)] xor t[2 * 256 + ((hi ushr 8) and 0xff)] xor
                t[256 + ((hi ushr 16) and 0xff)] xor t[hi ushr 24]
            i += 8
        }
        while (i < end) {
            c = t[(c xor b[i].toInt()) and 0xff] xor (c ushr 8)
            i++
        }
        return c.inv().toLong() and 0xffffffffL
    }

    /** CRC-64/XZ (ECMA-182 reflected). */
    fun crc64(b: ByteArray, off: Int = 0, len: Int = b.size - off): Long {
        var c = -1L
        for (i in off until off + len) c = t64[((c xor b[i].toLong()) and 0xff).toInt()] xor (c ushr 8)
        return c.inv()
    }
}

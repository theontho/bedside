package vitals

// Byte strings.
//
// Zig works on byte slices, and output must match it byte for byte even for
// invalid UTF-8 from a hostile daemon or a corrupt file. vitals-kt therefore
// keeps every text that came from bytes as a "byte string": a Kotlin String
// with one char per byte (Latin-1 decoding, chars 0..255). Slicing, length,
// comparison and hashing are then byte operations, as in Zig. Text is
// converted only at the edges: `bs(bytes)` in, `toBytes()` out. A Kotlin
// literal with non-ASCII characters (box drawing, "…") must go through `u8()`
// to become its UTF-8 byte string.

class VErr(val name: String) : Exception(name)

fun verr(name: String): Nothing = throw VErr(name)

/** Bytes to byte string. */
fun bs(b: ByteArray, off: Int = 0, len: Int = b.size - off): String = latin1(b, off, len)

/** Latin-1 decoding of b[off until off+len] in one copy (platform). */
internal expect fun latin1(b: ByteArray, off: Int, len: Int): String

/** Byte string to bytes (chars above 255 are cut to their low byte). */
fun String.toBytes(): ByteArray {
    val out = ByteArray(length)
    for (i in indices) out[i] = this[i].code.toByte()
    return out
}

/** A real (Unicode) string to its UTF-8 byte string. */
fun u8(s: String): String = bs(s.encodeToByteArray())

/** A byte string holding UTF-8 back to a Unicode string (invalid bytes become U+FFFD). */
fun String.utf8Decode(): String = toBytes().decodeToString()

inline fun String.byteAt(i: Int): Int = this[i].code and 0xff

/** The longest prefix of `s` of at most `max` bytes that does not end inside a UTF-8 sequence. */
fun utf8Prefix(s: String, max: Int): String {
    if (s.length <= max) return s
    var n = max
    while (n > 0 && (s.byteAt(n) and 0xC0) == 0x80) n--
    return s.substring(0, n)
}

val ELLIPSIS = u8("…")

/** Zig's fmtCut: text that does not fit in `cap` bytes is cut on a UTF-8 boundary and ends with "…". */
fun fmtCut(cap: Int, s: String): String {
    if (s.length <= cap) return s
    if (cap < 3) return utf8Prefix(s.substring(0, cap), cap - 1)
    val keep = utf8Prefix(s.substring(0, cap), cap - 3).length
    return s.substring(0, keep) + ELLIPSIS
}

/** Zig's std.mem.trim with the given set of bytes. */
fun String.trimSet(set: String = " \t\r\n"): String {
    var a = 0
    var b = length
    while (a < b && set.indexOf(this[a]) >= 0) a++
    while (b > a && set.indexOf(this[b - 1]) >= 0) b--
    return substring(a, b)
}

fun String.trimEndSet(set: String): String {
    var b = length
    while (b > 0 && set.indexOf(this[b - 1]) >= 0) b--
    return substring(0, b)
}

fun String.trimStartSet(set: String): String {
    var a = 0
    while (a < length && set.indexOf(this[a]) >= 0) a++
    return substring(a)
}

/** std.fmt.parseInt(i64, s, 10): optional sign, digits only, no overflow; null otherwise. */
fun parseI64(s: String): Long? {
    if (s.isEmpty()) return null
    var i = 0
    var neg = false
    if (s[0] == '-' || s[0] == '+') {
        neg = s[0] == '-'
        i = 1
        if (s.length == 1) return null
    }
    val start = i
    if (s[s.length - 1] == '_') return null
    var v = 0L
    while (i < s.length) {
        val d = s[i] - '0'
        if (d < 0 || d > 9) {
            if (s[i] == '_' && i > start) { i++; continue }
            return null
        }
        // accumulate negatively so minInt parses
        if (v < (Long.MIN_VALUE + d) / 10) return null
        v = v * 10 - d
        i++
    }
    if (!neg) {
        if (v == Long.MIN_VALUE) return null
        return -v
    }
    return v
}

/** std.fmt.parseInt for an unsigned type with `max` as its largest value. */
fun parseUnsigned(s: String, max: Long): Long? {
    if (s.isEmpty()) return null
    var i = 0
    var neg = false
    if (s[0] == '+' || s[0] == '-') { neg = s[0] == '-'; i = 1; if (s.length == 1) return null }
    val start = i
    if (s[s.length - 1] == '_') return null
    var v = 0L
    while (i < s.length) {
        val d = s[i] - '0'
        if (d < 0 || d > 9) {
            if (s[i] == '_' && i > start) { i++; continue }
            return null
        }
        if (neg && d != 0) return null // Zig: "-0" is 0, any other negative overflows
        if (v > (max - d) / 10) return null
        v = v * 10 + d
        i++
    }
    return v
}

fun parseU8(s: String): Int? = parseUnsigned(s, 255)?.toInt()
fun parseU16(s: String): Int? = parseUnsigned(s, 65535)?.toInt()
fun parseU32(s: String): Long? = parseUnsigned(s, 0xffffffffL)
fun parseUsize(s: String): Long? = parseUnsigned(s, Long.MAX_VALUE)

/** Saturating conversions (Zig's sys.satI64 / clampUsize). */
fun satI64(v: Double): Long {
    if (v.isNaN()) return 0
    if (v >= 9.223372036854775807E18) return Long.MAX_VALUE
    if (v <= -9.223372036854775808E18) return Long.MIN_VALUE
    return v.toLong()
}

fun clampUsize(v: Double, max: Long): Long {
    if (v.isNaN() || v <= 0) return 0
    if (v >= max.toDouble()) return max
    return v.toLong()
}

const val SANE_TIME: Long = 1L shl 62
fun saneTime(t: Long): Boolean = t > -SANE_TIME && t < SANE_TIME

/** Saturating i64 arithmetic (Zig's +| -| *|). */
fun satAdd(a: Long, b: Long): Long {
    val r = a + b
    if (((a xor r) and (b xor r)) < 0) return if (a < 0) Long.MIN_VALUE else Long.MAX_VALUE
    return r
}

fun satSub(a: Long, b: Long): Long {
    val r = a - b
    if (((a xor b) and (a xor r)) < 0) return if (a < 0) Long.MIN_VALUE else Long.MAX_VALUE
    return r
}

fun satMul(a: Long, b: Long): Long {
    if (a == 0L || b == 0L) return 0
    val r = a * b
    val neg = (a < 0) != (b < 0)
    if ((a == -1L && b == Long.MIN_VALUE) || (b == -1L && a == Long.MIN_VALUE) || r / b != a) return if (neg) Long.MIN_VALUE else Long.MAX_VALUE
    return r
}

/** Unsigned saturating subtraction for values used as u64 (both >= 0 here). */
fun usatSub(a: Long, b: Long): Long = if (ult(a, b)) 0 else a - b

/** Unsigned a < b for u64 bit patterns. */
fun ult(a: Long, b: Long): Boolean = (a xor Long.MIN_VALUE) < (b xor Long.MIN_VALUE)

/** Unsigned comparison of two i64 bit patterns (u64 semantics). */
fun ucmp(a: Long, b: Long): Int = (a xor Long.MIN_VALUE).compareTo(b xor Long.MIN_VALUE)

/** Floor division and modulo (Zig's @divFloor / @mod). */
fun floorDiv(a: Long, b: Long): Long {
    val q = a / b
    return if ((a % b != 0L) && ((a < 0) != (b < 0))) q - 1 else q
}

fun floorMod(a: Long, b: Long): Long {
    val m = a % b
    return if (m != 0L && ((m < 0) != (b < 0))) m + b else m
}

/** n copies of s. */
fun rep(s: String, n: Int): String = if (n <= 0) "" else s.repeat(n)

/** Growable byte buffer (Zig's codec.Buf). Little-endian integers. */
class Buf(cap: Int = 64) {
    var a = ByteArray(maxOf(cap, 16))
    var len = 0

    fun clear() { len = 0 }
    fun items(): ByteArray = a.copyOf(len)
    fun ensure(extra: Int) {
        val need = len.toLong() + extra
        if (need > a.size) {
            if (need > Int.MAX_VALUE - 16) verr("OutOfMemory")
            var n = a.size.toLong() * 2
            while (n < need) n *= 2
            a = a.copyOf(minOf(n, (Int.MAX_VALUE - 16).toLong()).toInt())
        }
    }
    fun byte(v: Int) { ensure(1); a[len++] = v.toByte() }
    fun bytes(v: ByteArray, off: Int = 0, n: Int = v.size - off) {
        ensure(n)
        v.copyInto(a, len, off, off + n)
        len += n
    }
    /** Append a byte string. */
    fun str(s: String) {
        ensure(s.length)
        for (i in s.indices) a[len + i] = s[i].code.toByte()
        len += s.length
    }
    fun repeatByte(v: Int, n: Int) { ensure(n); a.fill(v.toByte(), len, len + n); len += n }
    /** Decimal digits of v (v >= 0), zero-padded on the left to at least w digits. */
    fun pad0(v: Int, w: Int) {
        var n = 1
        var t = v
        while (t >= 10) { t /= 10; n++ }
        if (w > n) repeatByte('0'.code, w - n)
        ensure(n)
        var x = v
        var p = len + n
        while (p > len) { a[--p] = ('0'.code + x % 10).toByte(); x /= 10 }
        len += n
    }
    /** Decimal text of a signed Long. */
    fun dec(v: Long) {
        var u = if (v < 0) { byte('-'.code); (-v).toULong() } else v.toULong()
        var n = 1
        var t = u
        while (t >= 10UL) { t /= 10UL; n++ }
        ensure(n)
        var p = len + n
        while (p > len) { a[--p] = ('0'.code + (u % 10UL).toInt()).toByte(); u /= 10UL }
        len += n
    }
    fun varint(vIn: Long) {
        var v = vIn
        while (ucmp(v, 0x80) >= 0) {
            byte(((v and 0x7f) or 0x80).toInt())
            v = v ushr 7
        }
        byte(v.toInt())
    }
    fun svarint(v: Long) = varint(zigzag(v))
    fun u16(v: Int) { ensure(2); a[len] = v.toByte(); a[len + 1] = (v shr 8).toByte(); len += 2 }
    fun u32(v: Long) = i32(v.toInt())
    fun i32(v: Int) {
        ensure(4)
        a[len] = v.toByte(); a[len + 1] = (v shr 8).toByte(); a[len + 2] = (v shr 16).toByte(); a[len + 3] = (v shr 24).toByte()
        len += 4
    }
    fun i64(v: Long) {
        ensure(8)
        for (k in 0 until 8) a[len + k] = (v shr (8 * k)).toByte()
        len += 8
    }
    fun f64(v: Double) = i64(v.toRawBits())
    /** varint length + bytes (codec.Buf.str). */
    fun lstr(s: String) { varint(s.length.toLong()); str(s) }
    fun putI32At(at: Int, v: Int) {
        a[at] = v.toByte(); a[at + 1] = (v shr 8).toByte(); a[at + 2] = (v shr 16).toByte(); a[at + 3] = (v shr 24).toByte()
    }
    fun toBstr(): String = bs(a, 0, len)
    /** Drop the first n bytes. */
    fun consume(n: Int) {
        a.copyInto(a, 0, n, len)
        len -= n
    }
}

fun zigzag(v: Long): Long = (v shl 1) xor (v shr 63)
fun unzigzag(u: Long): Long = (u ushr 1) xor -(u and 1)

fun rdI32(b: ByteArray, at: Int): Int =
    (b[at].toInt() and 0xff) or ((b[at + 1].toInt() and 0xff) shl 8) or ((b[at + 2].toInt() and 0xff) shl 16) or ((b[at + 3].toInt() and 0xff) shl 24)

fun rdU32(b: ByteArray, at: Int): Long = rdI32(b, at).toLong() and 0xffffffffL

fun rdI64(b: ByteArray, at: Int): Long {
    var v = 0L
    for (k in 7 downTo 0) v = (v shl 8) or (b[at + k].toLong() and 0xff)
    return v
}

fun rdU16(b: ByteArray, at: Int): Int = (b[at].toInt() and 0xff) or ((b[at + 1].toInt() and 0xff) shl 8)

/** Bounds-checked reader over a byte slice (codec.Reader); every failure is VErr("Corrupt"). */
class Reader(val data: ByteArray, var pos: Int = 0, val end: Int = data.size) {
    fun rest(): Int = end - pos
    fun byte(): Int {
        if (pos >= end) verr("Corrupt")
        return data[pos++].toInt() and 0xff
    }
    fun take(n: Long): ByteArray {
        if (n < 0 || n > rest()) verr("Corrupt")
        val r = data.copyOfRange(pos, pos + n.toInt())
        pos += n.toInt()
        return r
    }
    fun skip(n: Long) {
        if (n < 0 || n > rest()) verr("Corrupt")
        pos += n.toInt()
    }
    fun takeStr(n: Long): String {
        if (n < 0 || n > rest()) verr("Corrupt")
        val s = bs(data, pos, n.toInt())
        pos += n.toInt()
        return s
    }
    /** u64 varint as a Long bit pattern. */
    fun varint(): Long {
        var v = 0L
        var shift = 0
        while (true) {
            val b = byte()
            if (shift == 63 && b > 1) verr("Corrupt")
            v = v or ((b and 0x7f).toLong() shl shift)
            if (b and 0x80 == 0) return v
            shift += 7
            if (shift > 63) verr("Corrupt")
        }
    }
    fun svarint(): Long = unzigzag(varint())
    fun u8(): Int = byte()
    fun u16(): Int { if (rest() < 2) verr("Corrupt"); val v = rdU16(data, pos); pos += 2; return v }
    fun i32(): Int { if (rest() < 4) verr("Corrupt"); val v = rdI32(data, pos); pos += 4; return v }
    fun u32(): Long = i32().toLong() and 0xffffffffL
    fun i64(): Long { if (rest() < 8) verr("Corrupt"); val v = rdI64(data, pos); pos += 8; return v }
    fun f64(): Double = Double.fromBits(i64())
    /** varint length + bytes, as a byte string. */
    fun lstr(): String {
        val n = varint()
        if (ucmp(n, rest().toLong()) > 0) verr("Corrupt")
        return takeStr(n)
    }
    /** u16 length + bytes (proto strings). */
    fun str16(): String = takeStr(u16().toLong())
}

/**
 * std.fmt.parseFloat(f64, s): optional sign; "inf", "infinity", "nan" in any
 * case; decimal digits with an optional point and exponent ("1.", ".5",
 * "1e-3"); hex floats ("0x1.8p3"); '_' between digits. Null otherwise.
 */
fun parseF64(s0: String): Double? {
    if (s0.isEmpty()) return null
    var s = s0
    var neg = false
    if (s[0] == '+' || s[0] == '-') {
        neg = s[0] == '-'
        s = s.substring(1)
    }
    val low = s.lowercase()
    if (low == "inf" || low == "infinity") return if (neg) Double.NEGATIVE_INFINITY else Double.POSITIVE_INFINITY
    if (low == "nan") return Double.NaN
    if (low.startsWith("0x")) return parseHexFloat(low.substring(2), neg)
    // validate: digits [. digits] [e [+-] digits], with '_' only between digits
    val sb = StringBuilder()
    var i = 0
    var mant = 0
    var sawPoint = false
    fun digitsUntil(stopAtPoint: Boolean): Int {
        var n = 0
        while (i < s.length) {
            val c = s[i]
            if (c in '0'..'9') { sb.append(c); n++; i++ }
            else if (c == '_' && n > 0 && i + 1 < s.length && s[i + 1] in '0'..'9') i++
            else break
        }
        return n
    }
    mant += digitsUntil(true)
    if (i < s.length && s[i] == '.') {
        sawPoint = true
        sb.append('.')
        i++
        mant += digitsUntil(false)
    }
    if (mant == 0) return null
    if (i < s.length && (s[i] == 'e' || s[i] == 'E')) {
        sb.append('e')
        i++
        if (i < s.length && (s[i] == '+' || s[i] == '-')) { sb.append(s[i]); i++ }
        if (digitsUntil(false) == 0) return null
    }
    if (i != s.length) return null
    if (sawPoint && sb.endsWith(".")) sb.append('0')
    if (sb.startsWith(".")) sb.insert(0, '0')
    val v = sb.toString().toDoubleOrNull() ?: return null
    return if (neg) -v else v
}

private fun parseHexFloat(s: String, neg: Boolean): Double? {
    var i = 0
    var mant = 0.0
    var exp = 0
    var nd = 0
    fun hex(c: Char): Int = when (c) { in '0'..'9' -> c - '0'; in 'a'..'f' -> c - 'a' + 10; else -> -1 }
    while (i < s.length && (hex(s[i]) >= 0 || s[i] == '_')) { if (s[i] != '_') { mant = mant * 16 + hex(s[i]); nd++ }; i++ }
    if (i < s.length && s[i] == '.') {
        i++
        while (i < s.length && (hex(s[i]) >= 0 || s[i] == '_')) { if (s[i] != '_') { mant = mant * 16 + hex(s[i]); exp -= 4; nd++ }; i++ }
    }
    if (nd == 0) return null
    if (i < s.length && s[i] == 'p') {
        i++
        val e = parseI64(s.substring(i)) ?: return null
        exp += e.coerceIn(-100000, 100000).toInt()
        i = s.length
    }
    if (i != s.length) return null
    var v = mant
    // scale by 2^exp in steps that stay finite
    var e = exp
    while (e > 0) { val k = minOf(e, 1000); v *= 2.0.pow(k); e -= k }
    while (e < 0) { val k = minOf(-e, 1000); v /= 2.0.pow(k); e += k }
    return if (neg) -v else v
}

private fun Double.pow(k: Int): Double {
    var r = 1.0
    repeat(k) { r *= this }
    return r
}

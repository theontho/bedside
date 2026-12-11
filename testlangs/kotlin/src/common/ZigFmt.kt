package vitals

// Zig's "{d}" / "{d:.N}" float formatting: a port of testlangs/c/src/zigfmt.c,
// which ports binaryToDecimal() (Ryu) and formatDecimal()/round() from Zig
// 0.17's lib/std/fmt/float.zig (MIT, Copyright (c) Zig contributors; Ryu by
// Ulf Adams, Apache-2.0 or BSL-1.0). The integer fast path is the C port's:
// whole numbers below 2^53 are their own shortest digits.

private const val POW5_INV_BITCOUNT = 125
private const val POW5_BITCOUNT = 125

private fun log10Pow2(e: Int): Int = ((e.toULong() * 169464822037455UL) shr 49).toInt()
private fun log10Pow5(e: Int): Int = ((e.toULong() * 196742565691928UL) shr 48).toInt()
private fun pow5Bits(e: Int): Int = (((e.toULong() * 163391164108059UL) shr 46) + 1UL).toInt()

private fun pow5Factor(v0: ULong): Int {
    var v = v0
    var n = 0
    while (v > 0UL) {
        if (v % 5UL != 0UL) return n
        n++
        v /= 5UL
    }
    return 0
}

private fun multipleOfPow5(v: ULong, p: Int): Boolean = pow5Factor(v) >= p
private fun multipleOfPow2(v: ULong, p: Int): Boolean = (v and ((1UL shl p) - 1UL)) == 0UL

/** High 64 bits of the 128-bit product a*b. */
internal fun umulh(a: ULong, b: ULong): ULong {
    val aLo = a and 0xffffffffUL
    val aHi = a shr 32
    val bLo = b and 0xffffffffUL
    val bHi = b shr 32
    val ll = aLo * bLo
    val lh = aLo * bHi
    val hl = aHi * bLo
    val hh = aHi * bHi
    val mid = (ll shr 32) + (lh and 0xffffffffUL) + (hl and 0xffffffffUL)
    return hh + (lh shr 32) + (hl shr 32) + (mid shr 32)
}

private fun mulShift64(m: ULong, tab: LongArray, idx: Int, j: Int): ULong {
    if (j >= 128) return 0UL
    val mul0 = tab[2 * idx].toULong()
    val mul1 = tab[2 * idx + 1].toULong()
    // b0 = m*mul0, b2 = m*mul1; ((b0 >> 64) + b2) >> (j - 64)
    val b0hi = umulh(m, mul0)
    val b2lo = m * mul1
    val b2hi = umulh(m, mul1)
    val sumLo = b2lo + b0hi
    val sumHi = b2hi + (if (sumLo < b2lo) 1UL else 0UL)
    val s = j - 64
    return if (s == 0) sumLo else (sumLo shr s) or (sumHi shl (64 - s))
}

/** A decimal mantissa and exponent (Ryu's output); reusable scratch for zfmtInto. */
class ZDec(var mant: ULong = 0UL, var exp10: Int = 0)

private fun ryu64(bits: ULong, out: ZDec): ZDec {
    val ieeeMantissa = bits and ((1UL shl 52) - 1UL)
    val ieeeExponent = ((bits shr 52) and 0x7ffUL).toInt()
    if (ieeeExponent == 0 && ieeeMantissa == 0UL) { out.mant = 0UL; out.exp10 = 0; return out }
    val e2: Int
    val m2: ULong
    if (ieeeExponent == 0) {
        e2 = 1 - 1023 - 52 - 2
        m2 = ieeeMantissa
    } else {
        e2 = ieeeExponent - 1023 - 52 - 2
        m2 = (1UL shl 52) or ieeeMantissa
    }
    val acceptBounds = (m2 and 1UL) == 0UL
    val mv = 4UL * m2
    val mmShift: ULong = if (ieeeMantissa != 0UL || ieeeExponent == 0) 1UL else 0UL

    var vr: ULong
    var vp: ULong
    var vm: ULong
    val e10: Int
    var vmTz = false
    var vrTz = false
    if (e2 >= 0) {
        val q = log10Pow2(e2) - (if (e2 > 3) 1 else 0)
        e10 = q
        val k = POW5_INV_BITCOUNT + pow5Bits(q) - 1
        val i = -e2 + q + k
        vr = mulShift64(4UL * m2, POW5_INV_SPLIT, q, i)
        vp = mulShift64(4UL * m2 + 2UL, POW5_INV_SPLIT, q, i)
        vm = mulShift64(4UL * m2 - 1UL - mmShift, POW5_INV_SPLIT, q, i)
        if (q <= 21) {
            if (mv % 5UL == 0UL) vrTz = multipleOfPow5(mv, q)
            else if (acceptBounds) vmTz = multipleOfPow5(mv - 1UL - mmShift, q)
            else vp -= if (multipleOfPow5(mv + 2UL, q)) 1UL else 0UL
        }
    } else {
        val q = log10Pow5(-e2) - (if (-e2 > 1) 1 else 0)
        e10 = q + e2
        val i = -e2 - q
        val k = pow5Bits(i) - POW5_BITCOUNT
        val j = q - k
        vr = mulShift64(4UL * m2, POW5_SPLIT, i, j)
        vp = mulShift64(4UL * m2 + 2UL, POW5_SPLIT, i, j)
        vm = mulShift64(4UL * m2 - 1UL - mmShift, POW5_SPLIT, i, j)
        if (q <= 1) {
            vrTz = true
            if (acceptBounds) vmTz = mmShift == 1UL
            else vp -= 1UL
        } else if (q < 63) {
            vrTz = multipleOfPow2(mv, q)
        }
    }

    var removed = 0
    var last = 0UL
    while (vp / 10UL > vm / 10UL) {
        vmTz = vmTz && vm % 10UL == 0UL
        vrTz = vrTz && last == 0UL
        last = vr % 10UL
        vr /= 10UL
        vp /= 10UL
        vm /= 10UL
        removed++
    }
    if (vmTz) {
        while (vm % 10UL == 0UL) {
            vrTz = vrTz && last == 0UL
            last = vr % 10UL
            vr /= 10UL
            vp /= 10UL
            vm /= 10UL
            removed++
        }
    }
    if (vrTz && last == 5UL && vr % 2UL == 0UL) last = 4UL
    val up = (vr == vm && (!acceptBounds || !vmTz)) || last >= 5UL
    out.mant = vr + (if (up) 1UL else 0UL)
    out.exp10 = e10 + removed
    return out
}

private fun shortest(v0: Double, out: ZDec): ZDec {
    val v = kotlin.math.abs(v0)
    if (v < 9007199254740992.0 && v == v.toLong().toDouble()) { out.mant = v.toLong().toULong(); out.exp10 = 0; return out }
    return ryu64(v.toRawBits().toULong(), out)
}

private fun decLen(v0: ULong): Int {
    var v = v0
    var n = 1
    while (v >= 10UL) { v /= 10UL; n++ }
    return n
}

private fun pow10ish(n0: ULong): Boolean {
    var n = n0
    while (n != 0UL) {
        if (n % 10UL != 0UL) return false
        n /= 10UL
    }
    return true
}

/** Zig's "{d}" (prec < 0) or "{d:.prec}" for an f64. */
fun zfmt(v: Double, prec: Int = -1): String {
    val b = Buf(32)
    zfmtInto(b, v, prec, ZDec())
    return b.toBstr()
}

/** Write `olen` decimal digits of m (zero-padded on the left) at b's end. */
private fun putDigits(b: Buf, m0: ULong, olen: Int) {
    b.ensure(olen)
    var m = m0
    var p = b.len + olen
    while (p > b.len) {
        b.a[--p] = ('0'.code + (m % 10UL).toInt()).toByte()
        m /= 10UL
    }
    b.len += olen
}

/** zfmt written straight into b (no String); d is caller-owned scratch. */
fun zfmtInto(b: Buf, v: Double, prec: Int, d: ZDec) {
    if (v.isNaN()) { b.str(if (v.toRawBits() < 0) "-nan" else "nan"); return }
    if (v.isInfinite()) { b.str(if (v < 0) "-inf" else "inf"); return }
    val neg = v.toRawBits() < 0
    shortest(v, d)
    var m = d.mant
    var e = d.exp10
    var olen = decLen(m)
    if (prec >= 0) {
        var roundDigit = 0L
        if (e > 0) {
            roundDigit = (olen - 1).toLong() + prec + e
        } else {
            val minExp = (-e).toLong()
            if (prec.toLong() + olen > minExp) roundDigit = prec.toLong() + olen - minExp
        }
        if (roundDigit < olen) {
            var i = roundDigit + 1
            while (i < olen) { m /= 10UL; e++; i++ }
            if (m % 10UL >= 5UL) {
                m = m / 10UL + 1UL
                e++
                if (pow10ish(m)) { m /= 10UL; e++ }
            }
        }
        olen = decLen(m)
    }
    if (neg) b.byte('-'.code)
    val dp = e + olen
    if (dp <= 0) {
        b.byte('0'.code); b.byte('.'.code)
        val dpi = b.len
        b.repeatByte('0'.code, -dp)
        putDigits(b, m, olen)
        if (prec >= 0) {
            val written = b.len - dpi
            if (prec > written) b.repeatByte('0'.code, prec - written)
            b.len = dpi + prec - (if (prec == 0) 1 else 0)
        }
    } else if (dp >= olen) {
        putDigits(b, m, olen)
        b.repeatByte('0'.code, dp - olen)
        if (prec > 0) {
            b.byte('.'.code)
            b.repeatByte('0'.code, prec)
        }
    } else {
        // digits[0, dp) '.' digits[dp, olen): write them all, then open the gap for the point.
        val p = b.len
        putDigits(b, m, olen)
        b.ensure(1)
        b.a.copyInto(b.a, p + dp + 1, p + dp, p + olen)
        b.a[p + dp] = '.'.code.toByte()
        b.len++
        val dpi = p + dp + 1
        if (prec >= 0) {
            val written = olen - dp
            if (prec > written) b.repeatByte('0'.code, prec - written)
            b.len = dpi + prec - (if (prec == 0) 1 else 0)
        }
    }
}

/** Zig's "{d:N.P}" style helpers: pad on the left to width w. */
fun zfmtw(v: Double, prec: Int, w: Int): String = zfmt(v, prec).padStart(w)

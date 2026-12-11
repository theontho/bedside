package vitals

// The .xz / LZMA2 decoder of import.zig (xzText/xzBody/lzma2Decompress).
// LZMA2/LZMA follows Zig's std.compress.lzma2 (the whole block is the
// window); the container is verified as Zig's xzText does: block header
// CRC32, reserved flag bits and declared sizes; each block's check (CRC32,
// CRC64 or SHA-256); the index; the footer; and every LZMA chunk's range
// coder must end at code 0. Errors: EndOfStream, NotXzStream or
// WrongChecksum for the 12-byte stream header, ReadFailed for anything
// after it. Bytes after the footer are ignored.

object Xz {
    private class Bad : Exception()

    private fun bad(): Nothing = throw Bad()

    private class In(val p: ByteArray, val n: Int, var pos: Int) {
        fun take(): Int {
            if (pos >= n) bad()
            return p[pos++].toInt() and 0xff
        }
        fun be16(): Int {
            if (n - pos < 2) bad()
            val v = ((p[pos].toInt() and 0xff) shl 8) or (p[pos + 1].toInt() and 0xff)
            pos += 2
            return v
        }
        /** Reader.takeLeb128(u64) */
        fun leb(): Long {
            var v = 0L
            for (it in 0 until 10) {
                var b = take()
                v = v or ((b and 0x7f).toLong() shl (7 * it))
                if (it == 9) {
                    var fits = ((b and 0x7f) shr 1) == 0
                    while (b and 0x80 != 0) {
                        b = take()
                        if (b and 0x7f != 0) fits = false
                    }
                    if (!fits) bad()
                    return v
                }
                if (b and 0x80 == 0) return v
            }
            bad()
        }
    }

    /** The output, growable. */
    private class OutB {
        var a = ByteArray(1 shl 16)
        var len = 0
        fun ensure(n: Int) {
            val need = len.toLong() + n
            if (need > a.size) {
                if (need > Int.MAX_VALUE - 16) verr("OutOfMemory")
                var c = a.size.toLong()
                while (c < need) c *= 2
                a = a.copyOf(minOf(c, (Int.MAX_VALUE - 16).toLong()).toInt())
            }
        }
        fun byte(b: Int) { ensure(1); a[len++] = b.toByte() }
    }

    // ------------------------------------------------------------ range coder

    private class Rc(val r: In) {
        var range = 0
        var code = 0
        fun init() {
            if (r.take() != 0) bad()
            if (r.n - r.pos < 4) bad()
            code = ((r.p[r.pos].toInt() and 0xff) shl 24) or ((r.p[r.pos + 1].toInt() and 0xff) shl 16) or
                ((r.p[r.pos + 2].toInt() and 0xff) shl 8) or (r.p[r.pos + 3].toInt() and 0xff)
            r.pos += 4
            range = -1
        }
        private fun norm() {
            if (Integer_ult(range, 0x01000000)) {
                val b = r.take()
                range = range shl 8
                code = (code shl 8) xor b
            }
        }
        fun bit(probs: ShortArray, i: Int): Int {
            val prob = probs[i].toInt() and 0xffff
            val bound = (range ushr 11) * prob
            val b: Int
            if (Integer_ult(code, bound)) {
                probs[i] = (prob + ((0x800 - prob) ushr 5)).toShort()
                range = bound
                b = 0
            } else {
                probs[i] = (prob - (prob ushr 5)).toShort()
                code -= bound
                range -= bound
                b = 1
            }
            norm()
            return b
        }
        fun direct(count: Int): Int {
            var v = 0
            for (i in 0 until count) {
                range = range ushr 1
                val bit = if (!Integer_ult(code, range)) 1 else 0
                if (bit == 1) code -= range
                norm()
                v = (v shl 1) xor bit
            }
            return v
        }
        fun tree(bits: Int, probs: ShortArray, off: Int): Int {
            var t = 1
            for (i in 0 until bits) t = (t shl 1) xor bit(probs, off + t)
            return t - (1 shl bits)
        }
        fun rtree(bits: Int, probs: ShortArray, off: Int): Int {
            var v = 0
            var t = 1
            for (i in 0 until bits) {
                val b = bit(probs, off + t)
                t = (t shl 1) xor b
                v = v xor (b shl i)
            }
            return v
        }
    }

    private fun Integer_ult(a: Int, b: Int): Boolean = (a xor Int.MIN_VALUE) < (b xor Int.MIN_VALUE)

    // ------------------------------------------------------------ LZMA

    private class Len {
        // choice, choice2, low[16][8], mid[16][8], high[256]
        val p = ShortArray(2 + 128 + 128 + 256)
        fun reset() = p.fill(0x400)
        fun decode(rc: Rc, ps: Int): Int {
            if (rc.bit(p, 0) == 0) return rc.tree(3, p, 2 + ps * 8)
            if (rc.bit(p, 1) == 0) return rc.tree(3, p, 130 + ps * 8) + 8
            return rc.tree(8, p, 258) + 16
        }
    }

    private class Lzma(val out: OutB) {
        var lc = 0
        var lp = 0
        var pb = 0
        val lit = ShortArray(0x300 shl 4)
        val posSlot = ShortArray(4 * 64)
        val align = ShortArray(16)
        val posDec = ShortArray(115)
        val isMatch = ShortArray(192)
        val isRep = ShortArray(12)
        val g0 = ShortArray(12)
        val g1 = ShortArray(12)
        val g2 = ShortArray(12)
        val rep0long = ShortArray(192)
        var state = 0
        val rep = LongArray(4)
        val len = Len()
        val rlen = Len()
        var dict = 0

        fun reset(lc: Int, lp: Int, pb: Int) {
            this.lc = lc; this.lp = lp; this.pb = pb
            lit.fill(0x400, 0, 0x300 shl (lc + lp))
            for (a in arrayOf(posSlot, align, posDec, isMatch, isRep, g0, g1, g2, rep0long)) a.fill(0x400)
            state = 0
            rep.fill(0)
            len.reset()
            rlen.reset()
        }

        fun winLen(): Int = out.len - dict

        fun append(n: Int, dist: Long) {
            val have = winLen().toLong()
            if (dist > have) bad()
            out.ensure(n)
            val p = out.a
            val at = out.len
            val d = dist.toInt()
            for (i in 0 until n) p[at + i] = p[at + i - d]
            out.len += n
        }

        fun literal(rc: Rc): Int {
            val wl = winLen()
            val prev = if (wl > 0) out.a[out.len - 1].toInt() and 0xff else 0
            val ls = ((wl and ((1 shl lp) - 1)) shl lc) + (prev shr (8 - lc))
            val base = ls * 0x300
            var res = 1
            if (state >= 7) {
                val dist = rep[0] + 1
                if (dist > wl) bad()
                var mb = out.a[out.len - dist.toInt()].toInt() and 0xff
                while (res < 0x100) {
                    val mbit = (mb shr 7) and 1
                    mb = mb shl 1
                    val b = rc.bit(lit, base + ((1 + mbit) shl 8) + res)
                    res = (res shl 1) xor b
                    if (mbit != b) break
                }
            }
            while (res < 0x100) res = (res shl 1) xor rc.bit(lit, base + res)
            return res - 0x100
        }

        fun distance(rc: Rc, l: Int): Long {
            val lst = minOf(l, 3)
            val slot = rc.tree(6, posSlot, lst * 64)
            if (slot < 4) return slot.toLong()
            val ndb = (slot shr 1) - 1
            var res = (2L xor (slot and 1).toLong()) shl ndb
            if (slot < 14) {
                res += rc.rtree(ndb, posDec, (res - slot).toInt()).toLong()
            } else {
                res += (rc.direct(ndb - 4).toLong() and 0xffffffffL) shl 4
                res += rc.rtree(4, align, 0).toLong()
            }
            return res
        }

        /** false = more, true = end marker */
        fun step(rc: Rc): Boolean {
            val ps = winLen() and ((1 shl pb) - 1)
            if (rc.bit(isMatch, (state shl 4) + ps) == 0) {
                val l = literal(rc)
                out.byte(l)
                state = if (state < 4) 0 else if (state < 10) state - 3 else state - 6
                return false
            }
            val l: Int
            if (rc.bit(isRep, state) == 1) {
                if (rc.bit(g0, state) == 0) {
                    if (rc.bit(rep0long, (state shl 4) + ps) == 0) {
                        state = if (state < 7) 9 else 11
                        append(1, rep[0] + 1)
                        return false
                    }
                } else {
                    val idx = if (rc.bit(g1, state) == 0) 1 else if (rc.bit(g2, state) == 1) 3 else 2
                    val dist = rep[idx]
                    for (i in idx downTo 1) rep[i] = rep[i - 1]
                    rep[0] = dist
                }
                l = rlen.decode(rc, ps)
                state = if (state < 7) 8 else 11
            } else {
                rep[3] = rep[2]; rep[2] = rep[1]; rep[1] = rep[0]
                l = len.decode(rc, ps)
                state = if (state < 7) 7 else 10
                val r0 = distance(rc, l)
                rep[0] = r0
                if (r0 == 0xFFFFFFFFL) { if (rc.code == 0) return true else bad() }
            }
            append(l + 2, rep[0] + 1)
            return false
        }
    }

    // ------------------------------------------------------------ LZMA2

    private fun chunk(d: Lzma, r: In, status: Int) {
        if (status and 0x80 == 0) bad()
        val reset = (status shr 5) and 3
        val lo = r.be16()
        val unpacked = (((status and 0x1f).toLong() shl 16) or lo.toLong()) + 1
        val packed = r.be16() + 1
        if (reset == 3) d.dict = d.out.len
        if (reset >= 1) {
            var lc = d.lc
            var lp = d.lp
            var pb = d.pb
            if (reset >= 2) {
                var p = r.take()
                if (p >= 225) bad()
                lc = p % 9
                p /= 9
                lp = p % 5
                pb = p / 5
                if (lc + lp > 4) bad()
            }
            d.reset(lc, lp, pb)
        }
        val expect = d.winLen().toLong() + unpacked
        val start = r.pos
        val rc = Rc(r)
        rc.init()
        while (d.winLen() < expect) {
            if (d.step(rc)) break
        }
        if (d.winLen().toLong() != expect) bad()
        if (r.pos - start != packed) bad()
        if (rc.code != 0) bad()
    }

    private fun block(d: Lzma, r: In): Long {
        val start = r.pos
        d.dict = d.out.len
        d.reset(0, 0, 0)
        while (true) {
            val st = r.take()
            if (st == 0) break
            if (st == 1 || st == 2) {
                val n = r.be16() + 1
                if (st == 1) d.dict = d.out.len
                if (r.n - r.pos < n) bad()
                d.out.ensure(n)
                r.p.copyInto(d.out.a, d.out.len, r.pos, r.pos + n)
                d.out.len += n
                r.pos += n
            } else chunk(d, r, st)
        }
        return (r.pos - start).toLong()
    }

    // ------------------------------------------------------------ checks

    private val K = longArrayOf(
        0x428a2f98L, 0x71374491L, 0xb5c0fbcfL, 0xe9b5dba5L, 0x3956c25bL, 0x59f111f1L, 0x923f82a4L, 0xab1c5ed5L,
        0xd807aa98L, 0x12835b01L, 0x243185beL, 0x550c7dc3L, 0x72be5d74L, 0x80deb1feL, 0x9bdc06a7L, 0xc19bf174L,
        0xe49b69c1L, 0xefbe4786L, 0x0fc19dc6L, 0x240ca1ccL, 0x2de92c6fL, 0x4a7484aaL, 0x5cb0a9dcL, 0x76f988daL,
        0x983e5152L, 0xa831c66dL, 0xb00327c8L, 0xbf597fc7L, 0xc6e00bf3L, 0xd5a79147L, 0x06ca6351L, 0x14292967L,
        0x27b70a85L, 0x2e1b2138L, 0x4d2c6dfcL, 0x53380d13L, 0x650a7354L, 0x766a0abbL, 0x81c2c92eL, 0x92722c85L,
        0xa2bfe8a1L, 0xa81a664bL, 0xc24b8b70L, 0xc76c51a3L, 0xd192e819L, 0xd6990624L, 0xf40e3585L, 0x106aa070L,
        0x19a4c116L, 0x1e376c08L, 0x2748774cL, 0x34b0bcb5L, 0x391c0cb3L, 0x4ed8aa4aL, 0x5b9cca4fL, 0x682e6ff3L,
        0x748f82eeL, 0x78a5636fL, 0x84c87814L, 0x8cc70208L, 0x90befffaL, 0xa4506cebL, 0xbef9a3f7L, 0xc67178f2L,
    ).map { it.toInt() }.toIntArray()

    private fun rotr(x: Int, n: Int): Int = (x ushr n) or (x shl (32 - n))

    private fun shaBlock(h: IntArray, p: ByteArray, off: Int, w: IntArray) {
        for (i in 0 until 16) {
            val o = off + 4 * i
            w[i] = ((p[o].toInt() and 0xff) shl 24) or ((p[o + 1].toInt() and 0xff) shl 16) or ((p[o + 2].toInt() and 0xff) shl 8) or (p[o + 3].toInt() and 0xff)
        }
        for (i in 16 until 64) {
            val s0 = rotr(w[i - 15], 7) xor rotr(w[i - 15], 18) xor (w[i - 15] ushr 3)
            val s1 = rotr(w[i - 2], 17) xor rotr(w[i - 2], 19) xor (w[i - 2] ushr 10)
            w[i] = w[i - 16] + s0 + w[i - 7] + s1
        }
        var a = h[0]; var b = h[1]; var c = h[2]; var d = h[3]; var e = h[4]; var f = h[5]; var g = h[6]; var hh = h[7]
        for (i in 0 until 64) {
            val t1 = hh + (rotr(e, 6) xor rotr(e, 11) xor rotr(e, 25)) + ((e and f) xor (e.inv() and g)) + K[i] + w[i]
            val t2 = (rotr(a, 2) xor rotr(a, 13) xor rotr(a, 22)) + ((a and b) xor (a and c) xor (b and c))
            hh = g; g = f; f = e; e = d + t1; d = c; c = b; b = a; a = t1 + t2
        }
        h[0] += a; h[1] += b; h[2] += c; h[3] += d; h[4] += e; h[5] += f; h[6] += g; h[7] += hh
    }

    fun sha256(p: ByteArray, off: Int, n0: Int): ByteArray {
        val h = longArrayOf(0x6a09e667L, 0xbb67ae85L, 0x3c6ef372L, 0xa54ff53aL, 0x510e527fL, 0x9b05688cL, 0x1f83d9abL, 0x5be0cd19L).map { it.toInt() }.toIntArray()
        val w = IntArray(64)
        val bits = n0.toLong() * 8
        var n = n0
        var o = off
        while (n >= 64) { shaBlock(h, p, o, w); o += 64; n -= 64 }
        val tail = ByteArray(128)
        p.copyInto(tail, 0, o, o + n)
        tail[n] = 0x80.toByte()
        val tl = if (n + 9 <= 64) 64 else 128
        for (i in 0 until 8) tail[tl - 1 - i] = (bits ushr (8 * i)).toByte()
        shaBlock(h, tail, 0, w)
        if (tl == 128) shaBlock(h, tail, 64, w)
        val out = ByteArray(32)
        for (i in 0 until 8) for (j in 0 until 4) out[4 * i + j] = (h[i] ushr (24 - 8 * j)).toByte()
        return out
    }

    // ------------------------------------------------------------ container

    private fun readBlock(d: Lzma, r: In, check: Int, checkLen: Int): LongArray {
        val hsize = ((r.p[r.pos].toInt() and 0xff) + 1) * 4
        if (r.n - r.pos < hsize) bad()
        val h0 = r.pos
        r.pos += hsize
        if (Crc.crc32(r.p, h0, hsize - 4) != rdU32(r.p, h0 + hsize - 4)) bad()
        val hr = In(r.p, h0 + hsize - 4, h0 + 1)
        val flags = hr.take()
        if (flags and 0x3c != 0) bad()
        if (flags and 0x03 != 0) bad()
        val hasPacked = flags and 0x40 != 0
        val hasUnpacked = flags and 0x80 != 0
        val packed = if (hasPacked) hr.leb() else 0
        val unpacked = if (hasUnpacked) hr.leb() else 0
        if (hr.leb() != 0x21L) bad()
        if (hr.leb() != 1L) bad()
        hr.take()
        for (i in hr.pos until hr.n) if (r.p[i].toInt() != 0) bad()
        val before = d.out.len
        val got = block(d, r)
        val dlen = d.out.len - before
        if (hasPacked && packed != got) bad()
        if (hasUnpacked && unpacked != dlen.toLong()) bad()
        val pad = ((4 - (hsize + got) % 4) % 4).toInt()
        if (r.n - r.pos < pad) bad()
        for (i in 0 until pad) if (r.p[r.pos + i].toInt() != 0) bad()
        r.pos += pad
        if (r.n - r.pos < checkLen) bad()
        val want = r.pos
        r.pos += checkLen
        val ok = when (check) {
            0x01 -> Crc.crc32(d.out.a, before, dlen) == rdU32(r.p, want)
            0x04 -> Crc.crc64(d.out.a, before, dlen) == rdI64(r.p, want)
            0x0a -> sha256(d.out.a, before, dlen).contentEquals(r.p.copyOfRange(want, want + 32))
            else -> true
        }
        if (!ok) bad()
        return longArrayOf(hsize + got + checkLen, dlen.toLong())
    }

    private fun finish(r: In, recs: List<LongArray>) {
        val istart = r.pos
        r.pos++
        if (r.leb() != recs.size.toLong()) bad()
        for (rec in recs) {
            if (r.leb() != rec[0]) bad()
            if (r.leb() != rec[1]) bad()
        }
        val pad = (4 - (r.pos - istart) % 4) % 4
        if (r.n - r.pos < pad) bad()
        for (i in 0 until pad) if (r.p[r.pos + i].toInt() != 0) bad()
        r.pos += pad
        val isz = r.pos - istart
        if (r.n - r.pos < 4 || Crc.crc32(r.p, istart, isz) != rdU32(r.p, r.pos)) bad()
        r.pos += 4
        if (r.n - r.pos < 12) bad()
        val f = r.pos
        r.pos += 12
        if (Crc.crc32(r.p, f + 4, 6) != rdU32(r.p, f)) bad()
        if ((rdU32(r.p, f + 4) + 1) * 4 != isz.toLong() + 4) bad()
        if (r.p[f + 8] != r.p[6] || r.p[f + 9] != r.p[7] || r.p[f + 10] != 'Y'.code.toByte() || r.p[f + 11] != 'Z'.code.toByte()) bad()
    }

    private fun body(p: ByteArray, n: Int, out: OutB) {
        if (p[6].toInt() != 0 || (p[7].toInt() and 0xf0) != 0) bad()
        val check = p[7].toInt() and 0xff
        val checkLen = when (check) { 0x00 -> 0; 0x01 -> 4; 0x04 -> 8; 0x0a -> 32; else -> bad() }
        val r = In(p, n, 12)
        val d = Lzma(out)
        val recs = ArrayList<LongArray>()
        while (true) {
            if (r.pos >= r.n) bad()
            if (r.p[r.pos].toInt() == 0) break
            recs.add(readBlock(d, r, check, checkLen))
        }
        finish(r, recs)
    }

    /** The first xz stream of `blob`, decompressed, as a byte string. VErr as Zig's xzText. */
    fun text(blob: ByteArray, n: Int = blob.size): String {
        val magic = byteArrayOf(0xFD.toByte(), '7'.code.toByte(), 'z'.code.toByte(), 'X'.code.toByte(), 'Z'.code.toByte(), 0)
        if (n < 6) verr("EndOfStream")
        for (i in 0 until 6) if (blob[i] != magic[i]) verr("NotXzStream")
        if (n < 12) verr("EndOfStream")
        if (Crc.crc32(blob, 6, 2) != rdU32(blob, 8)) verr("WrongChecksum")
        val out = OutB()
        try { body(blob, n, out) } catch (e: Bad) { verr("ReadFailed") } catch (e: IndexOutOfBoundsException) { verr("ReadFailed") }
        return bs(out.a, 0, out.len)
    }
}

package vitals

// codec.zig: integer columns to compact bytes (docs/FORMAT.md, "Column
// encoding"): presence runs, a mode byte (empty, constant, frame of
// reference, delta, delta of delta), then mode headers and Simple-8b words.
// u64 values are kept in Long bit patterns; arithmetic on stored values
// wraps (Zig's -% and +%), comparisons that Zig makes on u64 use ucmp/ult.

object Codec {
    enum class Mode(val v: Int) { empty(0), constant(1), frame(2), delta(3), dod(4) }

    private val selCount = intArrayOf(240, 120, 60, 30, 20, 15, 12, 10, 8, 7, 6, 5, 4, 3, 2, 1)
    private val selBits = intArrayOf(0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 10, 12, 15, 20, 30, 60)

    const val MAX_SIMPLE8B: Long = (1L shl 60) - 1

    private fun bitsNeeded(v: Long): Int = if (v == 0L) 0 else 64 - v.countLeadingZeroBits()

    /** Encode u64 values (each <= MAX_SIMPLE8B) as Simple-8b words; returns the word count. */
    fun simple8bEncode(out: Buf, vals: LongArray, from: Int = 0, to: Int = vals.size): Int {
        var i = from
        var words = 0
        while (i < to) {
            val remaining = to - i
            var sel = 0
            while (sel < 16) {
                val n = minOf(selCount[sel], remaining)
                if (sel < 2 && remaining < selCount[sel]) { sel++; continue }
                val bits = selBits[sel]
                var ok = true
                for (k in i until i + n) if (bitsNeeded(vals[k]) > bits) { ok = false; break }
                if (ok) break
                sel++
            }
            check(sel < 16)
            val n = minOf(selCount[sel], remaining)
            var word = sel.toLong() shl 60
            if (sel >= 2) {
                val bits = selBits[sel]
                for (k in 0 until n) word = word or (vals[i + k] shl (bits * k))
            }
            out.i64(word)
            words++
            i += n
        }
        return words
    }

    /** Decode `nwords` words into out[from until to]; Corrupt unless they fill it exactly. */
    fun simple8bDecode(r: Reader, nwords: Int, out: LongArray, from: Int, to: Int) {
        var i = from
        for (w in 0 until nwords) {
            val word = r.i64()
            val sel = (word ushr 60).toInt()
            val n = selCount[sel]
            val bits = selBits[sel]
            val take = minOf(n, to - i)
            if (take == 0) verr("Corrupt")
            if (sel < 2) {
                if (n > to - i) verr("Corrupt")
                out.fill(0, i, i + n)
            } else {
                val mask = (1L shl bits) - 1
                for (k in 0 until take) out[i + k] = (word ushr (bits * k)) and mask
            }
            i += take
        }
        if (i != to) verr("Corrupt")
    }

    /** Reusable buffers for encoding and decoding. */
    class Scratch {
        var vals = LongArray(64)
        var nvals = 0
        var u = LongArray(64)
        var nu = 0
        val tmp = arrayOf(Buf(), Buf(), Buf(), Buf())

        fun pushVal(v: Long) {
            if (nvals == vals.size) vals = vals.copyOf(vals.size * 2)
            vals[nvals++] = v
        }
        fun pushU(v: Long) {
            if (nu == u.size) u = u.copyOf(u.size * 2)
            u[nu++] = v
        }
    }

    private class Overflow : Exception()

    private fun encodeMode(s: Scratch, out: Buf, mode: Mode, vals: LongArray, n: Int) {
        s.nu = 0
        when (mode) {
            Mode.empty -> {}
            Mode.constant -> out.svarint(vals[0])
            Mode.frame -> {
                var lo = vals[0]
                for (k in 0 until n) lo = minOf(lo, vals[k])
                out.svarint(lo)
                for (k in 0 until n) s.pushU(vals[k] - lo)
            }
            Mode.delta -> {
                out.svarint(vals[0])
                var prev = vals[0]
                for (k in 1 until n) {
                    s.pushU(zigzag(vals[k] - prev))
                    prev = vals[k]
                }
            }
            Mode.dod -> {
                out.svarint(vals[0])
                if (n >= 2) {
                    var pd = vals[1] - vals[0]
                    out.svarint(pd)
                    var prev = vals[1]
                    for (k in 2 until n) {
                        val d = vals[k] - prev
                        s.pushU(zigzag(d - pd))
                        pd = d
                        prev = vals[k]
                    }
                }
            }
        }
        if (mode == Mode.empty || mode == Mode.constant) return
        for (k in 0 until s.nu) if (ucmp(s.u[k], MAX_SIMPLE8B) > 0) throw Overflow()
        val words = s.tmp[3]
        words.clear()
        val nw = simple8bEncode(words, s.u, 0, s.nu)
        out.varint(nw.toLong())
        out.bytes(words.a, 0, words.len)
    }

    /** Encode one column of slots (MISSING = absent). Throws VErr("Overflow") when values span more than 2^60. */
    fun encodeColumn(s: Scratch, out: Buf, slots: LongArray, from: Int = 0, to: Int = slots.size) {
        s.nvals = 0
        run {
            var nruns = 0L
            var present = true
            var run = 0L
            val tmp = s.tmp[0]
            tmp.clear()
            for (i in from until to) {
                val p = slots[i] != MISSING
                if (p != present) {
                    tmp.varint(run)
                    nruns++
                    run = 0
                    present = p
                }
                run++
                if (p) s.pushVal(slots[i])
            }
            tmp.varint(run)
            nruns++
            out.varint(nruns)
            out.bytes(tmp.a, 0, tmp.len)
        }
        val vals = s.vals
        val n = s.nvals
        if (n == 0) { out.byte(Mode.empty.v); return }
        var allSame = true
        for (k in 0 until n) if (vals[k] != vals[0]) { allSame = false; break }
        if (allSame) {
            out.byte(Mode.constant.v)
            out.svarint(vals[0])
            return
        }
        var best: Mode? = null
        var bestLen = Int.MAX_VALUE
        for (m in arrayOf(Mode.frame, Mode.delta, Mode.dod)) {
            val cand = s.tmp[1]
            cand.clear()
            try { encodeMode(s, cand, m, vals, n) } catch (e: Overflow) { continue }
            if (cand.len < bestLen) {
                bestLen = cand.len
                best = m
                // swap tmp[1] and tmp[2]: the best candidate stays in tmp[2]
                val t = s.tmp[1]; s.tmp[1] = s.tmp[2]; s.tmp[2] = t
            }
        }
        val m = best ?: verr("Overflow")
        out.byte(m.v)
        out.bytes(s.tmp[2].a, 0, s.tmp[2].len)
    }

    private fun readWords(r: Reader, out: LongArray, from: Int, to: Int) {
        val nw = r.varint()
        if (ucmp(nw, (r.rest() / 8).toLong()) > 0) verr("Corrupt")
        simple8bDecode(r, nw.toInt(), out, from, to)
    }

    /** Decode one column into out[from until to]; any inconsistency is VErr("Corrupt"). */
    fun decodeColumn(r: Reader, out: LongArray, s: Scratch, from: Int = 0, to: Int = out.size) {
        val len = (to - from).toLong()
        val nruns = r.varint()
        if (nruns == 0L || ucmp(nruns, len + 1) > 0) verr("Corrupt")
        var pos = 0L
        var present = true
        var npresent = 0
        var k = 0L
        while (k < nruns) {
            val run = r.varint()
            if (ucmp(run, len - pos) > 0) verr("Corrupt")
            out.fill(if (present) 0 else MISSING, from + pos.toInt(), from + (pos + run).toInt())
            if (present) npresent += run.toInt()
            pos += run
            present = !present
            k++
        }
        if (pos != len) verr("Corrupt")
        val mode = r.byte()
        if (mode > 4) verr("Corrupt")
        if (mode == Mode.empty.v) {
            if (npresent != 0) verr("Corrupt")
            return
        }
        if (npresent == 0) verr("Corrupt")
        if (s.u.size < npresent) s.u = LongArray(npresent)
        val vals = s.u
        when (mode) {
            Mode.constant.v -> {
                val c = r.svarint()
                vals.fill(c, 0, npresent)
            }
            Mode.frame.v -> {
                val lo = r.svarint()
                readWords(r, vals, 0, npresent)
                for (j in 0 until npresent) vals[j] = lo + vals[j]
            }
            Mode.delta.v -> {
                var prev = r.svarint()
                readWords(r, vals, 1, npresent)
                vals[0] = prev
                for (j in 1 until npresent) {
                    prev += unzigzag(vals[j])
                    vals[j] = prev
                }
            }
            Mode.dod.v -> {
                var prev = r.svarint()
                vals[0] = prev
                if (npresent >= 2) {
                    var d = r.svarint()
                    prev += d
                    vals[1] = prev
                    readWords(r, vals, 2, npresent)
                    for (j in 2 until npresent) {
                        d += unzigzag(vals[j])
                        prev += d
                        vals[j] = prev
                    }
                } else readWords(r, vals, 0, 0)
            }
        }
        var j = 0
        for (i in from until to) {
            if (out[i] != MISSING) out[i] = vals[j++]
        }
    }
}

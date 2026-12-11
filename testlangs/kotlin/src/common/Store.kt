package vitals

// store.zig: chunk files, rollup tiers, retention and range queries (see
// docs/FORMAT.md). The query result types are in Result.kt, the tiers in
// Config.kt.

object Store {
    const val MAGIC = "VTLC"
    const val VERSION = 1
    const val HEADER_LEN = 28

    enum class Kind(val v: Int) { raw(0), rollup(1) }

    const val COL_N = 0
    const val COL_MIN = 1
    const val COL_AVG = 2
    const val COL_MAX = 3

    // ------------------------------------------------------------ writer

    class ChunkWriter(val scratch: Codec.Scratch, kind: Kind, start: Long, interval: Long, slots: Long) {
        val out = Buf(4096)
        val body = Buf(1024)
        var nseries = 0L
        val ncols = if (kind == Kind.raw) 1 else 4

        init {
            out.str(MAGIC)
            out.u16(VERSION)
            out.byte(kind.v)
            out.byte(0)
            out.i64(start)
            out.u32(interval)
            out.u32(slots)
            out.u32(0) // nseries, patched in finish
        }

        /** Each column holds `n` slots (cols[k][0 until n]); cols.size == ncols. */
        fun addSeries(name: String, scale: Long, cols: Array<LongArray>, n: Int = cols[0].size) {
            check(cols.size == ncols)
            body.clear()
            for (c in cols) Codec.encodeColumn(scratch, body, c, 0, n)
            out.lstr(name)
            out.varint(scale)
            out.byte(ncols)
            out.varint(body.len.toLong())
            out.bytes(body.a, 0, body.len)
            nseries++
        }

        /** Patch the series count, append the CRC; returns the encoded file (out.a[0 until out.len]). */
        fun finish(): Buf {
            out.putI32At(24, nseries.toInt())
            val crc = Crc.crc32(out.a, 0, out.len)
            out.u32(crc)
            return out
        }
    }

    // ------------------------------------------------------------ reader

    class Entry(val name: String, val scale: Long, val ncols: Int, val data: ByteArray, val bodyOff: Int, val bodyLen: Int)

    class ChunkReader private constructor(
        val data: ByteArray,
        val kind: Kind,
        val start: Long,
        val interval: Long,
        val slots: Long,
        val nseries: Long,
        val r: Reader,
    ) {
        var seen = 0L

        fun next(): Entry? {
            if (seen >= nseries) return null
            val name = r.lstr()
            val scale = r.varint()
            val ncols = r.byte()
            val blen = r.varint()
            if (ucmp(blen, r.rest().toLong()) > 0) verr("Corrupt")
            val off = r.pos
            r.skip(blen)
            seen++
            if (ncols != (if (kind == Kind.raw) 1 else 4)) verr("Corrupt")
            val sc = if (ucmp(scale, 0xffffffffL) > 0) 0xffffffffL else scale
            return Entry(name, sc, ncols, data, off, blen.toInt())
        }

        /** next() with any error as the end (Zig's `next() catch null`). */
        fun nextOrNull(): Entry? = try { next() } catch (e: VErr) { null }

        fun end(): Long = start + slots * interval

        companion object {
            fun open(data: ByteArray, len: Int = data.size): ChunkReader {
                if (len < HEADER_LEN + 4) verr("Corrupt")
                for (i in 0 until 4) if (data[i].toInt() != MAGIC[i].code) verr("Corrupt")
                val crc = rdU32(data, len - 4)
                if (Crc.crc32(data, 0, len - 4) != crc) verr("Corrupt")
                val r = Reader(data, 4, len - 4)
                if (r.u16() != VERSION) verr("Corrupt")
                val kind = when (r.byte()) { 0 -> Kind.raw; 1 -> Kind.rollup; else -> verr("Corrupt") }
                r.byte()
                val start = r.i64()
                val interval = r.u32()
                val slots = r.u32()
                val nseries = r.u32()
                if (interval == 0L || slots == 0L || slots > (1L shl 20)) verr("Corrupt")
                return ChunkReader(data, kind, start, interval, slots, nseries, r)
            }
        }
    }

    /** Decode all columns of an entry: outs[k][0 until n] for k < e.ncols. */
    fun decodeEntry(e: Entry, outs: Array<LongArray>, n: Int, s: Codec.Scratch) {
        val r = Reader(e.data, e.bodyOff, e.bodyOff + e.bodyLen)
        for (k in 0 until e.ncols) Codec.decodeColumn(r, outs[k], s, 0, n)
    }

    // ------------------------------------------------------------ paths

    fun tierDir(root: String, tier: String): String = "$root/$tier"

    fun chunkName(start: Long): String = "$start.vch"

    /** Parse "<start>.vch". */
    fun parseChunkName(name: String): Long? {
        if (!name.endsWith(".vch")) return null
        return parseI64(name.substring(0, name.length - 4))
    }

    /** Sorted chunk start times in a tier directory. */
    fun listChunks(dir: String): LongArray {
        val names = Os.listDir(dir) ?: return LongArray(0)
        val list = ArrayList<Long>()
        for (n in names) parseChunkName(n)?.let { list.add(it) }
        val a = list.toLongArray()
        a.sort()
        return a
    }

    private fun checkPath(p: String): String {
        if (p.length >= 1024) verr("NameTooLong")
        return p
    }

    fun readChunk(dir: String, start: Long): ByteArray = Os.readFile(checkPath("$dir/$start.vch"), 256L shl 20)

    // ------------------------------------------------------------ batch

    /**
     * Deferred durable writes, for import-host-telemetry (see "Durability" in
     * docs/FORMAT.md): chunks go to `.tmp-<name>` unsynced; `flush` syncs
     * them all, renames rollup tiers first, then raw chunks. `deinit`
     * without a flush deletes the pending temp files.
     */
    class Batch(val root: String) {
        val pending = ArrayList<Pair<String, String>>()

        fun deinit() {
            for ((d, n) in pending) {
                val t = "$d/.tmp-$n"
                if (t.length < 1024) Os.unlink(t)
            }
            pending.clear()
        }

        private fun find(dir: String, name: String): Boolean = pending.any { it.first == dir && it.second == name }

        /** The file to read for dir/name: its pending temp file, or itself. */
        fun path(dir: String, name: String): String =
            checkPath(if (find(dir, name)) "$dir/.tmp-$name" else "$dir/$name")

        fun write(dir: String, name: String, data: ByteArray, len: Int = data.size) {
            val tmp = checkPath("$dir/.tmp-$name")
            if (!find(dir, name)) pending.add(Pair(dir, name))
            val f = Os.open(tmp, O.WRONLY or O.CREAT or O.TRUNC, 0x180)
            try { f.writeAll(data, 0, len) } finally { f.close() }
        }

        fun flush() {
            if (pending.isEmpty()) return
            val rawDir = tierDir(root, "raw")
            for ((d, n) in pending) fsyncPath(checkPath("$d/.tmp-$n"))
            Os.fsyncDir(root)
            for (raw in booleanArrayOf(false, true)) {
                for ((d, n) in pending) {
                    if ((d == rawDir) != raw) continue
                    val tmp = checkPath("$d/.tmp-$n")
                    val fin = checkPath("$d/$n")
                    Os.rename(tmp, fin)
                }
                for (i in pending.indices) {
                    val d = pending[i].first
                    if ((d == rawDir) != raw) continue
                    var seen = false
                    for (k in 0 until i) seen = seen || pending[k].first == d
                    if (!seen) Os.fsyncDir(d)
                }
            }
            pending.clear()
        }

        companion object {
            const val LIMIT = 256
        }
    }

    private fun writeChunk(batch: Batch?, dir: String, name: String, data: Buf) {
        if (batch != null) return batch.write(dir, name, data.a, data.len)
        writeAtomic(dir, name, data.a.copyOf(data.len))
    }

    private fun readChunkIn(batch: Batch?, dir: String, start: Long): ByteArray? = try {
        if (batch == null) readChunk(dir, start) else Os.readFile(batch.path(dir, chunkName(start)), 256L shl 20)
    } catch (e: VErr) { null }

    // ------------------------------------------------------------ rollups

    /** One raw series as input to rollups (slots at raw interval). */
    class RawSeries(val name: String, val scale: Long, val vals: LongArray)

    private class Cols(slots: Int) {
        val c = Array(4) { LongArray(slots) }
    }

    /** The old chunk at cstart in dir, if it is a readable rollup chunk of this shape; else it is moved aside. */
    private fun openOld(batch: Batch?, dir: String, cstart: Long, tier: Tier, slots: Long): ChunkReader? {
        val d = readChunkIn(batch, dir, cstart) ?: return null
        val o = try { ChunkReader.open(d) } catch (e: VErr) {
            preserveCorrupt(dir, cstart)
            return null
        }
        if (o.slots != slots || o.interval != tier.interval || o.start != cstart || o.kind != Kind.rollup) {
            preserveCorrupt(dir, cstart)
            return null
        }
        return o
    }

    /**
     * Merge buckets computed from a raw window into the rollup chunk for
     * `tier`; the raw window starts at rawStart with rawInterval s per slot.
     */
    fun rollupInto(scratch: Codec.Scratch, root: String, tier: Tier, rawStart: Long, rawInterval: Long, raw: List<RawSeries>, batch: Batch?) {
        val dir = tierDir(root, tier.name)
        mkdirp(dir)
        val cstart = tier.chunkStart(rawStart)
        val slots = tier.slots()
        val old = openOld(batch, dir, cstart, tier, slots)
        val w = ChunkWriter(scratch, Kind.rollup, cstart, tier.interval, slots)
        val cols = Cols(slots.toInt()).c
        val used = BooleanArray(raw.size)
        if (old != null) {
            while (true) {
                val e = old.nextOrNull() ?: break
                try { decodeEntry(e, cols, slots.toInt(), scratch) } catch (x: VErr) { continue }
                for (i in raw.indices) {
                    val rs = raw[i]
                    if (!used[i] && rs.name == e.name) {
                        used[i] = true
                        bucketize(cols, cstart, tier.interval, rs.vals, rawStart, rawInterval, e.scale, rs.scale)
                        break
                    }
                }
                w.addSeries(e.name, e.scale, cols)
            }
        }
        for (i in raw.indices) {
            if (used[i]) continue
            val rs = raw[i]
            if (rs.vals.all { it == MISSING }) continue
            for (c in cols) c.fill(MISSING)
            bucketize(cols, cstart, tier.interval, rs.vals, rawStart, rawInterval, rs.scale, rs.scale)
            w.addSeries(rs.name, rs.scale, cols)
        }
        writeChunk(batch, dir, chunkName(cstart), w.finish())
    }

    /** Pre-aggregated buckets for one series; buckets with n <= 0 are absent. */
    class BucketSeries(
        val name: String, val scale: Long, val start: Long, val interval: Long,
        val n: LongArray, val min: LongArray, val avg: LongArray, val max: LongArray,
    )

    /** Merge pre-aggregated buckets into the `tier` chunk(s) they fall in. */
    fun mergeBuckets(scratch: Codec.Scratch, root: String, tier: Tier, inp: List<BucketSeries>, batch: Batch?) {
        if (inp.isEmpty()) return
        val dir = tierDir(root, tier.name)
        mkdirp(dir)
        var lo = Long.MAX_VALUE
        var hi = Long.MIN_VALUE
        for (b in inp) {
            if (b.n.isEmpty() || !saneTime(b.start)) continue
            lo = minOf(lo, tier.chunkStart(b.start))
            hi = maxOf(hi, tier.chunkStart(satAdd(b.start, satMul((b.n.size - 1).toLong(), b.interval))))
        }
        if (lo > hi) return
        val slots = tier.slots()
        val cols = Cols(slots.toInt()).c
        val sums = DoubleArray(slots.toInt())
        val hit = BooleanArray(slots.toInt())
        val used = BooleanArray(inp.size)
        var cstart = lo
        while (cstart <= hi) {
            val old = openOld(batch, dir, cstart, tier, slots)
            val w = ChunkWriter(scratch, Kind.rollup, cstart, tier.interval, slots)
            used.fill(false)
            var any = false
            if (old != null) {
                while (true) {
                    val e = old.nextOrNull() ?: break
                    try { decodeEntry(e, cols, slots.toInt(), scratch) } catch (x: VErr) { continue }
                    for (i in inp.indices) if (!used[i] && inp[i].name == e.name) {
                        used[i] = true
                        combine(cols, sums, hit, cstart, tier.interval, inp[i], e.scale)
                    }
                    w.addSeries(e.name, e.scale, cols)
                    any = true
                }
            }
            for (i in inp.indices) {
                if (used[i]) continue
                for (c in cols) c.fill(MISSING)
                if (!combine(cols, sums, hit, cstart, tier.interval, inp[i], inp[i].scale)) continue
                w.addSeries(inp[i].name, inp[i].scale, cols)
                any = true
            }
            if (any) writeChunk(batch, dir, chunkName(cstart), w.finish())
            cstart += tier.chunkSecs
        }
    }

    private fun combine(cols: Array<LongArray>, sums: DoubleArray, hit: BooleanArray, cstart: Long, interval: Long, bs: BucketSeries, toScale: Long): Boolean {
        val slots = cols[0].size
        val cend = cstart + slots.toLong() * interval
        sums.fill(0.0)
        hit.fill(false)
        var touched = false
        if (!saneTime(bs.start)) return false
        for (i in bs.n.indices) {
            val n = bs.n[i]
            if (n <= 0) continue
            val t = bs.start + i.toLong() * bs.interval
            if (t < cstart || t >= cend) continue
            val b = floorDiv(t - cstart, interval).toInt()
            if (!hit[b]) {
                hit[b] = true
                cols[COL_N][b] = 0
                cols[COL_MIN][b] = Long.MAX_VALUE
                cols[COL_MAX][b] = Long.MIN_VALUE
            }
            cols[COL_N][b] = satAdd(cols[COL_N][b], n)
            cols[COL_MIN][b] = minOf(cols[COL_MIN][b], rescale(bs.min[i], bs.scale, toScale))
            cols[COL_MAX][b] = maxOf(cols[COL_MAX][b], rescale(bs.max[i], bs.scale, toScale))
            sums[b] += rescale(bs.avg[i], bs.scale, toScale).toDouble() * n.toDouble()
            touched = true
        }
        for (b in 0 until slots) {
            if (hit[b]) cols[COL_AVG][b] = satI64(zround(sums[b] / cols[COL_N][b].toDouble()))
        }
        return touched
    }

    /** Overwrite the buckets covered by the raw window with n/min/avg/max of raw values. */
    private fun bucketize(cols: Array<LongArray>, cstart: Long, interval: Long, vals: LongArray, rawStart: Long, rawInterval: Long, toScale: Long, fromScale: Long) {
        val slots = cols[0].size
        var i = 0
        while (i < vals.size) {
            val t = rawStart + i.toLong() * rawInterval
            val bi = floorDiv(t - cstart, interval)
            val bEndT = cstart + (bi + 1) * interval
            var n = 0L
            var lo = Long.MAX_VALUE
            var hi = Long.MIN_VALUE
            // i128 sum: high and low words
            var sumHi = 0L
            var sumLo = 0L
            while (i < vals.size && rawStart + i.toLong() * rawInterval < bEndT) {
                val v = vals[i]
                i++
                if (v == MISSING) continue
                n++
                if (v < lo) lo = v
                if (v > hi) hi = v
                val nl = sumLo + v
                // carry for a signed add into a 128-bit (hi, lo) pair
                sumHi += (v shr 63) + (if (ult(nl, sumLo)) 1 else 0)
                sumLo = nl
            }
            if (bi < 0 || bi >= slots) continue
            if (n == 0L) continue
            val avg = avg128(sumHi, sumLo, n)
            val b = bi.toInt()
            cols[COL_N][b] = n
            cols[COL_MIN][b] = rescale(lo, fromScale, toScale)
            cols[COL_AVG][b] = rescale(avg, fromScale, toScale)
            cols[COL_MAX][b] = rescale(hi, fromScale, toScale)
        }
    }

    /** @divFloor(sum * 2 + n, 2 * n) for a 128-bit sum (hi:lo) and n > 0; fits i64 (an average of i64 values). */
    internal fun avg128(hi: Long, lo: Long, n: Long): Long {
        // fast path: the sum fits an i64
        if ((hi == 0L && lo >= 0) || (hi == -1L && lo < 0)) {
            val s = lo
            if (s > -(1L shl 61) && s < (1L shl 61) && n < (1L shl 60)) return floorDiv(s * 2 + n, 2 * n)
        }
        // exact: (hi:lo)*2 + n, floor-divided by 2n, with 128-bit arithmetic
        var h = (hi shl 1) or (lo ushr 63)
        var l = lo shl 1
        val nl = l + n
        if (ult(nl, l)) h++
        l = nl
        return divFloor128(h, l, 2 * n)
    }

    /** Floor division of the signed 128-bit (h:l) by d > 0, result known to fit i64. */
    private fun divFloor128(h: Long, l: Long, d: Long): Long {
        val neg = h < 0
        var ah = h
        var al = l
        if (neg) { // negate
            al = l.inv() + 1
            ah = h.inv() + (if (al == 0L) 1 else 0)
        }
        // unsigned (ah:al) / d, by long division over 128 bits
        var q = 0L
        var r = 0L
        for (bit in 127 downTo 0) {
            val b = if (bit >= 64) (ah ushr (bit - 64)) and 1 else (al ushr bit) and 1
            // r = r*2 + b (r < d <= 2^63, so r*2+b fits u64)
            r = (r shl 1) or b
            if (!ult(r, d)) {
                r -= d
                if (bit < 64) q = q or (1L shl bit)
            }
        }
        return if (neg) { if (r != 0L) -q - 1 else -q } else q
    }

    /** Move an unreadable chunk aside (name.bad) instead of overwriting it. */
    fun preserveCorrupt(dir: String, start: Long) {
        val from = "$dir/$start.vch"
        val to = "$dir/$start.vch.bad"
        if (from.length >= 1024 || to.length >= 1024) return
        try { Os.rename(from, to) } catch (e: VErr) {}
    }

    // ------------------------------------------------------------ retention

    /** Delete chunks whose whole span is older than now - retention. Returns count removed. */
    fun applyRetention(root: String, tier: Tier, now: Long): Int {
        val dir = tierDir(root, tier.name)
        val starts = listChunks(dir)
        var removed = 0
        for (s in starts) {
            if (satAdd(s, tier.chunkSecs) <= now - tier.retention) {
                Os.unlink(checkPath("$dir/$s.vch"))
                removed++
            }
        }
        return removed
    }

    // ------------------------------------------------------------ queries

    /** Choose the coarsest tier with slot interval <= step that still retains `start`. */
    fun pickTier(tiers: Tiers, start: Long, step: Long, now: Long): Tier {
        val all = arrayOf(tiers.raw, tiers.m1, tiers.m15)
        for (i in all.indices.reversed()) {
            val t = all[i]
            if (t.interval <= step && start >= now - t.retention) return t
        }
        for (t in all) if (start >= now - t.retention) return t
        return tiers.m15
    }

    /** Reusable decode buffers for queries. */
    class QScratch {
        val codec = Codec.Scratch()
        var cols = Array(4) { LongArray(0) }
        fun ensure(slots: Int) {
            if (cols[0].size < slots) cols = Array(4) { LongArray(slots) }
        }
    }

    /** Fill `res` from chunk files of `tier` under root. */
    fun queryFiles(root: String, tier: Tier, res: QResult, qs: QScratch = QScratch()) {
        val dir = tierDir(root, tier.name)
        val starts = listChunks(dir)
        val end = satAdd(res.start, satMul(res.nb.toLong(), res.step))
        for (s in starts) {
            if (s >= end || satAdd(s, tier.chunkSecs) <= res.start) continue
            val data = try { readChunk(dir, s) } catch (e: VErr) { continue }
            val cr = try { ChunkReader.open(data) } catch (e: VErr) { continue }
            if (!saneTime(cr.start)) continue
            while (true) {
                val e = cr.nextOrNull() ?: break
                var si = -1
                for (i in res.series.indices) if (res.series[i].name == e.name) { si = i; break }
                if (si < 0) continue
                val slots = cr.slots.toInt()
                qs.ensure(slots)
                val outs = qs.cols
                try { decodeEntry(e, outs, slots, qs.codec) } catch (x: VErr) { continue }
                val sr = res.series[si]
                if (sr.scale == 0L) sr.scale = e.scale
                for (i in 0 until slots) {
                    val t = cr.start + i.toLong() * cr.interval
                    if (t < res.start || t >= end) continue
                    val off = t - res.start
                    if (off < 0) continue
                    val b = floorDiv(off, res.step)
                    if (b >= res.nb) continue
                    val bi = b.toInt()
                    if (cr.kind == Kind.raw) {
                        val v = outs[0][i]
                        if (v == MISSING) continue
                        sr.addRaw(bi, rescale(v, e.scale, sr.scale))
                    } else {
                        val n = outs[COL_N][i]
                        if (n == MISSING || n <= 0) continue
                        sr.addRollup(bi, n, rescale(outs[COL_MIN][i], e.scale, sr.scale), rescale(outs[COL_AVG][i], e.scale, sr.scale), rescale(outs[COL_MAX][i], e.scale, sr.scale))
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------ test helpers

    fun tmpDir(tag: String): String {
        val base = (Os.getenv("TMPDIR") ?: "/tmp").trimEndSet("/")
        val p = "$base/vitals-test-$tag-${Os.getpid()}-${Os.monoNs()}"
        mkdirp(p)
        return p
    }

    fun rmTree(path: String) {
        val names = Os.listDir(path) ?: return
        for (n in names) {
            val p = "$path/$n"
            if (!Os.unlink(p)) rmTree(p)
        }
        Os.rmdir(path)
    }
}

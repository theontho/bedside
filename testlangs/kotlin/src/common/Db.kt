package vitals

// db.zig: the live time-series database: the open raw chunk in memory, an
// append-only WAL for crash safety, hourly sealing into chunk files,
// rollups and retention.

object Db {
    const val NONE32: Int = Int.MIN_VALUE

    class Replay(val ok: Boolean, val torn: Boolean, val samples: Long)

    class Db(val root: String, val tiers: Tiers, val reg: Registry) {
        val interval: Long = tiers.raw.interval
        var openStart: Long = 0
        val slots: Long = tiers.raw.slots()
        /** Per registry id: open-chunk column (lazily allocated). */
        val cols = ArrayList<IntArray?>()
        val scratch = Codec.Scratch()
        val qs = Store.QScratch()
        // WAL
        var walFile: VFile? = null
        val walBuf = Buf(4096)
        private val walP = Buf(512)
        private val walRec = Buf(64)
        var walDefined = 0
        var walPrev = LongArray(64)
        var lastSyncNs: Long = 0
        var syncEveryNs: Long = 5_000_000_000L
        var walBytes: Long = 0
        /** Unix time of the last sample appended. */
        var lastT: Long = 0
        var sealed: Long = 0
        var log: (String) -> Unit = { msg -> eprint("vitals: $msg\n") }

        init {
            mkdirp(root)
            mkdirp(Store.tierDir(root, "raw"))
        }

        fun deinit() {
            walFile?.close()
            walFile = null
        }

        fun walPath(): String {
            val p = "$root/wal"
            if (p.length >= 1024) verr("NameTooLong")
            return p
        }

        // -------------------------------------------------------- open chunk

        private fun colAlloc(id: Int): IntArray {
            while (cols.size <= id) cols.add(null)
            cols[id]?.let { return it }
            val c = IntArray(slots.toInt()) { NONE32 }
            cols[id] = c
            return c
        }

        private fun clearOpen() {
            for (i in cols.indices) cols[i] = null
        }

        private fun put(id: Int, slot: Int, v: Long) {
            val c = colAlloc(id)
            c[slot] = v.coerceIn(Int.MIN_VALUE.toLong() + 1, Int.MAX_VALUE.toLong()).toInt()
        }

        /** Value of series `id` at the slot for time t, or MISSING. */
        fun valueAt(id: Int, t: Long): Long {
            if (id >= cols.size) return MISSING
            val c = cols[id] ?: return MISSING
            if (t < openStart) return MISSING
            val slot = floorDiv(t - openStart, interval)
            if (slot >= slots) return MISSING
            val v = c[slot.toInt()]
            return if (v == NONE32) MISSING else v.toLong()
        }

        // -------------------------------------------------------- WAL

        private fun walRecord(p: Buf) {
            walBuf.u32(p.len.toLong())
            walBuf.u32(Crc.crc32(p.a, 0, p.len))
            walBuf.bytes(p.a, 0, p.len)
        }

        private fun walHeader() {
            val p = walP
            p.clear()
            p.byte('H'.code)
            p.i64(openStart)
            p.u32(interval)
            walRecord(p)
            walDefined = 0
        }

        private fun walSample(slot: Long, vals: LongArray, n: Int) {
            val p = walP
            while (walDefined < n) {
                val id = walDefined
                val s = reg.get(id)
                p.clear()
                p.byte('D'.code)
                p.varint(id.toLong())
                p.varint(s.scale)
                p.lstr(s.name)
                walRecord(p)
                if (walPrev.size <= id) walPrev = walPrev.copyOf(maxOf(id + 1, walPrev.size * 2))
                walPrev[id] = 0
                walDefined++
            }
            p.clear()
            p.byte('S'.code)
            p.varint(slot)
            p.varint(n.toLong())
            for (i in 0 until n) {
                val v = vals[i]
                if (v == MISSING) {
                    p.varint(0)
                } else {
                    val cv = v.coerceIn(Int.MIN_VALUE.toLong() + 1, Int.MAX_VALUE.toLong())
                    p.varint(zigzag(cv - walPrev[i]) + 1)
                    walPrev[i] = cv
                }
            }
            walRecord(p)
        }

        /** Write buffered WAL records and fsync. */
        fun sync() {
            if (walBuf.len == 0) return
            val f = walFile ?: return
            try { f.writeAll(walBuf.a, 0, walBuf.len) } catch (e: VErr) {
                eprint("vitals: WAL write failed: ${e.name}\n")
                return
            }
            walBytes += walBuf.len
            f.fsync()
            walBuf.clear()
        }

        private fun walReset() {
            val p = walPath()
            walFile?.close()
            walFile = null
            walFile = Os.open(p, O.WRONLY or O.CREAT or O.TRUNC or O.APPEND, 0x180)
            walBuf.clear()
            walBytes = 0
            walHeader()
        }

        /** Recover the open chunk from the WAL (tolerating a torn tail), then start a fresh WAL. */
        fun recover(now: Long) {
            val p = walPath()
            val data = try { Os.readFile(p, 1L shl 30) } catch (e: VErr) {
                if (e.name == "NotFound") {
                    openStart = tiers.raw.chunkStart(now)
                    return walReset()
                }
                throw e
            }
            val res = replay(data)
            if (res.ok) {
                val already = Os.exists(checkLen("${Store.tierDir(root, "raw")}/$openStart.vch"))
                if (already) {
                    clearOpen()
                    openStart = tiers.raw.chunkStart(now)
                } else if (openStart + tiers.raw.chunkSecs <= now) {
                    sealOpen()
                    openStart = tiers.raw.chunkStart(now)
                }
                if (res.torn) log("WAL: dropped torn tail after ${res.samples} samples")
            } else {
                openStart = tiers.raw.chunkStart(now)
            }
            walReset()
            rewriteWal()
            sync()
        }

        private fun checkLen(p: String): String {
            if (p.length >= 1024) verr("NameTooLong")
            return p
        }

        fun replay(data: ByteArray): Replay {
            val r = Reader(data)
            val map = ArrayList<Int>()
            var prev = LongArray(16)
            var haveHeader = false
            var samples = 0L
            loop@ while (r.rest() > 0) {
                if (r.rest() < 8) return Replay(haveHeader, true, samples)
                val len = r.u32()
                val crc = r.u32()
                if (len > r.rest()) return Replay(haveHeader, true, samples)
                val off = r.pos
                r.skip(len)
                if (Crc.crc32(data, off, len.toInt()) != crc || len == 0L) return Replay(haveHeader, true, samples)
                val pr = Reader(data, off, off + len.toInt())
                when (pr.byte()) {
                    'H'.code -> {
                        val st = try { pr.i64() } catch (e: VErr) { return Replay(false, true, 0) }
                        val iv = try { pr.u32() } catch (e: VErr) { return Replay(false, true, 0) }
                        if (iv != interval) return Replay(false, false, 0)
                        if (!saneTime(st)) return Replay(false, false, 0)
                        openStart = st
                        haveHeader = true
                    }
                    'D'.code -> {
                        val id: Long
                        val scale: Long
                        val name: String
                        try {
                            id = pr.varint()
                            scale = pr.varint()
                            name = pr.lstr()
                        } catch (e: VErr) { break@loop }
                        if (id != map.size.toLong()) break@loop
                        val sc = if (ucmp(scale, 1L shl 30) > 0) 1L shl 30 else if (scale < 1) 1L else scale
                        map.add(reg.add(name, sc))
                        if (prev.size < map.size) prev = prev.copyOf(prev.size * 2)
                        prev[map.size - 1] = 0
                    }
                    'S'.code -> {
                        if (!haveHeader) break@loop
                        val slot: Long
                        val n: Long
                        try {
                            slot = pr.varint()
                            n = pr.varint()
                        } catch (e: VErr) { break@loop }
                        if (ucmp(slot, slots) >= 0 || ucmp(n, map.size.toLong()) > 0) break@loop
                        var i = 0
                        while (i < n) {
                            val x = try { pr.varint() } catch (e: VErr) { break }
                            if (x != 0L) {
                                prev[i] += unzigzag(x - 1)
                                put(map[i], slot.toInt(), prev[i])
                            }
                            i++
                        }
                        samples++
                        lastT = openStart + slot * interval
                    }
                    else -> break@loop
                }
            }
            return Replay(haveHeader, false, samples)
        }

        private fun rewriteWal() {
            val nreg = reg.count()
            val vals = LongArray(nreg)
            for (slot in 0 until slots.toInt()) {
                var any = false
                for (id in 0 until nreg) {
                    vals[id] = MISSING
                    if (id < cols.size) {
                        val c = cols[id]
                        if (c != null && c[slot] != NONE32) {
                            vals[id] = c[slot].toLong()
                            any = true
                        }
                    }
                }
                if (any) walSample(slot.toLong(), vals, nreg)
            }
        }

        // -------------------------------------------------------- append / seal

        /** Append a sample (values indexed by registry id, vals[0 until n]) at unix time t. */
        fun append(t: Long, vals: LongArray, n: Int = vals.size) {
            if (walFile == null) recover(t)
            if (t < openStart) return
            if (t >= openStart + tiers.raw.chunkSecs) {
                sealOpen()
                openStart = tiers.raw.chunkStart(t)
                walReset()
            }
            val slot = floorDiv(t - openStart, interval)
            for (id in 0 until n) {
                val v = vals[id]
                if (v != MISSING) put(id, slot.toInt(), v)
            }
            walSample(slot, vals, n)
            lastT = t
            val mono = Os.monoNs()
            if (ucmp(mono - lastSyncNs, syncEveryNs) >= 0) {
                sync()
                lastSyncNs = mono
            }
        }

        /** Encode the open chunk to raw/<start>.vch, update rollups, apply retention. */
        fun sealOpen() {
            if (cols.all { it == null }) return
            val w = Store.ChunkWriter(scratch, Store.Kind.raw, openStart, interval, slots)
            val raws = ArrayList<Store.RawSeries>()
            val ns = slots.toInt()
            for (id in cols.indices) {
                val cc = cols[id] ?: continue
                val v64 = LongArray(ns) { if (cc[it] == NONE32) MISSING else cc[it].toLong() }
                val s = reg.get(id)
                raws.add(Store.RawSeries(s.name, s.scale, v64))
                w.addSeries(s.name, s.scale, arrayOf(v64))
            }
            val dir = Store.tierDir(root, "raw")
            val out = w.finish()
            writeAtomic(dir, Store.chunkName(openStart), out.a.copyOf(out.len))
            for (tier in tiers.rollups()) {
                try {
                    Store.rollupInto(scratch, root, tier, openStart, interval, raws, null)
                } catch (e: VErr) {
                    eprint("vitals: rollup ${tier.name} failed: ${e.name}\n")
                }
            }
            clearOpen()
            sealed++
            retention(Os.now())
        }

        fun retention(now: Long) {
            for (t in arrayOf(tiers.raw, tiers.m1, tiers.m15)) try { Store.applyRetention(root, t, now) } catch (e: VErr) {}
        }

        /** Flush and close (the open chunk stays in the WAL for the next start). */
        fun close() = sync()

        // -------------------------------------------------------- queries

        /** Range query across files of the chosen tier plus the open chunk. */
        fun query(names: List<String>, start: Long, end: Long, step: Long): QResult {
            val tier = Store.pickTier(tiers, start, step, Os.now())
            val res = newResult(names, start, end, step, tier.name)
            Store.queryFiles(root, tier, res, qs)
            for (si in res.series.indices) {
                val s = res.series[si]
                val id = reg.find(s.name) ?: continue
                if (id >= cols.size) continue
                val c = cols[id] ?: continue
                addOpenSlots(res, si, c, reg.get(id).scale)
            }
            return res
        }

        /** QResult.addRawSlots over the i32 open-chunk column. */
        private fun addOpenSlots(res: QResult, si: Int, vals: IntArray, scale: Long) {
            val s = res.series[si]
            if (s.scale == 0L) s.scale = scale
            for (i in vals.indices) {
                val v = vals[i]
                if (v == NONE32) continue
                val t = satAdd(openStart, satMul(i.toLong(), interval))
                if (t < res.start) continue
                val d = t - res.start
                if (d < 0) continue
                val b = floorDiv(d, res.step)
                if (b >= res.nb) continue
                s.addRaw(b.toInt(), rescale(v.toLong(), scale, s.scale))
            }
        }
    }
}

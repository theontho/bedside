package vitals

import kotlin.math.abs
import kotlin.test.*

// store.zig's and db.zig's tests.
class StoreTest {
    private fun approx(want: Double, got: Double, tol: Double) = assertTrue(abs(want - got) <= tol, "want $want got $got")

    @Test fun chunkRoundTripAndCrc() {
        val s = Codec.Scratch()
        val w = Store.ChunkWriter(s, Store.Kind.raw, 3600, 1, 3600)
        val a = LongArray(3600) { (it % 100).toLong() }
        val b = LongArray(3600) { MISSING }
        b[5] = -7
        w.addSeries("cpu", 10, arrayOf(a))
        w.addSeries("n.eth0.rx", 1, arrayOf(b))
        val f = w.finish()
        val data = f.a.copyOf(f.len)
        val cr = Store.ChunkReader.open(data)
        assertEquals(2L, cr.nseries)
        val out = arrayOf(LongArray(3600))
        val e1 = cr.next()!!
        assertEquals("cpu", e1.name)
        assertEquals(10L, e1.scale)
        Store.decodeEntry(e1, out, 3600, s)
        assertContentEquals(a, out[0])
        Store.decodeEntry(cr.next()!!, out, 3600, s)
        assertContentEquals(b, out[0])
        assertNull(cr.next())
        val copy = data.copyOf()
        copy[40] = (copy[40].toInt() xor 0x10).toByte()
        assertFailsWith<VErr> { Store.ChunkReader.open(copy) }
    }

    @Test fun crcKnownValues() {
        assertEquals(0xCBF43926L, Crc.crc32("123456789".toBytes()))
        assertEquals(0x995DC9BBDF1939FAuL.toLong(), Crc.crc64("123456789".toBytes()))
    }

    @Test fun rollupsMergeHoursAndQueriesReadThem() {
        val root = Store.tmpDir("rollup")
        try {
            val s = Codec.Scratch()
            val tiers = Tiers()
            val day = 1_796_515_200L
            val vals = LongArray(3600) { it.toLong() }
            Store.rollupInto(s, root, tiers.m1, day, 1, listOf(Store.RawSeries("x", 1, vals)), null)
            Store.rollupInto(s, root, tiers.m15, day, 1, listOf(Store.RawSeries("x", 1, vals)), null)
            val v2 = LongArray(3600) { if (it < 600) MISSING else 50 }
            Store.rollupInto(s, root, tiers.m1, day + 3600, 1, listOf(Store.RawSeries("x", 1, v2), Store.RawSeries("y", 10, v2)), null)
            val res = newResult(listOf("x", "y", "z"), day, day + 7200, 60, "1m")
            Store.queryFiles(root, tiers.m1, res)
            val x = res.find("x")!!
            assertEquals(60L, x.n[0])
            assertEquals(0L, x.min[0])
            assertEquals(59L, x.max[0])
            approx(29.5, x.avg(0)!!, 0.51)
            assertEquals(0L, x.n[60])
            assertEquals(50L, x.min[70])
            val y = res.find("y")!!
            assertEquals(10L, y.scale)
            assertEquals(0L, y.n[0])
            assertEquals(60L, y.n[100])
            assertEquals(0L, res.find("z")!!.n[0])
            val r2 = newResult(listOf("x"), day, day + 3600, 3600, "15m")
            Store.queryFiles(root, tiers.m15, r2)
            assertEquals(3600L, r2.series[0].n[0])
            assertEquals(3599L, r2.series[0].max[0])
            approx(1799.5, r2.series[0].avg(0)!!, 0.6)
            val t2 = Tier("1m", 60, 86400, 86400)
            assertEquals(0, Store.applyRetention(root, t2, day + 86400 + 100))
            assertEquals(1, Store.applyRetention(root, t2, day + 2 * 86400 + 100))
        } finally { Store.rmTree(root) }
    }

    @Test fun batchChangesNothingUntilFlush() {
        val root = Store.tmpDir("batch")
        val ref = Store.tmpDir("batchref")
        try {
            val s = Codec.Scratch()
            val tiers = Tiers()
            val day = 1_796_515_200L
            val raw = listOf(Store.RawSeries("x", 1, LongArray(3600) { it.toLong() }))
            for (k in 0 until 2) {
                val h = day + k * 3600L
                Store.rollupInto(s, ref, tiers.m1, h, 1, raw, null)
                Store.rollupInto(s, ref, tiers.m15, h, 1, raw, null)
            }
            val m1 = Store.tierDir(root, "1m")
            val final = "$m1/${Store.chunkName(day)}"
            run {
                val b = Store.Batch(root)
                Store.rollupInto(s, root, tiers.m1, day, 1, raw, b)
                assertFalse(Os.exists(final))
                b.deinit()
                assertEquals(0, Store.listChunks(m1).size)
                assertFalse(Os.exists("$m1/.tmp-${Store.chunkName(day)}"))
            }
            val b = Store.Batch(root)
            for (k in 0 until 2) {
                val h = day + k * 3600L
                Store.rollupInto(s, root, tiers.m1, h, 1, raw, b)
                Store.rollupInto(s, root, tiers.m15, h, 1, raw, b)
            }
            assertEquals(2, b.pending.size)
            assertFalse(Os.exists(final))
            b.flush()
            assertEquals(0, b.pending.size)
            for ((tn, cs) in listOf("1m" to day, "15m" to tiers.m15.chunkStart(day))) {
                assertContentEquals(Store.readChunk(Store.tierDir(ref, tn), cs), Store.readChunk(Store.tierDir(root, tn), cs))
            }
            b.deinit()
        } finally {
            Store.rmTree(root)
            Store.rmTree(ref)
        }
    }

    @Test fun pickTier() {
        val t = Tiers()
        val now = 1_800_000_000L
        assertEquals("raw", Store.pickTier(t, now - 3600, 1, now).name)
        assertEquals("1m", Store.pickTier(t, now - 86400, 120, now).name)
        assertEquals("1m", Store.pickTier(t, now - 40 * 86400, 1, now).name)
        assertEquals("15m", Store.pickTier(t, now - 30 * 86400, 3600, now).name)
    }

    @Test fun mergeBucketsFolds1mInto15m() {
        val root = Store.tmpDir("merge")
        try {
            val s = Codec.Scratch()
            val tiers = Tiers()
            val start = 1_796_601_600L
            val n = LongArray(30) { 60 }
            val mn = LongArray(30) { it.toLong() }
            val av = LongArray(30) { 10L + it }
            val mx = LongArray(30) { 100L + it }
            n[5] = 0
            Store.mergeBuckets(s, root, tiers.m15, listOf(Store.BucketSeries("cpu", 10, start, 60, n, mn, av, mx)), null)
            val res = newResult(listOf("cpu"), start, start + 1800, 900, "15m")
            Store.queryFiles(root, tiers.m15, res)
            val c = res.find("cpu")!!
            assertEquals(14 * 60L, c.n[0])
            assertEquals(0L, c.min[0])
            assertEquals(114L, c.max[0])
            assertEquals(15 * 60L, c.n[1])
            assertEquals(129L, c.max[1])
            approx((255 - 15) / 14.0, c.sum[0] / c.n[0], 0.5)
        } finally { Store.rmTree(root) }
    }

    @Test fun queriesSurviveBadChunks() {
        val root = Store.tmpDir("badchunks")
        try {
            val s = Codec.Scratch()
            val tiers = Tiers()
            val hour = 1_796_594_400L
            val dir = Store.tierDir(root, "raw")
            mkdirp(dir)
            val vals = LongArray(3600) { 50 }
            val chunks = listOf(
                Triple(hour, hour, 10L), Triple(hour + 3600, hour + 3600, 0L), Triple(hour + 7200, hour + 7200, 10L),
                Triple(hour + 10800, Long.MAX_VALUE - 100, 10L), Triple(hour + 14400, Long.MIN_VALUE + 100, 10L),
            )
            for ((ns, hs, sc) in chunks) {
                val w = Store.ChunkWriter(s, Store.Kind.raw, hs, 1, 3600)
                w.addSeries("x", sc, arrayOf(vals))
                val f = w.finish()
                writeAtomic(dir, Store.chunkName(ns), f.a.copyOf(f.len))
            }
            writeAtomic(dir, Store.chunkName(Long.MAX_VALUE - 5), "junk".toBytes())
            for (step in longArrayOf(1, 2, 3600)) {
                val res = newResult(listOf("x"), hour, hour + 5 * 3600, step, "raw")
                Store.queryFiles(root, tiers.raw, res)
                val x = res.find("x")!!
                assertEquals(10L, x.scale)
                assertEquals(50L, x.min[0])
                assertTrue(x.n[((3600 + 5) / step).toInt()] > 0)
            }
            assertEquals(0, Store.applyRetention(root, tiers.raw, hour))
            assertEquals(Long.MAX_VALUE, rescale(5, 0, 10))
            assertEquals(Long.MIN_VALUE, rescale(-5, 0, 10))
            assertEquals(0L, rescale(0, 0, 10))
            assertEquals(Long.MAX_VALUE, rescale(Long.MAX_VALUE, 1, 1000))
        } finally { Store.rmTree(root) }
    }

    @Test fun newResultSaturates() {
        assertEquals(0, newResult(listOf("x"), Long.MAX_VALUE - 10, Long.MIN_VALUE, 1, "raw").nb)
        assertEquals(1, newResult(listOf("x"), Long.MAX_VALUE - 10, Long.MAX_VALUE, 0xffffffffL, "raw").nb)
    }

    @Test fun avg128MatchesBigSums() {
        // the bucket average uses an i128 sum: values near the i64 limits
        assertEquals(Long.MAX_VALUE, Store.avg128(0, Long.MAX_VALUE, 1))
        // two maxInt values: sum 2^64 - 2 needs the high word
        assertEquals(Long.MAX_VALUE, Store.avg128(0, -2L, 2))
        // two minInt values
        assertEquals(Long.MIN_VALUE, Store.avg128(-1, 0, 2))
        assertEquals(-1L, Store.avg128(-1, -3, 2)) // -3/2 -> floor((-6+2)/4) = -1
        assertEquals(2L, Store.avg128(0, 3, 2)) // (6+2)/4 = 2
    }

    // ------------------------------------------------------------ db

    @Test fun dbAppendRecoverSeal() {
        val root = Store.tmpDir("db")
        try {
            val hour = 1_796_594_400L
            run {
                val reg = Registry()
                val db = Db.Db(root, Tiers(), reg)
                db.recover(hour + 10)
                reg.add("cpu", 10)
                reg.add("mem.used", 1)
                var t = hour + 10
                while (t < hour + 110) {
                    db.append(t, longArrayOf(t % 7 * 10, 1000 + t % 3))
                    t++
                }
                db.sync()
                val f = Os.open(db.walPath(), O.WRONLY or O.APPEND)
                f.writeAll(byteArrayOf(50, 0, 0, 0, 1, 2))
                f.close()
                db.deinit()
            }
            run {
                val reg = Registry()
                reg.add("mem.used", 1)
                val db = Db.Db(root, Tiers(), reg)
                db.log = {}
                db.recover(hour + 200)
                val cpu = reg.find("cpu")!!
                val mem = reg.find("mem.used")!!
                assertEquals((hour + 50) % 7 * 10, db.valueAt(cpu, hour + 50))
                assertEquals(1000 + (hour + 109) % 3, db.valueAt(mem, hour + 109))
                assertEquals(MISSING, db.valueAt(mem, hour + 110))
                val vals = longArrayOf(5, MISSING)
                vals[mem] = 7
                vals[cpu] = 3
                db.append(hour + 200, vals)
                db.append(hour + 3600 + 5, vals)
                val q = db.query(listOf("cpu", "mem.used"), hour, hour + 7200, 60)
                assertEquals("1m", q.tier)
                assertEquals(50L, q.find("cpu")!!.n[1])
                assertEquals(1L, q.find("cpu")!!.n[60])
                val r = db.query(listOf("cpu"), hour, hour + 7200, 1)
                assertEquals("raw", r.tier)
                assertEquals(3L, r.series[0].min[200])
                db.close()
                db.deinit()
            }
            run {
                val reg = Registry()
                val db = Db.Db(root, Tiers(), reg)
                db.recover(hour + 3700)
                assertEquals(3L, db.valueAt(reg.find("cpu")!!, hour + 3605))
                db.sync()
                db.deinit()
            }
            run {
                val reg = Registry()
                val db = Db.Db(root, Tiers(), reg)
                db.recover(hour + 4 * 3600)
                assertContentEquals(longArrayOf(hour, hour + 3600), Store.listChunks(Store.tierDir(root, "raw")))
                db.deinit()
            }
        } finally { Store.rmTree(root) }
    }

    @Test fun walGarbageIsTolerated() {
        val root = Store.tmpDir("walfuzz")
        try {
            val rnd = kotlin.random.Random(99)
            repeat(50) {
                val reg = Registry()
                val db = Db.Db(root, Tiers(), reg)
                db.log = {}
                val junk = rnd.nextBytes(300)
                writeAtomic(root, "wal", junk.copyOf(rnd.nextInt(300)))
                db.recover(1_796_594_400L + 5)
                db.deinit()
            }
        } finally { Store.rmTree(root) }
    }

    private fun rec(w: Buf, p: Buf) {
        w.u32(p.len.toLong())
        w.u32(Crc.crc32(p.a, 0, p.len))
        w.bytes(p.a, 0, p.len)
    }

    @Test fun walOverflowingDeltas() {
        val root = Store.tmpDir("waloverflow")
        try {
            val reg = Registry()
            val db = Db.Db(root, Tiers(), reg)
            db.log = {}
            val now = 1_796_594_400L + 5
            val wal = Buf()
            val p = Buf()
            p.byte('H'.code); p.i64(db.tiers.raw.chunkStart(now)); p.u32(db.interval); rec(wal, p)
            p.clear(); p.byte('D'.code); p.varint(0); p.varint(1); p.lstr("x"); rec(wal, p)
            for (slot in 0 until 3) {
                p.clear(); p.byte('S'.code); p.varint(slot.toLong()); p.varint(1); p.varint(-2L); rec(wal, p)
            }
            writeAtomic(root, "wal", wal.items())
            db.recover(now)
            db.deinit()
        } finally { Store.rmTree(root) }
    }

    @Test fun walAbsurdHeaderStart() {
        val root = Store.tmpDir("walstart")
        try {
            val now = 1_796_594_400L + 5
            for (start in longArrayOf(Long.MAX_VALUE - 100, Long.MIN_VALUE + 7, 1_796_594_400L)) {
                val reg = Registry()
                val db = Db.Db(root, Tiers(), reg)
                db.log = {}
                val wal = Buf()
                val p = Buf()
                p.byte('H'.code); p.i64(start); p.u32(db.interval); rec(wal, p)
                p.clear(); p.byte('D'.code); p.varint(0); p.varint(0); p.lstr("x"); rec(wal, p)
                p.clear(); p.byte('S'.code); p.varint(3599); p.varint(1); p.varint(5); rec(wal, p)
                writeAtomic(root, "wal", wal.items())
                db.recover(now)
                assertEquals(db.tiers.raw.chunkStart(now), db.openStart)
                val id = reg.find("x")
                if (id != null) {
                    assertTrue(saneTime(start))
                    assertEquals(1L, reg.get(id).scale)
                    assertEquals(2L, db.valueAt(id, start + 3599))
                    db.append(now + 1, longArrayOf(7))
                } else {
                    assertFalse(saneTime(start))
                    db.append(now + 1, LongArray(0))
                }
                db.deinit()
            }
        } finally { Store.rmTree(root) }
    }
}

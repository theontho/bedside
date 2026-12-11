package vitals

import kotlin.test.*

class JobsTest {
    @Test fun leasesSlice() {
        val s = "{\"leases\": [{\"id\": \"L1\", \"label\": \"a ] b\", \"locks\": [\"gpu\"], \"cores\": 4.0}, {\"id\": \"L2\", \"x\": {\"y\": [1]}}], \"queue\": [], \"messages\": [{\"text\": \"x\"}]}"
        val sl = Jobs.leasesSlice(s)!!
        assertTrue(sl.startsWith("[{\"id\": \"L1\""))
        assertTrue(sl.endsWith("}]"))
        assertEquals(2, (Json.parse(sl) as JVal.Arr).items.size)
    }

    private fun frame(p: Buf): Buf {
        val f = Buf()
        f.u32(p.len.toLong()); f.u32(Jobs.crc32(p.a, 0, p.len)); f.bytes(p.a, 0, p.len)
        return f
    }

    @Test fun blockEncodeAndReadBack() {
        val dir = LTest.tmpDir("jobs")
        try {
            val block = Array(11) { IntArray(Jobs.BLOCK_SLOTS) { Int.MIN_VALUE } }
            for (i in 0 until Jobs.BLOCK_SLOTS) block[0][i] = i * 10
            block[2][3] = 512
            val p = Buf()
            val start = 1_796_600_000L
            Jobs.encodeBlock(p, Codec.Scratch(), "L42", "agent-coord-L42-1.scope", start, block)
            val f = frame(p)
            f.bytes(byteArrayOf(9, 0, 0))
            writeAtomic(dir, "${start - floorMod(start, 86400)}.vjs", f.items())
            val res = Jobs.readJobSeries(dir, "L42", 0)
            val cpu = res.find("cpu")!!
            assertEquals(100L, cpu.scale)
            assertEquals(1L, cpu.n[0])
            assertEquals(10L, cpu.max[1])
            assertEquals(512L, res.find("mem")!!.min[3])
        } finally { LTest.rmTree(dir) }
    }

    @Test fun crc() {
        assertEquals(0xCBF43926L, Jobs.crc32("123456789".toBytes(), 0, 9))
    }

    @Test fun months() {
        assertEquals("2026-12", Jobs.monthName(1_796_600_000))
        assertEquals(1_796_083_200L, Jobs.monthStart(2026, 12))
        assertEquals("1970-01", Jobs.monthName(Long.MIN_VALUE))
        assertEquals("9999-12", Jobs.monthName(Long.MAX_VALUE))
        assertEquals("2024-02", Jobs.monthName(1_709_164_800)) // 2024-02-29
    }

    @Test fun appendSummaries() {
        val dir = LTest.tmpDir("jobsum")
        try {
            writeAtomic(dir, "2026-11.jsonl", "{\"lease\":\"b\",\"end\":1793000000}\n".toBytes())
            writeAtomic(dir, "2027-01.jsonl", "{\"lease\":\"c\",\"end\":1799000000}\n".toBytes())
            writeAtomic(dir, "2026-10.jsonl", "{\"lease\":\"a\",\"end\":1790000000}\n".toBytes())
            val out = Buf()
            Jobs.appendSummaries(dir, 1, out)
            assertEquals("{\"lease\":\"a\",\"end\":1790000000},{\"lease\":\"b\",\"end\":1793000000},{\"lease\":\"c\",\"end\":1799000000}", out.toBstr())
            out.clear()
            Jobs.appendSummaries(dir, Long.MAX_VALUE, out)
            assertEquals(0, out.len)
            Jobs.appendSummaries(dir, Long.MIN_VALUE, out)
            assertTrue(out.len > 0)
        } finally { LTest.rmTree(dir) }
    }

    @Test fun grantTime() {
        assertEquals(5L, Jobs.grantTime(0.0, 5))
        assertEquals(5L, Jobs.grantTime(Double.NaN, 5))
        assertEquals(5L, Jobs.grantTime(1e300, 5))
        assertEquals(5L, Jobs.grantTime(Double.POSITIVE_INFINITY, 5))
        assertEquals(1_790_000_000L, Jobs.grantTime(1_790_000_000.5, 5))
    }

    @Test fun strCut() {
        val long = "u".repeat(254) + "â\u0082¬" + "u".repeat(43)
        assertTrue(Jobs.strFits(long.substring(0, 255)) && !Jobs.strFits(long))
        assertEquals(254, Jobs.strSet(long).length)
    }

    @Test fun absurdBlocks() {
        val dir = LTest.tmpDir("jobsbad")
        try {
            val block = Array(11) { IntArray(Jobs.BLOCK_SLOTS) { 7 } }
            val all = Buf()
            val good = 1_796_600_000L
            for (st in longArrayOf(Long.MAX_VALUE - 100, Long.MIN_VALUE + 5, good)) {
                val p = Buf()
                Jobs.encodeBlock(p, Codec.Scratch(), "L9", "u", st, block)
                val f = frame(p); all.bytes(f.a, 0, f.len)
            }
            val p = Buf()
            p.lstr("L9"); p.lstr("u"); p.i64(good + 300); p.u32(2); p.u32(150); p.varint(1)
            p.lstr("cpu"); p.varint(1L shl 40)
            Codec.encodeColumn(Codec.Scratch(), p, LongArray(150) { 1 })
            val f = frame(p); all.bytes(f.a, 0, f.len)
            writeAtomic(dir, "${good - floorMod(good, 86400)}.vjs", all.items())
            writeAtomic(dir, "9223372036854775807.vjs", all.items())
            val res = Jobs.readJobSeries(dir, "L9", 1_796_000_000)
            assertTrue(res.find("cpu")!!.n.isNotEmpty())
        } finally { LTest.rmTree(dir) }
    }

    @Test fun processTree() {
        val u = HashMap<Int, Jobs.Usage>()
        val rd = Jobs.UsageReader { pid -> u[pid]?.copy() }
        val tr = Jobs.Tree()
        fun sorted(vararg p: Jobs.ProcEntry) = p.sortedWith { a, b -> if (a.ppid != b.ppid) a.ppid.compareTo(b.ppid) else a.pid.compareTo(b.pid) }
        val p1 = sorted(Jobs.ProcEntry(99, 1, 1), Jobs.ProcEntry(10, 1, 5), Jobs.ProcEntry(11, 10, 6), Jobs.ProcEntry(12, 11, 7))
        u[99] = Jobs.Usage(u = 1000)
        u[10] = Jobs.Usage(u = 100, mem = 1)
        u[11] = Jobs.Usage(u = 200, s = 20, rd = 5, mem = 2)
        u[12] = Jobs.Usage(u = 300, e = 7, hasE = true, mem = 4)
        assertTrue(tr.sample(p1, 10, 5, rd))
        assertEquals(600L, tr.u)
        assertEquals(7L, tr.mem)
        assertTrue(tr.hasE)
        val p2 = sorted(Jobs.ProcEntry(99, 1, 1), Jobs.ProcEntry(10, 1, 5), Jobs.ProcEntry(11, 10, 6))
        u[11] = Jobs.Usage(u = 210, s = 20, cu = 350, rd = 9, mem = 2)
        assertTrue(tr.sample(p2, 10, 5, rd))
        assertEquals(660L, tr.u)
        assertEquals(9L, tr.rd)
        assertEquals(7L, tr.e)
        val p3 = sorted(Jobs.ProcEntry(10, 1, 5), Jobs.ProcEntry(14, 1, 9))
        u[10] = Jobs.Usage(u = 100, cu = 210 + 350 + 40, mem = 1)
        assertTrue(tr.sample(p3, 10, 5, rd))
        assertEquals(700L, tr.u)
        assertEquals(20L, tr.s)
        assertFalse(tr.sample(listOf(Jobs.ProcEntry(10, 1, 50)), 10, 5, rd))
        assertFalse(tr.sample(emptyList(), 10, 5, rd))
    }

    @Test fun treeJobJsonNulls() {
        val j = Jobs.Job(Jobs.Lease(), 100, 0, 100)
        j.tree = Jobs.Tree()
        val b = Buf()
        Jobs.summaryJson(b, j, 160)
        assertTrue(b.toBstr().contains("\"psi_cpu_s\":null,\"psi_mem_s\":null,\"psi_io_s\":null,\"vram_peak\":null,\"sm_avg\":null,\"gpu_active_s\":null,\"e_cpu_wh\""))
        j.tree = null
        b.clear()
        Jobs.summaryJson(b, j, 160)
        assertTrue(b.toBstr().contains("\"psi_cpu_s\":0.0"))
    }
}

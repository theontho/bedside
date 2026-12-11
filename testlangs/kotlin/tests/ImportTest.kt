package vitals

import kotlin.test.*

// import.zig's tests (the std-decoder comparisons are left out: there is no std here).
class ImportTest {
    private fun unhex(h: String): ByteArray = ByteArray(h.length / 2) { h.substring(2 * it, 2 * it + 2).toInt(16).toByte() }

    @Test fun parseArchiveAndCsv() {
        val archive = "#ht1 host=gpu-box os=Linux interval=1\n#meta {\"if\":{\"eth0\":\"ether\"}}\n#cols t,cpu/10,mused\n#rows 3\n1796600000,1,1\n455,,5\n20000,0,-100\n"
        val t = Import.parseTable(archive, true)
        assertEquals("gpu-box", t.host)
        val sg = t.segments[0]
        assertEquals(3, sg.rows())
        assertEquals(1796600002L, sg.cols[0][2])
        assertEquals(MISSING, sg.cols[1][1])
        assertEquals(460L, sg.cols[1][2])
        assertEquals(19900L, sg.cols[2][2])
        val csv = "#ht1 host=gpu-box os=Linux interval=1\n#cols t,cpu/10,load1/100\n1796600000,455,120\n1796600001,,130\n1796600002,44"
        val c = Import.parseTable(csv, false)
        assertEquals(2, c.segments[0].rows())
        assertEquals(MISSING, c.segments[0].cols[1][1])
    }

    @Test fun nameMappingAndConversion() {
        val io = Import.mapName("st.iof")!!
        assertEquals("psi.io.f", io.name)
        assertEquals(25L, Import.convert(250, 1, io))
        assertEquals(73L, Import.convert(731, 10, Import.mapName("t.cpu")!!))
        val u = Import.mapName("cbusy")!!
        assertEquals("ht.cbusy", u.name)
        assertEquals(7L, Import.convert(7, 1, u))
        assertNull(Import.mapName("psi.cpu"))
        assertEquals("cpu.nice", Import.mapName("nic")!!.name)
        val cpu = Import.mapName("cpu")!!
        assertEquals(Long.MAX_VALUE, Import.convert(9_000_000_000_000_000_000, 1, cpu))
        assertEquals(Long.MIN_VALUE, Import.convert(-9_000_000_000_000_000_000, 1, cpu))
        assertEquals(1L, Import.specScale("cpu/0"))
    }

    @Test fun impossibleTimestampsAreCorrupt() {
        for ((txt, arch) in listOf(
            "#cols t,cpu/10\n#rows 2\n-9000000000000000000,1\n9000000000000000000,1\n" to true,
            "#cols t,cpu/10\n#rows 2\n,1\n1,1\n" to true,
            "#cols t,cpu/10\n9000000000000000000,5\n" to false,
        )) {
            val e = assertFailsWith<VErr> { Import.parseTable(txt, arch) }
            assertEquals("Corrupt", e.name)
        }
        assertEquals("InvalidCharacter", assertFailsWith<VErr> { Import.parseTable("#cols t\n#rows x\n\n", true) }.name)
        assertEquals("Overflow", assertFailsWith<VErr> { Import.parseTable("#cols t\n#rows 2\n1,99999999999999999999\n", true) }.name)
    }

    @Test fun zParseInt() {
        assertEquals(-10L, Import.zParseInt("-10"))
        assertEquals(10L, Import.zParseInt("+10"))
        assertEquals(Long.MIN_VALUE, Import.zParseInt("-9223372036854775808"))
        assertEquals("Overflow", assertFailsWith<VErr> { Import.zParseInt("9223372036854775808") }.name)
        assertEquals("InvalidCharacter", assertFailsWith<VErr> { Import.zParseInt("_10_") }.name)
        assertEquals(1000L, Import.zParseInt("1_0_00"))
        assertEquals(0L, Import.zParseInt("-0", true))
        assertEquals("Overflow", assertFailsWith<VErr> { Import.zParseInt("-5", true) }.name)
    }

    @Test fun rowsOutOfOrderAreSkipped() {
        val root = Store.tmpDir("import")
        try {
            val cfg = Config()
            cfg.dataDir = root
            val s = Codec.Scratch()
            val st = Import.Stats()
            val batch = Store.Batch(root)
            val base = 1_796_594_400L
            val raw = Import.parseTable("#cols t,cpu/10\n${base + 3700},5\n${base + 100},6\n${base + 7300},7\n", false)
            Import.importRaw(cfg, s, raw, base + 30 * 86400, st, batch)
            assertEquals(2L, st.hours)
            val m1 = Import.parseTable("#cols t,cpu/10\n${base + 1000},5\n${base + 100},6\n", false)
            Import.importBuckets(cfg, s, m1, listOf(cfg.tiers.m1, cfg.tiers.m15), base + 86400, st, batch)
            val m1b = Import.parseTable("#cols t,cpu/10\n${base + 120},5\n${base + 60},6\n${base + 240},7\n", false)
            Import.importBuckets(cfg, s, m1b, listOf(cfg.tiers.m1, cfg.tiers.m15), base + 86400, st, batch)
            batch.flush()
            batch.deinit()
        } finally { Store.rmTree(root) }
    }

    private val text = "#ht1 host=t\n#cols t,cpu/10\n#rows 2\n1796600000,1\n1,2\n"
    private val crc32 = "fd377a585a0000016922de36020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00c5ce86fe00014834938492399042990d010000000001595a"
    private val crc64 = "fd377a585a000004e6d6b446020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a0024ee4bd575fd57cf00014c349741fe5d1fb6f37d010000000004595a"
    private val sha = "fd377a585a00000ae1fb0ca1020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00e3255f241603f5ab22c31c19e6df8378469f924aa5d522ca8636ab701fd3238e000164343defa300189b4b9a01000000000a595a"
    private val none = "fd377a585a000000ff12d941020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00000144349fcb279506729e7a010000000000595a"
    private val multi = "fd377a585a0000016922de3602c0181421010c004b1b06240100132368743120686f73743d740a23636f6c7320742c009265731d02c0181421010c004b1b06240100136370752f31300a23726f777320320a3137393636001d99075002c0100c21010c006545c59801000b30303030302c310a312c320a008ea8777d000328142814200c1997cec83e300d8b020000000001595a"

    @Test fun xzChecksIndexFooterAndCuts() {
        val all = listOf(crc32, crc64, sha, none, multi).map { unhex(it) }
        for (x in all) {
            assertEquals(text, Xz.text(x))
            assertEquals(text, Xz.text(x + "\u0000\u0000\u0000\u0000junk".toBytes()))
            for (n in 0 until x.size) assertFailsWith<VErr>("cut at $n") { Xz.text(x.copyOf(n)) }
        }
        val c = unhex(crc32)
        assertEquals("ReadFailed", assertFailsWith<VErr> { Xz.text(c.copyOf(12 + 12 + 3 + 52 + 1 + 2)) }.name)
        for (h in listOf(crc32, crc64, sha, multi)) {
            val bad = unhex(h)
            val at = bs(bad).lastIndexOf("1,2\n")
            bad[at + 2] = '3'.code.toByte()
            assertEquals("ReadFailed", assertFailsWith<VErr> { Xz.text(bad) }.name)
        }
        for ((xi, x) in all.withIndex()) for (i in 12 until x.size) {
            val bad = x.copyOf()
            bad[i] = (bad[i].toInt() xor 0x10).toByte()
            val got = try { Xz.text(bad) } catch (e: VErr) { null }
            if (got != null && got != text && xi != 3) fail("flip at $i decoded wrong text")
        }
        assertEquals("NotXzStream", assertFailsWith<VErr> { Xz.text("not xz at all".toBytes()) }.name)
        assertEquals("EndOfStream", assertFailsWith<VErr> { Xz.text(c.copyOf(8)) }.name)
        val hb = c.copyOf()
        hb[7] = 4
        assertEquals("WrongChecksum", assertFailsWith<VErr> { Xz.text(hb) }.name)
    }

    @Test fun xzRangeCoderMustEndAtZero() {
        val t = "#ht1 host=t\n#cols t,cpu/10\n#rows 4\n1796600000,1\n1,2\n1,2\n1,2\n"
        val good = unhex("fd377a585a0000016922de36020021010c0000008f98419ce0003b00365d00119a0a8310454aa1c6894a9ec32ca1cf9deaf00d6fde5965c17fa6277bb7a101c430f4502c8490f15652b9a918490d41e0041d682000000000f115ef7e00014e3c27ab13619042990d010000000001595a")
        assertEquals(t, Xz.text(good))
        val bad = good.copyOf()
        bad[84] = (bad[84].toInt() xor 1).toByte()
        assertEquals("ReadFailed", assertFailsWith<VErr> { Xz.text(bad) }.name)
        for (i in 30 until 85) for (bit in 0 until 8) {
            val y = good.copyOf()
            y[i] = (y[i].toInt() xor (1 shl bit)).toByte()
            assertFailsWith<VErr>("flip $i.$bit") { Xz.text(y) }
        }
    }

    @Test fun sha256Known() {
        val h = Xz.sha256("abc".toBytes(), 0, 3)
        assertEquals("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad", h.joinToString("") { (it.toInt() and 0xff).toString(16).padStart(2, '0') })
    }
}

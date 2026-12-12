package vitals

import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertNull
import kotlin.test.assertTrue
import kotlin.test.assertFailsWith

class FoundationTest {
    /** tests/data/zigfmt-cases.txt: Zig 0.17's {d} and {d:.0..3} of 400 doubles (tests/data/zigfmt-gen.zig). */
    @Test
    fun zigFloatFormatting() {
        val text = bs(Os.readFile("tests/data/zigfmt-cases.txt", 1L shl 24))
        var n = 0
        for (line in text.split('\n')) {
            if (line.isEmpty()) continue
            val f = line.split('|')
            val v = Double.fromBits(f[0].toULong(16).toLong())
            assertEquals(f[1], zfmt(v), "{d} of ${f[0]}")
            for (p in 0..3) assertEquals(f[2 + p], zfmt(v, p), "{d:.$p} of ${f[0]}")
            n++
        }
        assertEquals(400, n)
    }

    @Test
    fun zigFloatSpecials() {
        assertEquals("nan", zfmt(Double.NaN))
        assertEquals("inf", zfmt(Double.POSITIVE_INFINITY))
        assertEquals("-inf", zfmt(Double.NEGATIVE_INFINITY))
        assertEquals("-0", zfmt(-0.0))
        assertEquals("2", zfmt(1.5, 0))
        assertEquals("3", zfmt(2.5, 0))
    }

    @Test
    fun utf8PrefixAndCut() {
        assertEquals("ab", utf8Prefix("ab", 5))
        assertEquals("a", utf8Prefix(u8("aé"), 2))
        assertEquals(u8("aé"), utf8Prefix(u8("aéb"), 3))
        assertEquals("", utf8Prefix(u8("€"), 2))
        assertEquals("", utf8Prefix("abc", 0))
        assertEquals("abc 12", fmtCut(10, "abc 12"))
        assertEquals("0123456789", fmtCut(10, "0123456789"))
        assertEquals("0123456" + ELLIPSIS, fmtCut(10, "0123456789a"))
        assertEquals("abcdef" + ELLIPSIS, fmtCut(10, "abcdef" + u8("ééé")))
        assertEquals(u8("€€…"), fmtCut(10, u8("€€€€")))
        assertEquals("a", fmtCut(2, "abc"))
    }

    @Test
    fun durations() {
        assertEquals(7 * 86400L, parseDuration("7d"))
        assertEquals(90L, parseDuration("90"))
        assertEquals(1800L, parseDuration("30m"))
        assertNull(parseDuration("x"))
        assertNull(parseDuration("999999999999999999y"))
    }

    @Test
    fun localTmStaysInPrintableYears() {
        for (t in longArrayOf(Long.MIN_VALUE, -1_000_000_000_000_000L, 0, Long.MAX_VALUE)) {
            val tm = localTm(t)
            assertTrue(tm.year + 1900 in 0..9999)
        }
        fmtLocal(Long.MIN_VALUE)
    }

    @Test
    fun integersParseLikeZig() {
        assertEquals(-9223372036854775807L - 1, parseI64("-9223372036854775808"))
        assertNull(parseI64("9223372036854775808"))
        assertEquals(12L, parseI64("1_2"))
        assertNull(parseI64("_12"))
        assertNull(parseI64(""))
        assertNull(parseI64("-"))
        assertEquals(255, parseU8("255"))
        assertNull(parseU8("256"))
        assertEquals(0.5, parseF64(".5"))
        assertEquals(1.0, parseF64("1."))
        assertNull(parseF64("."))
        assertNull(parseF64("1.5f"))
        assertTrue(parseF64("nan")!!.isNaN())
        assertEquals(Double.NEGATIVE_INFINITY, parseF64("-inf"))
        assertEquals(1e30, parseF64("1e30"))
        assertEquals(12.0, parseF64("0x1.8p3"))
    }

    @Test
    fun zroundIsHalfAwayFromZero() {
        assertEquals(1.0, zround(0.5))
        assertEquals(-1.0, zround(-0.5))
        assertEquals(0.0, zround(0.49999999999999994))
        assertEquals(3.0, zround(2.5))
    }

    @Test
    fun saturatingOps() {
        assertEquals(Long.MAX_VALUE, satAdd(Long.MAX_VALUE, 1))
        assertEquals(Long.MIN_VALUE, satSub(Long.MIN_VALUE, 1))
        assertEquals(Long.MAX_VALUE, satMul(Long.MAX_VALUE, 2))
        assertEquals(Long.MIN_VALUE, satMul(Long.MIN_VALUE, 2))
        assertEquals(Long.MAX_VALUE, satMul(-1, Long.MIN_VALUE))
        assertEquals(0L, satI64(Double.NaN))
        assertEquals(Long.MAX_VALUE, satI64(1e300))
        assertEquals(-3L, floorDiv(-5, 2))
        assertEquals(1L, floorMod(-5, 2))
    }

    @Test
    fun configParse() {
        val cfg = Config()
        applyConfig(cfg, """
            # vitals config
            price_per_kwh = 0.55   # USD
            baseline_watts = 25
            style = "btop"
            mem_graphs = "split"
            [retention]
            raw = "14d"
            1m = 365
            [cache]
            ttl = "10m"
            [api]
            listen = ["100.64.0.1:7777", "127.0.0.1:7778"]
            [hosts]
            gpu-box = "100.64.0.1:7777"
            nas = "nas.example:7777"
            [plug]
            type = "shelly"
            url = "http://192.0.2.10"
        """.trimIndent())
        assertEquals(0.55, cfg.pricePerKwh)
        assertEquals(25.0, cfg.baselineWatts)
        assertEquals("split", cfg.memGraphs)
        assertEquals(600L, cfg.cacheTtl)
        assertEquals(14 * 86400L, cfg.tiers.raw.retention)
        assertEquals(365 * 86400L, cfg.tiers.m1.retention)
        assertEquals(listOf("100.64.0.1:7777", "127.0.0.1:7778"), cfg.listen)
        assertEquals("nas", cfg.hosts[1].name)
        assertEquals("shelly", cfg.plug.kind)
    }

    @Test
    fun configNumbersSaturate() {
        val cfg = Config()
        applyConfig(cfg, "interval = 1e30\nfsync_seconds = nan\n[retention]\nraw = 999999999y\n1m = -106751991167300\n[plug]\nchannel = -3\ninterval = inf")
        assertEquals(3600L, cfg.interval)
        assertEquals(1L, cfg.fsyncSeconds)
        assertEquals(0L, cfg.plug.channel)
        assertEquals(0xffffffffL, cfg.plug.interval)
        assertEquals(0L, cfg.tiers.m1.retention)
        assertFailsWith<VErr> { applyConfig(cfg, "[retention]\nraw = 999999999999999999") }
        applyConfig(cfg, "interval = 2.5\nfsync_seconds = 1e10")
        assertEquals(2L, cfg.interval)
        assertEquals(0xffffffffL, cfg.fsyncSeconds)
    }

    @Test
    fun registryAndUnits() {
        val r = Registry()
        val a = r.add("cpu", 10)
        val b = r.add("c.3", 1)
        assertEquals(a, r.add("cpu", 10))
        assertTrue(a != b)
        assertEquals(SUnit.PCT, unitOf("c.3"))
        assertEquals(SUnit.WATTS, unitOf("p.pkg"))
        assertEquals(SUnit.WATTS, unitOf("batt.w"))
        assertEquals(SUnit.RPM, unitOf("fan.0"))
        assertEquals(SUnit.CELSIUS, unitOf("t.board"))
        assertEquals(SUnit.KIBPS, unitOf("n.eth0.rx"))
        assertEquals(SUnit.MIB, unitOf("n.eth0.rxtot"))
        assertEquals(SUnit.MHZ, unitOf("cpu.mhz"))
        assertEquals(SUnit.MIB, unitOf("g0.mem"))
        assertEquals(SUnit.WATTS, unitOf("g0.pw"))
    }

    @Test
    fun resultFrameRoundTrip() {
        val res = newResult(listOf("cpu", "mem.used"), 1000, 1060, 10, "raw")
        res.series[0].scale = 10
        res.series[0].addRaw(0, 55)
        res.series[0].addRaw(0, 65)
        val b = Buf()
        Proto.encodeResult(b, res)
        assertEquals(rdU32(b.a, 0) + 4, b.len.toLong())
        assertEquals('R'.code, b.a[4].toInt())
        val f = Proto.decodeResult(b.a, 5, b.len)
        assertEquals(6L, f.nb)
        assertEquals("raw", f.tier)
        val cpu = f.find("cpu")!!
        assertEquals(10L, cpu.scale)
        assertEquals(2, cpu.n[0])
        assertEquals(60, cpu.avg[0])
        assertEquals(Proto.NONE, cpu.avg[1])
    }

    @Test
    fun resultEncodingSaturatesExtremeAverages() {
        val res = newResult(listOf("x"), 0, 60, 60, "1m")
        val big = Long.MAX_VALUE
        res.series[0].addRollup(0, big, big, big, big)
        res.series[0].addRollup(0, big, big, big, big)
        val b = Buf()
        Proto.encodeResult(b, res)
        val f = Proto.decodeResult(b.a, 5, b.len)
        assertEquals(Int.MAX_VALUE, f.series[0].avg[0])
        assertEquals(Int.MAX_VALUE, f.series[0].n[0])
    }

    @Test
    fun checkQueryRejectsExtremeRanges() {
        val names = listOf("cpu", "mem.used")
        Proto.checkQuery(1_800_000_000, 1_800_003_600, 1, names)
        assertEquals("BadRange", assertFailsWith<VErr> { Proto.checkQuery(Long.MIN_VALUE, Long.MAX_VALUE, 1, names) }.name)
        assertEquals("BadRange", assertFailsWith<VErr> { Proto.checkQuery(Long.MIN_VALUE, 0, 0xffffffffL, names) }.name)
        assertEquals("BadRange", assertFailsWith<VErr> { Proto.checkQuery(5, 5, 1, names) }.name)
        assertEquals("BadRange", assertFailsWith<VErr> { Proto.checkQuery(0, 200_001, 1, names) }.name)
        Proto.checkQuery(0, 200_000, 1, names.subList(0, 1))
        val many = List(80) { "x" }
        assertEquals("TooLarge", assertFailsWith<VErr> { Proto.checkQuery(0, 200_000, 1, many) }.name)
        Proto.checkQuery(0, 3600, 1, many)
    }

    @Test
    fun sendToClosedPeerFails() {
        Os.ignoreSigpipe()
        val p = Net.socketPair()
        p[1].close()
        val cn = Proto.Conn(p[0])
        assertFailsWith<VErr> {
            val frame = byteArrayOf(1, 0, 0, 0, 'i'.code.toByte())
            if (Os.isWindows) {
                for (i in 0 until 64) {
                    cn.send(frame)
                    Os.sleepMs(5)
                }
            } else {
                cn.send(frame)
            }
        }
        assertTrue(cn.broken)
        cn.close()
    }

    @Test
    fun jsonParsesLikeStdJson() {
        val v = Json.parse("{\"a\": [1, 2.5, \"x\\u00e9\"], \"b\": true, \"c\": null}") as JVal.Obj
        val a = v.get("a") as JVal.Arr
        assertEquals(1.0, jnum(a.items[0]))
        assertEquals(2.5, jnum(a.items[1]))
        assertEquals(u8("xé"), jstr(a.items[2]))
        assertNull(Json.parseOrNull("{\"a\":1,\"a\":2}"))
        assertNull(Json.parseOrNull("[1,]"))
        assertNull(Json.parseOrNull("\"ÿ\""))
        assertNull(Json.parseOrNull("[".repeat(5000)))
    }

    @Test
    fun pollAndPipes() {
        val p = Net.pipe()
        val req = listOf(PollReq(p[0], Ev.IN))
        assertEquals(0, Net.poll(req, 0))
        p[1].write(byteArrayOf(1, 2, 3), 0, 3)
        assertEquals(1, Net.poll(req, 1000))
        assertTrue(req[0].revents and Ev.IN != 0)
        val b = ByteArray(8)
        assertEquals(3, p[0].read(b, 0, 8))
        p[1].close()
        Net.poll(req, 1000)
        assertEquals(0, p[0].read(b, 0, 8))
        p[0].close()
    }
}

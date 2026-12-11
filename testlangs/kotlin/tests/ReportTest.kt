package vitals

import kotlin.math.abs
import kotlin.test.*

// report.zig's, energy.zig's, main.zig's and daemon.zig's tests.
class ReportTest {
    @Test fun remoteInterval() {
        assertEquals(1L, Report.remoteInterval(null))
        assertEquals(1L, Report.remoteInterval(0.0))
        assertEquals(1L, Report.remoteInterval(-5.0))
        assertEquals(1L, Report.remoteInterval(Double.NaN))
        assertEquals(86400L, Report.remoteInterval(1e30))
        assertEquals(86400L, Report.remoteInterval(Double.POSITIVE_INFINITY))
        assertEquals(2L, Report.remoteInterval(2.0))
    }

    @Test fun durSaturates() {
        assertEquals("1m05s", Report.dur(65.0))
        assertEquals("0m00s", Report.dur(-1e300))
        assertEquals("0m00s", Report.dur(Double.NaN))
        assertEquals("106751991167300d15h", Report.dur(1e300))
        assertEquals("106751991167300d15h", Report.dur(Double.POSITIVE_INFINITY))
    }

    @Test fun pickStep() {
        assertEquals(365 * 86400L, Report.pickStep(1, Long.MAX_VALUE, 50_000))
        assertEquals(1L, Report.pickStep(1, 3600, 50_000))
        assertEquals(13L, Report.pickStep(1, 7 * 86400, 50_000))
        assertEquals(120L, Report.pickStep(1, 60 * 86400, 50_000))
        assertEquals(4L, Report.pickStep(2, 3 * 86400, 100_000))
    }

    @Test fun fileModeRefusesHugeSince() {
        val root = Store.tmpDir("report")
        try {
            val cfg = Config()
            cfg.dataDir = root
            val src = Report.Source(cfg)
            val now = Os.now()
            val startRaw = now - 999999999999L * 86400
            val step = Report.pickStep(1, now - startRaw, 200_000)
            assertEquals("BadRange", assertFailsWith<VErr> { src.query(listOf("cpu"), startRaw - floorMod(startRaw, step), now, step) }.name)
            assertEquals(60L, src.query(listOf("cpu"), now - 3600, now, 60).nb)
        } finally { Store.rmTree(root) }
    }

    @Test fun jobsReplyNotObjectIsCorrupt() {
        for (t in listOf("[1,2]", "3", "\"x\"", "null", "{", "")) assertEquals("Corrupt", assertFailsWith<VErr> { Report.jobRows(t, null) }.name)
        val rows = Report.jobRows("{\"live\":[],\"done\":[{\"lease\":\"L1\",\"label\":\"b\",\"wall\":10,\"e_wh\":2},3,[]]}", null)
        assertEquals(1, rows.size)
        assertEquals("b", rows[0].key)
        Report.jobRows("{\"live\":5,\"done\":{}}", "label")
    }

    @Test fun wallRules() {
        fun look(vararg v: Pair<String, Double>): (String) -> Double? = { n -> v.firstOrNull { it.first == n }?.second }
        val names = listOf("p.pkg", "g0.pw", "g0.pl", "cpu")
        val a = Energy.wall(look("p.pkg" to 70.0, "g0.pw" to 200.0), names, Energy.Params(30.0, 0.75))!!
        assertTrue(abs(400.0 - a.w) < 1e-9)
        assertEquals(Energy.Method.estimate, a.method)
        assertEquals(Energy.Method.system, Energy.wall(look("p.sys" to 20.0, "p.cpu" to 5.0), names, Energy.Params())!!.method)
        assertNull(Energy.wall(look(), names, Energy.Params()))
        assertTrue(!Energy.isGpuPower("g0.pl") && Energy.isGpuPower("a1.pw"))
    }

    @Test fun commandFoundAfterOptions() {
        val bad = IntArray(1)
        var p = Cli.splitArgs(listOf("--data", "D", "daemon"), bad)!!
        assertEquals(listOf("daemon"), p)
        p = Cli.splitArgs(listOf("--config=X", "status"), bad)!!
        assertEquals("status", p[0])
        p = Cli.splitArgs(listOf("import-host-telemetry", "--data", "D", "DIR"), bad)!!
        assertEquals(listOf("import-host-telemetry", "DIR"), p)
        p = Cli.splitArgs(listOf("--data", "D", "import-host-telemetry", "DIR"), bad)!!
        assertEquals(listOf("import-host-telemetry", "DIR"), p)
        assertEquals(0, Cli.splitArgs(listOf("--dump", "80x24", "--host", "h"), bad)!!.size)
        assertNull(Cli.splitArgs(listOf("status", "--nope"), bad))
        assertEquals(1, bad[0])
    }

    @Test fun checkQueryLimits() {
        val names = listOf("cpu", "mem.used")
        Proto.checkQuery(1_800_000_000, 1_800_003_600, 1, names)
        assertEquals("BadRange", assertFailsWith<VErr> { Proto.checkQuery(Long.MIN_VALUE, Long.MAX_VALUE, 1, names) }.name)
        assertEquals("BadRange", assertFailsWith<VErr> { Proto.checkQuery(5, 5, 1, names) }.name)
        assertEquals("BadRange", assertFailsWith<VErr> { Proto.checkQuery(0, 200_001, 1, names) }.name)
        Proto.checkQuery(0, 200_000, 1, names.subList(0, 1))
        assertEquals("TooLarge", assertFailsWith<VErr> { Proto.checkQuery(0, 200_000, 1, List(80) { "x" }) }.name)
        Proto.checkQuery(0, 3600, 1, List(80) { "x" })
    }

    @Test fun idleClientsEvicted() {
        Os.ignoreSigpipe()
        val s = Daemon.Server()
        val peers = ArrayList<Sock>()
        try {
            for (i in 0 until Daemon.MAX_CLIENTS) {
                val p = Net.socketPair()
                peers.add(p[1])
                s.addClient(p[0], true, 1000L + i)
            }
            s.clients[0].subscribed = true
            val sub = s.clients[0]
            val oldestIdle = s.clients[1]
            run {
                val p = Net.socketPair()
                peers.add(p[1])
                s.addClient(p[0], true, 5000)
            }
            assertEquals(Daemon.MAX_CLIENTS, s.clients.size)
            assertTrue(s.clients.none { it === oldestIdle })
            assertTrue(s.clients.any { it === sub })
            for (cl in s.clients) cl.subscribed = true
            run {
                val p = Net.socketPair()
                peers.add(p[1])
                assertEquals("Full", assertFailsWith<VErr> { s.addClient(p[0], true, 6000) }.name)
            }
            assertEquals(Daemon.MAX_CLIENTS, s.clients.size)
            for (cl in s.clients.drop(1)) cl.subscribed = false
            s.sweepIdle(5000 + Daemon.IDLE_NS - 1)
            s.reap()
            assertEquals(2, s.clients.size)
            s.sweepIdle(5000 + Daemon.IDLE_NS)
            s.reap()
            assertEquals(1, s.clients.size)
            assertTrue(s.clients[0] === sub)
            s.sweepIdle(-1L)
            s.reap()
            assertEquals(1, s.clients.size)
        } finally {
            s.deinit()
            for (p in peers) p.close()
        }
    }

    @Test fun requestOfExactly1MiB() {
        val s = Daemon.Server()
        try {
            for (len in intArrayOf(Daemon.MAX_REQ, Daemon.MAX_REQ + 1)) {
                val p = Net.socketPair()
                p[1].setNonblocking(true)
                s.addClient(p[0], false, 0)
                val cl = s.clients.last()
                val frame = ByteArray(4 + len)
                Buf().also { it.u32(len.toLong()); it.a.copyInto(frame, 0, 0, 4) }
                frame[4] = 'i'.code.toByte()
                var sent = 0
                var got: Daemon.Frame? = null
                while (!cl.dead && got == null) {
                    if (sent < frame.size) {
                        val n = p[1].write(frame, sent, frame.size - sent)
                        if (n > 0) sent += n
                    }
                    s.readInput(cl)
                    got = Daemon.Server.nextFrame(cl)
                }
                if (len == Daemon.MAX_REQ) {
                    assertFalse(cl.dead)
                    assertEquals('i'.code, got!!.ty)
                    assertEquals(Daemon.MAX_REQ - 1, got.len)
                    Daemon.Server.consume(cl, got)
                    assertEquals(0, cl.inLen)
                } else assertTrue(cl.dead)
                p[1].close()
            }
        } finally { s.deinit() }
    }

    @Test fun bigAnswerDeliveredRequestsWait() {
        Os.ignoreSigpipe()
        val s = Daemon.Server()
        val p = Net.socketPair()
        try {
            s.addClient(p[0], false, 0)
            val cl = s.clients[0]
            val answerLen = 11 shl 20
            cl.out.repeatByte('R'.code, answerLen)
            assertEquals(5, p[1].write(byteArrayOf(1, 0, 0, 0, 'i'.code.toByte()), 0, 5))
            s.readInput(cl)
            Daemon.Server.flushClient(cl)
            assertFalse(cl.dead)
            assertTrue(cl.pending() > Daemon.MAX_OUT)
            assertNull(Daemon.Server.nextFrame(cl))
            p[1].setNonblocking(true)
            val buf = ByteArray(65536)
            var got = 0
            while (got < answerLen) {
                val n = p[1].read(buf, 0, buf.size)
                if (n > 0) got += n
                Daemon.Server.flushClient(cl)
                assertFalse(cl.dead)
            }
            s.readInput(cl)
            assertEquals('i'.code, Daemon.Server.nextFrame(cl)!!.ty)
            cl.out.repeatByte('L'.code, (Daemon.MAX_OUT_HARD + (4 shl 20)).toInt())
            Daemon.Server.flushClient(cl)
            assertTrue(cl.dead)
        } finally {
            s.deinit()
            p[1].close()
        }
    }
}

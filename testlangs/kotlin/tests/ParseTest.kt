package vitals

import kotlin.test.*

class ParseTest {
    private val statFixture = "cpu  1000 50 300 8000 100 10 20 0 0 0\ncpu0 500 25 150 4000 50 5 10 0 0 0\ncpu1 500 25 150 4000 50 5 10 0 0 0\nintr 12345 1 2 3\nctxt 999\nbtime 1700000000\nprocesses 4242\nprocs_running 3\nprocs_blocked 1\n"

    @Test fun parseStatAndCpuSplit() {
        val cores = Array(4) { LongArray(8) }
        val st = Parse.parseStat(statFixture, cores)
        assertEquals(2, st.ncores)
        assertEquals(1000L, st.total[0])
        assertEquals(4242L, st.forks)
        assertEquals(3L, st.procsRunning)
        val later = st.total.copyOf()
        later[0] += 60; later[2] += 20; later[3] += 100; later[4] += 20
        val s = Parse.cpuSplit(st.total, later)!!
        assertEquals(40.0, s.busy, 1e-9)
        assertEquals(30.0, s.usr, 1e-9)
        assertEquals(10.0, s.iow, 1e-9)
        assertNull(Parse.cpuSplit(st.total, st.total))
    }

    @Test fun parseMeminfo() {
        val m = Parse.parseMeminfo("MemTotal:       65000000 kB\nMemFree:         1000000 kB\nMemAvailable:   30000000 kB\nBuffers:          100000 kB\nCached:         20000000 kB\nSwapCached:            0 kB\nSReclaimable:     500000 kB\nSwapTotal:       8000000 kB\nSwapFree:        7000000 kB\nSUnreclaim:       300000 kB\nKernelStack:       20000 kB\nPageTables:        60000 kB\nPercpu:            10000 kB\n")
        assertEquals(390000L, m.wired())
        assertEquals(65000000L, m.total)
        assertEquals(30000000L, m.available)
        assertEquals(500000L, m.sreclaimable)
        assertEquals(7000000L, m.swapFree)
    }

    @Test fun pressureVmstatArcMmLoad() {
        val p = Parse.parsePressure("some avg10=1.50 avg60=0.80 avg300=0.10 total=123456\nfull avg10=0.00 avg60=0.00 avg300=0.00 total=789\n")
        assertEquals(123456L, p.someUs)
        assertEquals(789L, p.fullUs)
        assertEquals(1.5, p.someAvg10!!, 1e-9)
        assertNull(Parse.parsePressure("some avg10=0.00 avg60=0.00 avg300=0.00 total=5\n").fullUs)
        assertEquals(20L, Parse.parseVmstat("nr_free_pages 1\npswpin 10\npswpout 20\npgmajfault 30\n").pswpout)
        val a = Parse.parseArcstats("13 1 0x01 123 33456 1234 5678\nname                            type data\nhits                            4    1000\nmisses                          4    10\nsize                            4    2147483648\n")
        assertEquals(2147483648L, a.size)
        assertEquals(10L, a.misses)
        assertEquals(4096L, Parse.parseMmStat("4096 1024 2048 0 2048 0 0 0 0\n")!![0])
        assertEquals(2.5, Parse.parseLoad1("2.50 1.00 0.50 2/300 1234\n")!!, 1e-9)
        assertEquals(0.5, Parse.parseLoad("2.50 1.00 0.50 2/300 1234\n")!![2], 1e-9)
        assertEquals(1700000000L, Parse.parseBtime("cpu 1 2 3\nbtime 1700000000\nprocesses 5\n"))
        assertEquals(3000.0, Parse.parseCpuinfoMhz("processor\t: 0\ncpu MHz\t\t: 2000.000\nprocessor\t: 1\ncpu MHz\t\t: 4000.000\n")!!, 1e-9)
        assertEquals(7L, Parse.coreLabel("Core 7\n"))
        assertNull(Parse.coreLabel("Package id 0\n"))
    }

    @Test fun diskstatsAndNetdev() {
        val d = Parse.diskList(" 259       0 nvme0n1 1000 10 2048 300 500 20 4096 600 0 700 900 0 0 0 0\n   8       0 sda 1 2 3\n   8      16 sdb 10 0 80 5 20 0 160 9 0 15 14 0 0 0 0\n")
        assertEquals(2, d.size)
        assertEquals("nvme0n1", d[0].name)
        assertEquals(2048L, d[0].rdSectors)
        assertEquals(4096L, d[0].wrSectors)
        assertEquals(700L, d[0].ioMs)
        assertEquals("sdb", d[1].name)
        val n = Parse.netList("Inter-|   Receive                                                |  Transmit\n face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n    lo:  100 1 0 0 0 0 0 0  100 1 0 0 0 0 0 0\n  eth0: 5000 10 0 0 0 0 0 0 7000 12 0 0 0 0 0 0\n")
        assertEquals("lo", n[0].name)
        assertEquals("eth0", n[1].name)
        assertEquals(7000L, n[1].tx)
    }

    @Test fun cgroupFiles() {
        assertEquals(1500L, Parse.parseCpuStat("usage_usec 1500\nuser_usec 1000\nsystem_usec 500\nnr_periods 0\n").usageUs)
        val io = Parse.parseIoStat("259:0 rbytes=100 wbytes=200 rios=1 wios=2 dbytes=0 dios=0\n8:0 rbytes=1 wbytes=2\n")
        assertEquals(101L, io[0])
        assertEquals(202L, io[1])
        assertEquals("/user.slice/x.scope", Parse.cgroupV2Path("0::/user.slice/x.scope\n"))
    }

    @Test fun sigAndGpuMetrics() {
        assertEquals(1200.0, Parse.sig(1234.0, 2))
        assertEquals(7.0, Parse.sig(7.2, 2))
        assertEquals(0.0, Parse.sig(-1.0, 2))
        assertEquals(0.0, Parse.sig(0.1234, 2)) // Zig: below 100 rounds to whole
        val b = ByteArray(80)
        b[2] = 2
        fun w(o: Int, v: Int) { b[o] = v.toByte(); b[o + 1] = (v shr 8).toByte() }
        w(40, 15); w(42, 6000); w(44, 4000); w(46, 0xFFFF)
        val s = Parse.parseGpuMetricsV2(b)!!
        assertEquals(6.0, s.cpu, 1e-9)
        assertNull(s.gfx)
        assertEquals(15.0, s.socket)
    }

    @Test fun saturatingSums() {
        val io = Parse.parseIoStat("8:0 rbytes=18446744073709551615 wbytes=1\n8:16 rbytes=5 wbytes=2\n")
        assertEquals(-1L, io[0])
        assertEquals(3L, io[1])
        val m = Parse.MemInfo()
        m.sunreclaim = -1L
        m.percpu = 10
        assertEquals(-1L, m.wired())
    }

    @Test fun wrapDelta() {
        assertEquals(5L, Parse.wrapDelta(15, 10, 100))
        assertEquals(15L, Parse.wrapDelta(5, 90, 100))
        assertEquals(0L, Parse.wrapDelta(5, 90, 0))
        assertEquals(0L, Parse.wrapDelta(5, 500, 100))
    }

    @Test fun readCpuTopo() {
        val root = LTest.tmpDir("topo")
        try {
            LTest.write("$root/cpu0/topology/core_id", "3\n")
            LTest.write("$root/cpu0/topology/physical_package_id", "1\n")
            val t = Parse.readCpuTopo(root, 0)!!
            assertEquals(3L, t.core)
            assertEquals(1L, t.pkg)
            assertNull(Parse.readCpuTopo(root, 1))
        } finally { LTest.rmTree(root) }
    }

    @Test fun collectorHelpers() {
        assertEquals(0, LinuxCollector.agentKind("2.1.30"))
        assertEquals(0, LinuxCollector.agentKind("claude"))
        assertEquals(2, LinuxCollector.agentKind("node-MainThread"))
        assertNull(LinuxCollector.agentKind("bash"))
        assertEquals("Ryzen 5 5600X 6-Core", LinuxCollector.cleanCpuName("AMD Ryzen 5 5600X 6-Core Processor", 48))
        assertEquals("Ryzen ", LinuxCollector.cleanCpuName("AMD Ryzen " + u8("éé"), 7))
        val long = "a".repeat(254) + "Ã©"
        assertEquals(254, utf8Prefix(long, 255).length)
    }

    @Test fun raplHelperReply() {
        val max = longArrayOf(0, 0)
        var e = Rapl.parseHelperReply("100 - 262143328850 -", false, max)
        assertEquals(100L, e[0]); assertNull(e[1])
        assertEquals(listOf(262143328850L, 0L), max.toList())
        e = Rapl.parseHelperReply("200 - 262143328850 -", false, max)
        assertEquals(200L, e[0])
        assertEquals(listOf(262143328850L, 0L), max.toList())
        max.fill(0)
        e = Rapl.parseHelperReply("5 7 1000 2000", false, max)
        assertEquals(7L, e[1])
        assertEquals(listOf(1000L, 2000L), max.toList())
        max.fill(0)
        e = Rapl.parseHelperReply("5", true, max)
        assertEquals(5L, e[0])
        assertEquals(listOf(0L, 0L), max.toList())
    }

    @Test fun mapsPathAndPlug() {
        assertEquals("/opt/my libs/libnvidia-ml.so.1", Nvml.mapsPath("7f0000000000-7f0000100000 r-xp 00000000 08:01 1234                       /opt/my libs/libnvidia-ml.so.1"))
        assertEquals("", Nvml.mapsPath("7f0000100000-7f0001300000 rw-p 00000000 00:00 0 "))
        assertEquals("", Nvml.mapsPath("7f0000100000-7f0001300000 rw-p 00000000 00:00 0"))
        assertEquals("[heap]", Nvml.mapsPath("55d0-55e0 rw-p 00000000 00:00 0      [heap]"))
        assertEquals(12.3, Plug.parsePower(Plug.Kind.shelly, "{\"id\":0,\"source\":\"init\",\"output\":true,\"apower\":12.3,\"voltage\":230.1}"))
        assertEquals(101.5, Plug.parsePower(Plug.Kind.shelly1, "{\"power\":101.5,\"overpower\":0.00,\"is_valid\":true}"))
        assertEquals(87.0, Plug.parsePower(Plug.Kind.tasmota, "{\"StatusSNS\":{\"Time\":\"x\",\"ENERGY\":{\"Total\":1.2,\"Power\":87,\"Voltage\":231}}}"))
        assertNull(Plug.parsePower(Plug.Kind.shelly, "{\"power\":5}"))
        val cfg = PlugCfg(); cfg.url = "https://x"
        assertEquals("HttpsUnsupported", assertFailsWith<VErr> { Plug.Plug(cfg, Registry()) }.name)
        cfg.url = "http://192.0.2.10/x"
        val p = Plug.Plug(cfg, Registry())
        assertEquals("192.0.2.10:80", p.st.host)
        assertEquals("192.0.2.10", p.st.hostname)
    }
}

class NvmlAbsentTest {
    @Test fun absentLibraryGivesNull() {
        if (Os.isMacos) assertNull(Nvml.load())
        assertNull(nvmlOpen("libvitals-no-such-lib.so.1"))
    }
}

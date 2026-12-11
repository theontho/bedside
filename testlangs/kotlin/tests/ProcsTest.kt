package vitals

import kotlin.test.*

// procs.zig's tests.
class ProcsTest {
    @Test fun parseStatHostileName() {
        val text = "4242 (tmux: server (x) ) S 1 4242 4242 0 -1 4194560 1830 0 2 0 120 45 0 0 20 0 3 0 99887766 15400960 2468 18446744073709551615 1 1 0 0 0 0 0 4096 134759943 0 0 0 17 5 0 0 0 0 0\n"
        val st = Procs.parseStat(text)!!
        assertEquals("tmux: server (x) ", st.comm)
        assertEquals('S', st.state)
        assertEquals(1, st.ppid)
        assertEquals(165L, st.ticks)
        assertEquals(3L, st.threads)
        assertEquals(99887766L, st.start)
        assertEquals(2468L, st.rssPages)
        assertNull(Procs.parseStat("12 (x) S 1 2"))
        assertNull(Procs.parseStat("garbage"))
    }

    @Test fun parseIoStatusCmdline() {
        val io = "rchar: 2012\nwchar: 1344\nsyscr: 7\nsyscw: 4\nread_bytes: 4096\nwrite_bytes: 8192\ncancelled_write_bytes: 0\n"
        assertContentEquals(longArrayOf(4096, 8192), Procs.parseIo(io))
        assertNull(Procs.parseIo("rchar: 1\n"))
        assertEquals(1000L, Procs.parseStatusUid("Name:\tbash\nUmask:\t0022\nState:\tS (sleeping)\nUid:\t1000\t1000\t1000\t1000\n"))
        assertEquals("python3 -c print(1) ", Procs.cmdline("python3\u0000-c\u0000print(1)\t\u0000", 64))
        assertEquals("", Procs.cmdline("", 64))
        assertEquals(0L, Procs.statU64("x1"))
        assertEquals(-1L, Procs.statU64("18446744073709551615"))
        assertEquals(0L, Procs.statU64("18446744073709551616"))
    }

    @Test fun procArgs2AndNettop() {
        val body = "/bin/zsh\u0000\u0000\u0000zsh\u0000-l\u0000HOME=/x\u0000".toBytes()
        val raw = ByteArray(4 + body.size)
        raw[0] = 2
        body.copyInto(raw, 4)
        assertEquals("zsh -l", Procs.procArgs2(raw, raw.size, 64))
        assertEquals("zs", Procs.procArgs2(raw, raw.size, 2))
        val e = Procs.parseNettopLine("com.apple.WebKi.8123,3141120,3747468,")!!
        assertEquals(8123, e.pid)
        assertEquals(3141120L, e.rx)
        assertEquals(3747468L, e.tx)
        assertNull(Procs.parseNettopLine(",bytes_in,bytes_out,"))
        assertNull(Procs.parseNettopLine("x.12,1"))
    }

    private fun proc(pid: Int, cpu: Float? = null, mem: Long? = null, rd: Double? = null, wr: Double? = null, rx: Double? = null, watts: Float? = null) =
        Procs.Proc(pid).also { it.cpu = cpu; it.mem = mem; it.rd = rd; it.wr = wr; it.rx = rx; it.watts = watts }

    @Test fun topNByEachKey() {
        val list = listOf(
            proc(10, 5f, 300, 10.0, 0.0, watts = 0.5f),
            proc(11, 50f, 100),
            proc(12, null, 900, 0.0, 1000.0, 5.0, 2f),
            proc(13, 50f, 200),
        )
        val exp = listOf(Procs.Key.cpu to intArrayOf(11, 13), Procs.Key.mem to intArrayOf(12, 10), Procs.Key.disk to intArrayOf(12, 10),
            Procs.Key.net to intArrayOf(12, 10), Procs.Key.energy to intArrayOf(12, 10))
        for ((k, first) in exp) {
            val top = Procs.topN(list, k, 2)
            assertEquals(2, top.size)
            assertEquals(first[0], list[top[0]].pid, k.name)
            assertEquals(first[1], list[top[1]].pid, k.name)
        }
        val all = Procs.topN(list, Procs.Key.cpu, 99)
        assertEquals(12, list[all[3]].pid)
    }

    @Test fun payloadRoundTrip() {
        val b = Buf()
        b.str("sort=mem\nkeys=cpu,mem,disk,energy\nenergy=est\nprocs=412\nunreadable=3\nwindow=1.00\ninterval=4\nfuture=ignored\n\n")
        val p = proc(77, 12.34f, 1L shl 30, 512.0, null, watts = 1.5f)
        p.setName("my\tproc")
        Procs.writeRow(b, p, "alice", "my proc --flag\twith tab")
        b.str("88\tbob\t1.0\t-\t-\t-\t-\t-\t-\tsh\t\textra\tcolumns\n")
        val hdr = Procs.Header()
        val rows = Array(4) { Procs.Row() }
        val n = Procs.parse(b.toBstr(), hdr, rows)
        assertEquals(2, n)
        assertEquals(Procs.Key.mem, hdr.sort)
        assertTrue(hdr.keys[Procs.Key.disk.ordinal] && !hdr.keys[Procs.Key.net.ordinal])
        assertTrue(hdr.energyEst)
        assertEquals(412L, hdr.procs)
        assertEquals(3L, hdr.unreadable)
        assertEquals(4.0, hdr.interval)
        assertEquals(77, rows[0].pid)
        assertEquals("alice", rows[0].user)
        assertEquals(12.3, rows[0].cpu!!, 0.001)
        assertEquals((1L shl 30).toDouble(), rows[0].mem)
        assertTrue(rows[0].wr == null && rows[0].rx == null)
        assertEquals("my proc", rows[0].name)
        assertEquals("my proc --flag with tab", rows[0].args)
        assertEquals("sh", rows[1].name)
        assertNull(rows[1].mem)
        assertEquals("77\talice\t12.3\t1073741824\t512\t-\t-\t-\t1.500\tmy proc\tmy proc --flag with tab\n",
            b.toBstr().split('\n')[9] + "\n")
        assertEquals(0, Procs.parse("", hdr, rows))
        assertEquals(0, Procs.parse("sort=bogus\n\nnot-a-pid\tx\n", hdr, rows))
        assertEquals(Procs.Key.cpu, hdr.sort)
    }

    @Test fun liveScan() {
        val s = Procs.Scanner()
        try {
            s.scan(Os.monoNs(), 10.0)
            Os.sleepMs(50)
            s.scan(Os.monoNs(), 10.0)
            assertTrue(s.list.isNotEmpty())
            val me = s.list.firstOrNull { it.pid == Os.getpid() }
            assertNotNull(me)
            assertTrue(me.mem!! > 0)
            assertNotNull(me.cpu)
            val b = Buf()
            s.write(b, Procs.Opts(Procs.Key.mem, 5))
            val hdr = Procs.Header()
            val rows = Array(8) { Procs.Row() }
            val n = Procs.parse(b.toBstr(), hdr, rows)
            assertTrue(n in 1..5)
            assertTrue(rows[0].name.isNotEmpty())
            if (n > 1) assertTrue(rows[0].mem!! >= rows[1].mem!!)
            assertTrue(rows[0].user.isNotEmpty())
        } finally { s.close() }
    }

    @Test fun periodAndPowerMean() {
        val S = Procs.PERIOD_SMALL_NS
        val L = Procs.PERIOD_LARGE_NS
        assertEquals(S, Procs.nextPeriod(S, 0))
        assertEquals(S, Procs.nextPeriod(S, 1100))
        assertEquals(L, Procs.nextPeriod(S, 1101))
        assertEquals(L, Procs.nextPeriod(L, 1101))
        assertEquals(L, Procs.nextPeriod(L, 1000))
        assertEquals(L, Procs.nextPeriod(L, 900))
        assertEquals(S, Procs.nextPeriod(L, 899))
        assertEquals(S, Procs.nextPeriod(S, 1000))
        val m = Procs.PowerMean()
        assertEquals(7.0, m.take(7.0))
        assertNull(m.take(null))
        m.add(10.0); m.add(null); m.add(Double.NaN); m.add(20.0)
        assertEquals(15.0, m.take(99.0))
        assertEquals(99.0, m.take(99.0))
    }

    // ---- Linux: a fake proc root (procs.zig's fake-root tests)

    private fun overwrite(dir: String, name: String, data: String) {
        mkdirp(dir)
        val f = Os.open("$dir/$name", O.WRONLY or O.CREAT or O.TRUNC, 0x180)
        try { f.writeAll(data.toBytes()) } finally { f.close() }
    }
    private fun fakeProc(root: String, pid: Int, ticks: Long, start: Long, rd: Long) {
        overwrite("$root/$pid", "stat", "$pid (x y) S 1 1 1 0 -1 0 0 0 0 0 $ticks 0 0 0 20 0 1 0 $start 100 25 0\n")
        overwrite("$root/$pid", "io", "rchar: 1\nread_bytes: $rd\nwrite_bytes: 0\n")
    }
    private fun fakeStatOnly(root: String, pid: Int) =
        overwrite("$root/$pid", "stat", "$pid (idle) S 1 1 1 0 -1 0 0 0 0 0 5 0 0 0 20 0 1 0 $pid 100 25 0\n")
    private fun rmTree(p: String) {
        val names = Os.listDir(p)
        if (names == null) { Os.unlink(p); return }
        for (n in names) rmTree("$p/$n")
        Os.rmdir(p)
    }
    private fun tmpRoot(tag: String): String {
        val r = "${Os.getenv("TMPDIR")?.trimEnd('/') ?: "/tmp"}/vitals-kt-$tag-${Os.getpid()}-${Os.monoNs()}"
        mkdirp(r)
        return r
    }
    private fun find(s: Procs.Scanner, pid: Int) = s.list.firstOrNull { it.pid == pid }
    private fun held(s: Procs.Scanner): Long = s.prev.values.sumOf { (if (it.statFd != null) 1L else 0L) + (if (it.ioFd != null) 1L else 0L) }

    @Test fun linuxKeepsStatFds() {
        if (!Os.isLinux) return
        val s = Procs.Scanner()
        try {
            s.scan(Os.monoNs(), null)
            val n1 = s.openFds
            assertTrue(n1 > 0 && n1 <= s.fdBudget)
            Os.sleepMs(20)
            s.scan(Os.monoNs(), 10.0)
            assertTrue(s.openFds <= n1 + 64)
            assertEquals(s.openFds, held(s))
            s.reset()
            assertEquals(0L, s.openFds)
        } finally { s.close() }
    }

    @Test fun linuxFakeRootRates() {
        if (!Os.isLinux) return
        val root = tmpRoot("fakeproc")
        try {
            fakeProc(root, 100, 1000, 77, 0)
            fakeProc(root, 200, 500, 88, 0)
            overwrite("$root/300", "stat", "300 (noio) S 1 1 1 0 -1 0 0 0 0 0 9 0 0 0 20 0 1 0 99 100 25 0\n")
            val s = Procs.Scanner(root)
            val ms = 1_000_000L
            s.scan(1000 * ms, 10.0)
            assertEquals(3, s.list.size)
            assertNull(find(s, 100)!!.cpu)
            assertEquals(25 * s.page, find(s, 100)!!.mem)
            assertNull(s.prev[100]!!.ioFd)
            assertTrue(s.prev[300]!!.ioDenied)
            fakeProc(root, 100, 1050, 77, 4096)
            s.scan(3000 * ms, 10.0)
            val p = find(s, 100)!!
            assertEquals(25.0, p.cpu!!.toDouble(), 0.001)
            assertEquals(2048.0, p.rd)
            assertEquals(10.0, p.watts!!.toDouble(), 0.001)
            assertEquals(0.0, find(s, 200)!!.rd)
            assertNull(find(s, 300)!!.rd)
            assertNotNull(s.prev[100]!!.ioFd)
            fakeProc(root, 100, 1060, 77, 6096)
            s.scan(5000 * ms, 10.0)
            assertEquals(1000.0, find(s, 100)!!.rd)
            assertNotNull(s.prev[100]!!.ioFd)
            fakeProc(root, 100, 3, 999, 50)
            s.scan(7000 * ms, 10.0)
            val q = find(s, 100)!!
            assertTrue(q.cpu == null && q.rd == null && q.watts == null)
            assertNull(s.prev[100]!!.ioFd)
            assertEquals(s.openFds, held(s))
            s.reset()
            assertEquals(0L, s.openFds)
            s.close()
        } finally { rmTree(root) }
    }

    @Test fun linuxFakeRootPeriod() {
        if (!Os.isLinux) return
        val root = tmpRoot("fakeproc-period")
        try {
            fakeProc(root, 100, 1000, 77, 0)
            fakeProc(root, 200, 500, 88, 0)
            for (i in 0 until 1148) fakeStatOnly(root, 1000 + i)
            val s = Procs.Scanner(root)
            val ms = 1_000_000L
            assertEquals(Procs.PERIOD_SMALL_NS, s.periodNs)
            s.scan(1000 * ms, 10.0)
            assertEquals(1150, s.list.size)
            assertEquals(Procs.PERIOD_LARGE_NS, s.periodNs)
            assertEquals(Procs.PERIOD_SMALL_NS, s.periodNow())
            assertTrue(!s.due(2900 * ms, 0) && s.due(3000 * ms, 0))
            s.scan(3000 * ms, 10.0)
            assertEquals(Procs.PERIOD_LARGE_NS, s.periodNow())
            assertTrue(!s.due(6900 * ms, 0) && s.due(6900 * ms, 100 * ms) && s.due(7000 * ms, 0))
            run {
                val b = Buf()
                s.write(b, Procs.Opts(Procs.Key.cpu, 1, false))
                val hdr = Procs.Header()
                Procs.parse(b.toBstr(), hdr, Array(1) { Procs.Row() })
                assertEquals(4.0, hdr.interval)
                assertEquals(1150L, hdr.procs)
            }
            fakeProc(root, 100, 1200, 77, 8192)
            fakeProc(root, 200, 700, 88, 0)
            s.scan(7000 * ms, 12.0)
            val p = find(s, 100)!!
            assertEquals(4.0, s.windowS, 1e-9)
            assertEquals(50.0, p.cpu!!.toDouble(), 0.001)
            assertEquals(2048.0, p.rd)
            assertEquals(6.0, p.watts!!.toDouble(), 0.001)
            assertEquals(6.0, find(s, 200)!!.watts!!.toDouble(), 0.001)
            assertEquals(0f, find(s, 1000)!!.cpu)
            for (i in 948 until 1148) rmTree("$root/${1000 + i}")
            s.scan(11000 * ms, 10.0)
            assertEquals(950, s.list.size)
            assertEquals(Procs.PERIOD_LARGE_NS, s.periodNs)
            for (i in 848 until 948) rmTree("$root/${1000 + i}")
            s.scan(15000 * ms, 10.0)
            assertEquals(850, s.list.size)
            assertEquals(Procs.PERIOD_SMALL_NS, s.periodNs)
            for (i in 848 until 1048) fakeStatOnly(root, 1000 + i)
            s.scan(17000 * ms, 10.0)
            assertEquals(1050, s.list.size)
            assertEquals(Procs.PERIOD_SMALL_NS, s.periodNs)
            s.reset()
            assertTrue(s.due(17001 * ms, 0))
            assertEquals(Procs.PERIOD_SMALL_NS, s.periodNow())
            s.close()
        } finally { rmTree(root) }
    }
}

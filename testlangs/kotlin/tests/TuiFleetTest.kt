package vitals

import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertTrue
import kotlin.test.assertFalse
import kotlin.test.assertNotNull
import kotlin.test.assertNull

class TuiFleetTest {
    private fun fakeHost(f: Fleet.Fleet, i: Int, kind: Char) {
        val h = f.hosts[i]
        if (kind == 'x') {
            h.state = Fleet.State.down
            h.reconnectAtNs = Os.monoNs() + 4_000_000_000L
            return
        }
        val names = listOf("cpu", "load1", "t.cpu", "mem.total", "mem.used", "mem.free", "mem.app", "mem.wired", "mem.comp", "mem.cache", "g0.u", "g0.mem", "g0.memt", "g0.t", "g0.pw", "g0.pl", "p.pkg", "d.nvme0n1.u", "n.eno1.rx", "n.eno1.tx")
        h.dir.reset(names.size)
        for (k in names.indices) {
            h.dir.set(k, names[k], 1)
            h.dir.vals[k] = (5 + (k * 37) % 90).toLong()
        }
        h.dir.vals[3] = 64000
        h.info.set(if (kind == 'g') "host=gpu-box\ncpu=Ryzen 5 5600X 6-Core\ngpu.g0=RTX 3090\nif.eno1=ether\ninterval=1\n"
        else "host=nas\ncpu=Ryzen 3 PRO 5350GE\nif.eno1=ether\n")
        h.have = true
        h.liveSeen = true
        h.state = Fleet.State.live
        h.lastFrameNs = Os.monoNs()
        repeat(300) { Fleet.pushHist(h) }
    }

    private fun hosts(vararg p: Pair<String, String>) = p.map { Host(it.first, it.second) }

    @Test
    fun layoutStaysInside() {
        val f = Fleet.Fleet(hosts("local" to "/nonexistent", "gpu-box" to "127.0.0.1:1", "nas" to "127.0.0.1:2", "away" to "127.0.0.1:3"))
        fakeHost(f, 0, 'g')
        fakeHost(f, 1, 'g')
        f.hosts[1].info.set("host=gpu-box2\ngpu.g0=RTX 3090\n")
        fakeHost(f, 2, 'n')
        fakeHost(f, 3, 'x')
        val s = Screen()
        for (sz in listOf(200 to 55, 120 to 40, 80 to 24, 40 to 60, 60 to 40, 30 to 20, 20 to 5, 160 to 12, 100 to 10)) {
            s.resize(sz.first, sz.second)
            s.clear()
            s.clipped = 0
            Fleet.draw(f, s, "", null)
            assertEquals(0, s.clipped, "clipped at ${sz.first}x${sz.second}")
        }
    }

    private class Fr(val ty: Char, val p: ByteArray)

    private fun feedHost(f: Fleet.Fleet, h: Fleet.Host, frames: List<Fr>) {
        if (h.conn == null) h.conn = Proto.Conn(Net.socketPair()[0])
        val cn = h.conn!!
        for (fr in frames) {
            val need = cn.inLen + 5 + fr.p.size
            if (need > cn.inb.size) cn.inb = cn.inb.copyOf(need * 2)
            val n = fr.p.size + 1
            cn.inb[cn.inLen] = n.toByte(); cn.inb[cn.inLen + 1] = (n shr 8).toByte(); cn.inb[cn.inLen + 2] = (n shr 16).toByte(); cn.inb[cn.inLen + 3] = (n shr 24).toByte()
            cn.inb[cn.inLen + 4] = fr.ty.code.toByte()
            fr.p.copyInto(cn.inb, cn.inLen + 5)
            cn.inLen += 5 + fr.p.size
        }
        f.drain(h)
        h.conn?.let { it.inLen = 0; it.start = 0 }
    }

    private fun dropConns(f: Fleet.Fleet) {
        for (h in f.hosts) { h.conn?.close(); h.conn = null }
    }

    private fun liveFrame(): ByteArray {
        val b = Buf()
        b.i64(1)
        b.u16(0)
        return b.items()
    }

    @Test
    fun duplicateMidDrain() {
        val f = Fleet.Fleet(hosts("local" to "/x", "mac" to "/y"))
        f.hosts[0].info.set("host=mac\n")
        val live = liveFrame()
        feedHost(f, f.hosts[1], listOf(Fr('I', "host=mac\n".toBytes()), Fr('L', live), Fr('L', live)))
        assertTrue(f.hosts[1].dup && f.hosts[1].conn == null && !f.hosts[1].have)
        dropConns(f)
    }

    @Test
    fun hostileFrames() {
        val f = Fleet.Fleet(hosts("local" to "/x", rep(u8("hé"), 10) to "/y"))
        val h = f.hosts[0]
        val d = Buf()
        val names = listOf("cpu", "n.rx", "n.tx", "d.u", "g0.u", "g0.pw", "t.cpu", "mem.total", "mem.used", "load1")
        d.u32(1)
        d.u16(names.size)
        for (n in names) { Proto.str16(d, n); d.u32(1) }
        val l = Buf()
        l.i64(Long.MAX_VALUE)
        l.u16(names.size)
        for (i in names.indices) l.i32(if (i % 2 == 0) Int.MAX_VALUE else Int.MIN_VALUE + 1)
        val e3 = u8("€")
        val info = "host=" + rep(e3, 9) + "\nint=1\ninterval=1e300\ngpu.=x\ngpu.g0=G\nif.=ether\ncpu=" + rep(e3, 13) + "\n"
        feedHost(f, h, listOf(Fr('I', info.toBytes()), Fr('D', d.items()), Fr('L', l.items())))
        val s = Screen()
        for (sz in listOf(120 to 40, 50 to 20, 23 to 9)) {
            s.resize(sz.first, sz.second)
            s.clear()
            Fleet.draw(f, s, "", null)
        }
        val di = d.items()
        for (cut in 1 until di.size) {
            feedHost(f, h, listOf(Fr('D', di.copyOf(cut)), Fr('L', l.items())))
            s.clear()
            Fleet.draw(f, s, "", null)
        }
        dropConns(f)
    }

    @Test
    fun topNameCut() {
        val f = Fleet.Fleet(hosts("local" to "/x"))
        val h = f.hosts[0]
        val cases = listOf(
            rep(u8("Ä"), 20) to rep(u8("Ä"), 16),
            rep(u8("€"), 20) to rep(u8("€"), 10),
            rep(u8("😀"), 9) to rep(u8("😀"), 8),
            rep("a", 40) to rep("a", 32),
            rep("x", 31) + u8("Ä") to rep("x", 31),
            u8("short Ä") to u8("short Ä"),
        )
        for ((name, want) in cases) {
            val p = "sort=cpu\n\n1\troot\t50\t\t\t\t\t\t\t$name\t\n"
            feedHost(f, h, listOf(Fr('P', p.toBytes())))
            assertEquals(want, h.topName)
        }
        dropConns(f)
    }

    @Test
    fun duplicatesOrderIndependent() {
        for (order in listOf(intArrayOf(0, 1, 2), intArrayOf(1, 0, 2), intArrayOf(2, 1, 0), intArrayOf(1, 2, 0))) {
            val f = Fleet.Fleet(hosts("local" to "/x", "mac" to "/y", "other" to "/z"))
            val names = listOf("host=mac\n", "host=mac\n", "host=gpu-box\n")
            for (i in order) feedHost(f, f.hosts[i], listOf(Fr('I', names[i].toBytes())))
            assertTrue(!f.hosts[0].dup && f.hosts[1].dup && !f.hosts[2].dup)
            assertNull(f.hosts[1].conn)
            dropConns(f)
        }
    }

    @Test
    fun hidesSameName() {
        val f = Fleet.Fleet(hosts("local" to "/x", "mac" to "/y"))
        f.hosts[0].info.set("host=mac\n")
        f.hosts[1].info.set("host=mac\n")
        f.markDups()
        assertTrue(!f.hosts[0].dup && f.hosts[1].dup)
    }

    @Test
    fun reconnectedNotLiveBeforeFrame() {
        Os.ignoreSigpipe()
        val f = Fleet.Fleet(hosts("gpu-box" to "127.0.0.1:1"))
        fakeHost(f, 0, 'g')
        val h = f.hosts[0]
        assertEquals("live", Fleet.stateLabel(h).t)
        val pair = Net.socketPair()
        f.lost(h)
        f.established(h, pair[0])
        val sl = Fleet.stateLabel(h)
        assertTrue(sl.t != "live")
        assertTrue(sl.warn)
        Fleet.onLive(h, Reader(liveFrame()))
        assertEquals("live", Fleet.stateLabel(h).t)
        h.conn?.close()
        pair[1].close()
    }

    @Test
    fun triesEveryAddress() {
        val l = Net.listenTcp("127.0.0.1", "0", 4)
        val port = l.port().toString()
        // a closed port on ::1 (or, without IPv6, a refused IPv4 port), then the listener
        val first = Net.resolve("::1", port)?.firstOrNull() ?: Net.resolve("127.0.0.1", "1")!!.first()
        val good = Net.resolve("127.0.0.1", port)!!.first()
        val f = Fleet.Fleet(hosts("x" to "localhost:1"))
        f.open = true
        val h = f.hosts[0]
        h.addrs = listOf(first, good)
        h.addrI = 0
        h.state = Fleet.State.connecting
        f.connectNext(h)
        val until = Os.monoNs() + 3_000_000_000L
        val reqs = ArrayList<PollReq>()
        while (h.conn == null && h.state != Fleet.State.down && Os.monoNs() < until) {
            reqs.clear()
            val n = f.fds(reqs)
            if (n == 0) break
            Net.poll(reqs, 100)
            f.handle(reqs, 0, n)
        }
        assertNotNull(h.conn)
        assertEquals(Fleet.State.live, h.state)
        assertEquals(1, h.addrI)
        f.close()
        l.close()
    }

    @Test
    fun lookupsOffThread() {
        val f = Fleet.Fleet(hosts("a" to "127.0.0.1:1", "b" to "127.0.0.1:2"))
        f.open()
        val until = Os.monoNs() + 5_000_000_000L
        val reqs = ArrayList<PollReq>()
        while ((f.hosts[0].state != Fleet.State.down || f.hosts[1].state != Fleet.State.down) && Os.monoNs() < until) {
            reqs.clear()
            val n = f.fds(reqs)
            if (n > 0) Net.poll(reqs, 20) else Os.sleepMs(20)
            f.handle(reqs, 0, n)
            f.tick()
        }
        assertEquals(Fleet.State.down, f.hosts[0].state)
        assertNull(f.hosts[0].res)
        f.hosts[1].reconnectAtNs = 1
        f.tick()
        f.close()
        assertNull(f.hosts[1].res)
    }

    private fun screenLine(s: Screen, y: Int): String {
        val sb = StringBuilder()
        for (x in 0 until s.w) sb.append(cpStr(s.ch[y * s.w + x]))
        return sb.toString()
    }

    @Test
    fun scrollMath() {
        val sizes = listOf(40 to 80, 80 to 24, 120 to 40, 200 to 60, 50 to 100, 60 to 40, 100 to 10, 30 to 5)
        for (n in listOf(1, 16, 40, 100)) for (sz in sizes) {
            val g0 = Fleet.gridFor(sz.first, sz.second, n, 0)
            assertTrue(g0.vis >= 1 && g0.vis <= g0.rows)
            assertTrue(g0.rows * g0.cols >= n && (g0.rows - 1) * g0.cols < n)
            var sum = 0
            for (r in 0 until g0.vis) sum += g0.rowH(r)
            assertEquals(g0.avail, sum)
            if (g0.scrolls()) {
                if (g0.avail >= Fleet.CARD_MIN) assertTrue(g0.rowH(g0.vis - 1) >= Fleet.CARD_MIN)
                assertTrue(g0.footer)
                assertEquals(0, g0.above())
                assertTrue(g0.below(n) > 0)
                val ge = Fleet.gridFor(sz.first, sz.second, n, 1 shl 20)
                assertEquals(ge.rows - ge.vis, ge.first)
                assertEquals(0, ge.below(n))
                assertTrue(ge.above() > 0)
                for (sc in 0..ge.first) {
                    val g = Fleet.gridFor(sz.first, sz.second, n, sc)
                    val shown = minOf(n, (g.first + g.vis) * g.cols) - g.first * g.cols
                    assertEquals(n, g.above() + shown + g.below(n))
                }
            } else {
                assertEquals(0, g0.below(n))
                if (g0.avail >= Fleet.CARD_MIN * g0.rows) assertTrue(g0.rowH(g0.vis - 1) >= Fleet.CARD_MIN)
            }
        }
        assertFalse(Fleet.gridFor(80, 24, 1, 0).scrolls())
        assertFalse(Fleet.gridFor(200, 60, 16, 0).scrolls())
        val g = Fleet.gridFor(80, 24, 100, 0)
        assertEquals(1, g.cols)
        assertEquals(4, g.vis)
        assertEquals(96, Fleet.gridFor(80, 24, 100, 99).first)
        assertEquals(2, Fleet.gridFor(200, 60, 100, 0).cols)
    }

    @Test
    fun scrollsPast16() {
        val all = (0 until 100).map { Host("h$it", "/nonexistent") }
        for (n in listOf(1, 16, 40, 100)) {
            val f = Fleet.Fleet(all.subList(0, n))
            assertEquals(0, f.extra)
            for (i in 0 until n) fakeHost(f, i, if (i % 3 == 0) 'g' else if (i % 3 == 1) 'n' else 'x')
            val s = Screen()
            for (sz in listOf(40 to 80, 80 to 24, 120 to 40, 200 to 60)) {
                s.resize(sz.first, sz.second)
                f.scroll = 0
                var sc = 0
                while (true) {
                    f.scroll = sc
                    s.clear()
                    s.clipped = 0
                    val hits = Tui.Hits()
                    Fleet.draw(f, s, "", hits)
                    assertEquals(0, s.clipped)
                    val g = f.grid
                    val foot = screenLine(s, s.h - 1)
                    assertEquals(g.above() > 0, foot.contains(u8("▲")))
                    assertEquals(g.below(n) > 0, foot.contains(u8("▼")))
                    assertFalse(foot.contains("not shown"))
                    assertEquals(Act.host(g.first * g.cols), hits.at(1, 1))
                    if (g.below(n) > 0) assertTrue(hits.has(Act.nav(Tui.Nav.page_down)))
                    if (g.above() > 0) assertTrue(hits.has(Act.nav(Tui.Nav.page_up)))
                    assertEquals(foot.contains("f host view"), hits.has(Act.key('f')))
                    if (sc >= g.first && sc > 0 || !g.scrolls()) break
                    sc++
                }
                if (n == 100) assertTrue(f.grid.scrolls())
            }
        }
    }

    @Test
    fun footerCountsExtra() {
        val n = Fleet.MAX_HOSTS + 4
        val f = Fleet.Fleet((0 until n).map { Host("h", "/nonexistent") })
        assertEquals(4, f.extra)
        val s = Screen()
        s.resize(200, 60)
        s.clear()
        Fleet.draw(f, s, "", null)
        assertTrue(screenLine(s, s.h - 1).contains("+4 not shown"))
    }
}

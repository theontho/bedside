package vitals

import vitals.BtopTest.fakeApp
import vitals.BtopTest.fakePanels
import vitals.BtopTest.screenHas
import vitals.BtopTest.screenRow
import vitals.Btop.Kind
import vitals.Btop.Opts
import vitals.Btop.Rect
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNotNull
import kotlin.test.assertNull
import kotlin.test.assertTrue
import kotlin.test.fail

class TuiBtopTest {
    private fun rects(p: Btop.Plan, panels: Boolean): List<Rect> =
        if (panels) listOf(p.cpu, p.mem, p.disks, p.net, p.gpu, p.power, p.procs, p.sensors) else listOf(p.cpu, p.mem, p.disks, p.net, p.gpu, p.power)

    private fun checkTiles(p: Btop.Plan, w: Int, panels: Boolean) {
        val cover = IntArray(200 * 60)
        for (r in rects(p, panels)) {
            if (r.h == 0 || (panels && r.w == 0)) continue
            assertTrue(r.w >= 4 && r.h >= 3, "box ${r.w}x${r.h}")
            assertTrue(r.x + r.w <= w && r.y + r.h <= p.footerY)
            for (y in r.y until r.y + r.h) for (x in r.x until r.x + r.w) cover[y * 200 + x] += 1
        }
        for (y in 0 until p.footerY) for (x in 0 until w) assertEquals(1, cover[y * 200 + x], "cover at $x,$y")
    }

    @Test
    fun planBoxesTileTheScreen() {
        val sizes = arrayOf(intArrayOf(200, 55), intArrayOf(160, 50), intArrayOf(120, 40), intArrayOf(80, 30), intArrayOf(40, 60), intArrayOf(60, 40), intArrayOf(40, 24))
        for (sz in sizes) {
            for (hp in arrayOf(booleanArrayOf(true, true), booleanArrayOf(false, true), booleanArrayOf(false, false))) {
                val p = Btop.plan(sz[0], sz[1], hp[0], hp[1])
                checkTiles(p, sz[0], false)
                if (sz[0] >= 100) assertTrue(p.disks.h > 0 && (p.gpu.h > 0) == hp[0] && (p.power.h > 0) == hp[1])
            }
            for (o0 in arrayOf(Opts(hasPower = true, procs = true, sensors = true), Opts(procs = true), Opts(hasPower = true, sensors = true))) for (flip in arrayOf(false, true)) {
                val p = Btop.planWith(sz[0], sz[1], o0.copy(flip = flip))
                checkTiles(p, sz[0], true)
                val on = p.procs.h > 0 || p.sensors.h > 0
                when (p.kind) {
                    Kind.wide -> assertEquals(!flip, on)
                    Kind.medium -> assertEquals(flip, on)
                    else -> if (flip) assertFalse(on)
                }
            }
        }
        assertTrue(Btop.planWith(60, 40, Opts(hasPower = true, procs = true, sensors = true)).procs.h >= 6)
        val sp = Btop.planWith(200, 14, Opts(hasPower = true, procs = true, sensors = true))
        assertTrue(sp.procs.h > 0 && sp.sensors.h > 0)
        assertEquals(Kind.wide, Btop.plan(200, 55, true, true).kind)
        assertEquals(Kind.wide, Btop.plan(160, 50, true, true).kind)
        assertEquals(Kind.medium, Btop.plan(120, 40, true, true).kind)
        assertEquals(Kind.narrow, Btop.plan(80, 30, true, true).kind)
        val n = Btop.plan(60, 40, true, true)
        assertTrue(n.gpu.h > 0 && n.power.h > 0 && n.disks.h > 0)
    }

    @Test
    fun formatting() {
        assertEquals("1.21 MiB/s", Btop.rateStr(1.21 * 1048576, 32))
        assertEquals("512 B/s", Btop.rateStr(512.0, 32))
        assertEquals("10.0 Mbps", Btop.mbps(1.25e6, 32))
        assertEquals("up 7d 15:28", Btop.uptimeStr(7 * 86400L + 15 * 3600 + 28 * 60 + 5))
        assertEquals("up 00:05", Btop.uptimeStr(300))
        assertEquals("10.0 MiB/s", Btop.rateStr(Btop.niceRate(9.54 * 1048576), 32))
        assertEquals("1.00 KiB/s", Btop.rateStr(Btop.niceRate(0.0), 32))
        assertEquals("500 KiB/s", Btop.rateStr(Btop.niceRate(300.0 * 1024), 32))
        assertEquals("1.00 MiB/s", Btop.rateStr(Btop.niceRate(650.0 * 1024), 32))
    }

    @Test
    fun zoomSourceResamplesTheWholeWindow() {
        val src = Btop.Src.zoomOf(floatArrayOf(1f, 2f, 3f, 4f, 5f, 6f, 7f, 8f))
        assertEquals(2f, src.at(4, 0))
        assertEquals(8f, src.at(4, 3))
        assertEquals(1f, src.at(16, 0))
        assertEquals(8f, src.at(16, 15))
    }

    @Test
    fun writesStayInsideBoxesAtEverySize() {
        val cfg = Config()
        val sizes = arrayOf(
            intArrayOf(200, 55), intArrayOf(160, 50), intArrayOf(120, 40), intArrayOf(80, 30), intArrayOf(40, 60), intArrayOf(60, 40), intArrayOf(100, 24), intArrayOf(150, 24),
            intArrayOf(200, 10), intArrayOf(160, 12), intArrayOf(120, 16), intArrayOf(100, 8), intArrayOf(60, 20), intArrayOf(48, 6), intArrayOf(24, 50), intArrayOf(34, 40),
            intArrayOf(16, 30), intArrayOf(30, 12), intArrayOf(120, 4), intArrayOf(80, 3), intArrayOf(20, 2),
        )
        for (mac in arrayOf(false, true)) for (pmode in 0..2) {
            val app = fakeApp(cfg, mac)
            if (pmode > 0) fakePanels(app)
            app.panelsFlip = pmode == 2
            for (sz in sizes) {
                app.scr.resize(sz[0], sz[1])
                app.vscroll = 0
                var seenProcs = false
                var seenSensors = false
                while (true) {
                    app.scr.clear()
                    app.scr.clipped = 0
                    Btop.draw(app)
                    assertEquals(0, app.scr.clipped, "clipped writes at ${sz[0]}x${sz[1]} mac=$mac panels=$pmode scroll=${app.vscroll}")
                    val want = if (sz[0] < Btop.BARE_BELOW && sz[1] >= 6 && Btop.plan(sz[0], sz[1], false, true).kind == Kind.narrow) 0x2500 else 0x256D
                    if (sz[1] >= 6 && app.vscroll == 0) assertEquals(want, app.scr.ch[0], "corner at ${sz[0]}x${sz[1]}")
                    if (sz[1] >= 6 && sz[0] >= Btop.BARE_BELOW) assertTrue(app.scr.ch[(sz[1] - 1) * sz[0]] != ' '.code)
                    seenProcs = seenProcs || screenHas(app.scr, "sshd-session")
                    seenSensors = seenSensors || screenHas(app.scr, "cpu")
                    if (app.vscroll >= app.vmax) break
                    app.vscroll = minOf(app.vscroll + 3, app.vmax)
                }
                val p = Btop.planWith(sz[0], sz[1], app.boxOpts(true))
                if (p.procs.h >= 4 && p.procs.w >= 30 && !seenProcs) fail("no process rows at ${sz[0]}x${sz[1]} mac=$mac panels=$pmode\n" + BtopTest.dump(app.scr))
                if (p.sensors.h >= 3 && p.sensors.w >= 24) assertTrue(seenSensors)
            }
        }
    }

    @Test
    fun processBoxSortKeysScrolling() {
        val app = fakeApp(Config(), false)
        fakePanels(app)
        app.scr.resize(200, 55)
        app.scr.clear()
        Btop.draw(app)
        assertTrue(app.pv.wantProcs && app.pv.wantSensors)
        assertTrue(screenHas(app.scr, "c cpu"))
        assertTrue(screenHas(app.scr, "e energy"))
        assertFalse(screenHas(app.scr, "n net"))
        assertTrue(screenHas(app.scr, "W est"))
        assertTrue(screenHas(app.scr, "37 other users"))
        assertTrue(screenHas(app.scr, "↑↓ 1-"))
        assertTrue(app.pv.onKey('m'.code, app.info))
        assertFalse(app.pv.onKey('n'.code, app.info))
        assertEquals(Procs.Key.mem, app.pv.key)
        app.pv.scrollBy(5)
        assertEquals(5, app.pv.scroll)
        app.pv.scrollBy(-100)
        assertEquals(0, app.pv.scroll)
        app.pv.scrollBy(10_000)
        assertTrue(app.pv.scroll + app.pv.visible <= 412)
        app.scr.clear()
        app.scr.clipped = 0
        Btop.draw(app)
        assertEquals(0, app.scr.clipped)
    }

    @Test
    fun classicDoesNotAskForProcesses() {
        val app = fakeApp(Config(), true)
        fakePanels(app)
        app.style = Tui.UiStyle.classic
        app.scr.resize(200, 55)
        app.pv.wantProcs = false
        app.pv.wantSensors = false
        app.scr.clear()
        app.draw()
        assertTrue(!app.pv.wantProcs && !app.pv.wantSensors)
    }

    @Test
    fun leavingBtopStopsRequests() {
        val app = fakeApp(Config(), false)
        fakePanels(app)
        app.scr.resize(200, 55)
        app.draw()
        assertTrue(app.pv.wantProcs && app.pv.wantSensors)
        app.style = Tui.UiStyle.classic
        app.draw()
        assertTrue(!app.pv.wantProcs && !app.pv.wantSensors)
        app.style = Tui.UiStyle.btop
        app.draw()
        assertTrue(app.pv.wantProcs)
        app.showJobs = true
        app.draw()
        assertTrue(!app.pv.wantProcs && !app.pv.wantSensors)
        app.showJobs = false
        app.panelsFlip = true
        app.draw()
        assertTrue(!app.pv.wantProcs && !app.pv.wantSensors)
        app.panelsFlip = false
        app.draw()
        assertTrue(app.pv.wantProcs)
        app.scr.resize(10, 1)
        app.draw()
        assertTrue(!app.pv.wantProcs && !app.pv.wantSensors)
    }

    @Test
    fun narrowProcessBoxHeaderLinesUp() {
        val app = fakeApp(Config(), false)
        fakePanels(app)
        for (w in intArrayOf(22, 28, 30, 34, 36, 40, 60)) {
            app.scr.resize(w, 12)
            app.scr.clear()
            Panels.procBox(app, Rect(0, 0, w, 12))
            val head = screenRow(app.scr, 1)
            val row = screenRow(app.scr, 2)
            val hc = head.indexOf("Cpu%")
            val rc = row.indexOf("99.5")
            assertTrue(hc >= 0 && rc >= 0, "w=$w\n$head\n$row")
            assertEquals(hc, rc)
            val hp = head.indexOf("Program")
            val rp = row.indexOf("sshd-session")
            assertTrue(hp >= 0 && rp >= 0)
            assertEquals(hp, rp)
        }
    }

    @Test
    fun boxesDoNotMoveWhenValuesChange() {
        val app = fakeApp(Config(), false)
        app.scr.resize(160, 50)
        val first = BooleanArray(160 * 50)
        for (fr in 0 until 12) {
            val v = app.dir.vals
            for (i in v.indices) v[i] = if ((i + fr) % 5 == 0) MISSING else (5 + (i * 13 + fr * 29) % 95).toLong()
            app.scr.clear()
            app.scr.clipped = 0
            Btop.draw(app)
            assertEquals(0, app.scr.clipped)
            for (i in 0 until 160 * 50) {
                val c = app.scr.ch[i]
                val corner = c == 0x256D || c == 0x256F
                if (fr == 0) first[i] = corner else assertEquals(first[i], corner)
            }
        }
    }

    @Test
    fun stackedGraphColoursByMajority() {
        val s = Screen()
        s.resize(4, 2)
        s.clear()
        val a = Btop.Src.zoomOf(FloatArray(8) { 10f })
        val b = Btop.Src.zoomOf(FloatArray(8) { 40f })
        val c = Btop.Src.zoomOf(FloatArray(8) { 50f })
        val inks = arrayOf(Ink.rgb(1, 0, 0), Ink.rgb(2, 0, 0), Ink.rgb(3, 0, 0))
        Btop.stackedGraph(Btop.Reg(s, Rect(0, 0, 4, 2)), arrayOf(a, b, c), inks, 100.0)
        assertEquals(0, s.clipped)
        assertEquals(inks[1], Style(s.st[4]).fg)
        assertEquals(inks[2], Style(s.st[0]).fg)
        assertEquals(Graph.cell(4, 4, Graph.Dir.up), s.ch[0])
    }

    @Test
    fun loadingBeforeData() {
        val app = fakeApp(Config(), false)
        app.scr.resize(120, 40)
        app.haveData = false
        for (sty in arrayOf(Tui.UiStyle.btop, Tui.UiStyle.classic)) for (jobs in arrayOf(false, true)) for (conning in arrayOf(true, false)) {
            app.style = sty
            app.showJobs = jobs
            app.connecting = conning
            app.conn = if (conning) null else TuiAppTest.deadConn()
            app.jobs.have = false
            app.connectNs = Os.monoNs()
            app.scr.clear()
            app.scr.clipped = 0
            app.draw()
            app.conn = null
            assertEquals(0, app.scr.clipped)
            assertTrue(screenHas(app.scr, if (conning) "connecting to local" else "loading…"), "style=$sty jobs=$jobs conning=$conning\n" + BtopTest.dump(app.scr))
            assertFalse(screenHas(app.scr, "no agent-coord jobs running"))
            assertFalse(screenHas(app.scr, "n/a"))
        }
        app.conn = TuiAppTest.deadConn()
        app.connecting = false
        app.showJobs = false
        app.connectNs = Os.monoNs() - 11_000_000_000L
        app.scr.clear()
        app.draw()
        app.conn = null
        assertTrue(screenHas(app.scr, "still waiting for data from local"))
    }

    @Test
    fun privacy2ShowsTailnetAsVpn() {
        val app = fakeApp(Config(), false)
        try {
            val names = app.dir.names.toMutableList()
            names.add("n.tailscale0.rx")
            names.add("n.tailscale0.tx")
            BtopTest.setDir(app, names)
            app.info.set(app.info.text + "if.tailscale0=tailscale\n")
            for (sty in arrayOf(Tui.UiStyle.btop, Tui.UiStyle.classic)) {
                app.style = sty
                app.scr.resize(200, 55)
                for (lvl in 0..2) {
                    Tui.privacy = lvl
                    app.scr.clear()
                    app.draw()
                    assertEquals(lvl < 2, screenHas(app.scr, "tailscale"), "style=$sty lvl=$lvl")
                    assertEquals(lvl >= 2, screenHas(app.scr, "vpn ▼"), "style=$sty lvl=$lvl")
                }
            }
        } finally {
            Tui.privacy = 0
        }
    }

    @Test
    fun privacyModesHideNamesThenHardware() {
        val app = fakeApp(Config(), false)
        fakePanels(app)
        try {
            for (sty in arrayOf(Tui.UiStyle.btop, Tui.UiStyle.classic)) {
                app.style = sty
                for (sz in arrayOf(intArrayOf(200, 55), intArrayOf(120, 40), intArrayOf(60, 40), intArrayOf(160, 12))) {
                    app.scr.resize(sz[0], sz[1])
                    for (lvl in 0..2) {
                        Tui.privacy = lvl
                        app.scr.clear()
                        app.draw()
                        val ctx = "style=$sty ${sz[0]}x${sz[1]} lvl=$lvl"
                        if (lvl == 0 && sty == Tui.UiStyle.btop && sz[0] == 200) {
                            assertTrue(screenHas(app.scr, "gpu-box"), ctx)
                            assertTrue(screenHas(app.scr, "Ryzen"), ctx)
                            assertTrue(screenHas(app.scr, "secretus"), ctx)
                            assertTrue(screenHas(app.scr, "--token"), ctx)
                        }
                        if (lvl >= 1) {
                            for (n in arrayOf("gpu-box", "192.168", "secretus", "--token")) assertFalse(screenHas(app.scr, n), "$ctx $n")
                        }
                        if (lvl >= 2) {
                            for (n in arrayOf("sshd", "Ryzen", "RTX", "models", "nvme")) assertFalse(screenHas(app.scr, n), "$ctx $n")
                        }
                    }
                }
            }
        } finally {
            Tui.privacy = 0
        }
    }

    @Test
    fun tallPlanOnlyWhenBoxesDoNotFit() {
        assertNull(Btop.tallPlan(60, 100, Opts(hasPower = true)))
        assertNotNull(Btop.tallPlan(30, 20, Opts(hasPower = true)))
    }
}

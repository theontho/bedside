package vitals

import vitals.BtopTest.fakeApp
import vitals.BtopTest.fakePanels
import vitals.Tui.Mode
import vitals.Tui.UiStyle
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNotNull
import kotlin.test.assertNull
import kotlin.test.assertTrue

// tui.zig's App-level tests that use btop.fakeApp (the fleet click test is
// left to the fleet port).
class TuiAppTest {
    companion object {
        /** An open connection that nothing answers (Zig's `.fd = -1`). */
        fun deadConn(): Proto.Conn = Proto.Conn(object : Sock {
            override fun read(b: ByteArray, off: Int, len: Int) = FAIL
            override fun write(b: ByteArray, off: Int, len: Int) = FAIL
            override fun setNonblocking(on: Boolean) {}
            override val connecting = false
            override fun finishConnect() = true
            override fun setTimeouts(ms: Int) {}
            override fun close() {}
            override val isClosed = false
        })
    }

    private fun esc(s: String) = s.replace("^", "\u001b")

    @Test
    fun f1F2AndModifiedArrowsAreNotTheirBytes() {
        val app = fakeApp(Config(), false)
        app.hosts.add(Host("two", "/nonexistent-2"))
        app.hosts.add(Host("five", "/nonexistent-5"))
        val priv0 = Tui.privacy
        try {
            for (seq in arrayOf("^OP", "^OQ", "^OS", "^[1;2C", "^[1;5C", "^[15~", "^[2~", "^[1;2D")) {
                app.onKeys(esc(seq))
                assertEquals(priv0, Tui.privacy, seq)
                assertFalse(Keys.quitFlag, seq)
                assertEquals(0, app.hostI, seq)
                assertEquals(Mode.live, app.mode, seq)
                assertFalse(app.netSync, seq)
            }
            app.onKeys(esc("^[1;"))
            app.onKeys("2Q")
            assertFalse(Keys.quitFlag)
            assertEquals(priv0, Tui.privacy)
            app.onKeys(esc("^[D"))
            assertEquals(Mode.h1, app.mode)
            app.mode = Mode.live
            app.onKeys(esc("^OD"))
            assertEquals(Mode.h1, app.mode)
            app.onKeys("q")
            assertTrue(Keys.quitFlag)
        } finally {
            Tui.privacy = priv0
            Keys.quitFlag = false
        }
    }

    @Test
    fun longStatusIsCutWithEllipsis() {
        val app = fakeApp(Config(), false)
        val addr = "/private/var/folders/xy/" + "d".repeat(120) + "/T/vitals-parity/host-unknown/vitals.sock"
        app.setStatus("cannot connect to nope ($addr); retrying in 1s (r now)")
        val msg = app.statusMsg
        assertTrue(msg.startsWith("cannot connect to nope (/private"))
        assertTrue(msg.endsWith("retrying in 1s (r now)"))
        app.setStatus("cannot connect to " + u8("€".repeat(300)))
        val m2 = app.statusMsg
        assertTrue(m2.length <= Tui.STATUS_MAX && m2.length > Tui.STATUS_MAX - 6)
        assertTrue(m2.endsWith(u8("€…")))
        assertEquals(m2, u8(m2.utf8Decode()))
    }

    @Test
    fun afterReconnectStatusSaysSoUntilData() {
        val app = fakeApp(Config(), false)
        val path = "${tempDir()}/vitals-test-stall-kt-${Os.getpid()}.sock"
        Os.unlink(path)
        val l = Net.listenUnix(path, 4)
        try {
            app.hosts[0] = Host("local", path)
            app.loaded = 0
            app.haveData = true
            app.connLost("went silent")
            app.connectHost()
            assertNotNull(app.conn)
            assertTrue(app.statusMsg.contains("waiting for data"), app.statusMsg)
            val lb = ByteArray(10)
            val t = 1_800_000_000L
            for (i in 0 until 8) lb[i] = (t ushr (8 * i)).toByte()
            app.onLive(lb)
            assertEquals(0, app.statusLen)
            app.setStatus("x")
            app.loaded = 1
            app.connectHost()
            assertEquals(0, app.statusLen)
        } finally {
            app.conn?.close()
            app.conn = null
            l.close()
            Os.unlink(path)
        }
    }

    @Test
    fun scrollingBackStopsAtLongestRetention() {
        val cfg = Config()
        val app = fakeApp(cfg, false)
        app.mode = Mode.mo1
        repeat(1000) { app.scroll(1) }
        assertEquals(cfg.tiers.m15.retention, app.offset)
        app.scroll(-1)
        assertTrue(app.offset < cfg.tiers.m15.retention)
        repeat(1000) { app.scroll(-1) }
        assertEquals(0L, app.offset)
    }

    @Test
    fun mouseReportsParse() {
        val p = Keys.parseKey(esc("^[<0;12;5Mq"))
        assertEquals(10, p.len)
        assertEquals(Mouse(MouseEv.press, 0, 11, 4), p.mouse)
        assertEquals(Mouse(MouseEv.release, 0, 11, 4), Keys.parseKey(esc("^[<0;12;5m")).mouse)
        assertEquals(MouseEv.wheel_up, Keys.parseKey(esc("^[<64;1;1M")).mouse!!.ev)
        assertEquals(MouseEv.wheel_down, Keys.parseKey(esc("^[<65;1;1M")).mouse!!.ev)
        assertEquals(MouseEv.wheel_down, Keys.parseKey(esc("^[<69;1;1M")).mouse!!.ev)
        assertEquals(Mouse(MouseEv.drag, 0, 2, 7), Keys.parseKey(esc("^[<32;3;8M")).mouse)
        assertEquals(MouseEv.release, Keys.parseKey(esc("^[<2;3;8m")).mouse!!.ev)
        assertEquals(Mouse(MouseEv.press, 0, 299, 249), Keys.parseKey(esc("^[<0;300;250M")).mouse)
        for (b in arrayOf("^[<0;1M", "^[<0;1;2;3M", "^[<;1;1M", "^[<99999999999;1;1M")) {
            val r = Keys.parseKey(esc(b))
            assertEquals(KeyKind.ignored, r.kind, b)
            assertEquals(b.length, r.len)
        }
        assertEquals(KeyKind.incomplete, Keys.parseKey(esc("^[<0;12")).kind)
        val x = Keys.parseKey(esc("^[M") + bs(byteArrayOf(32, 42, 37)) + "z")
        assertEquals(6, x.len)
        assertEquals(Mouse(MouseEv.press, 0, 9, 4), x.mouse)
        assertEquals(MouseEv.release, Keys.parseKey(esc("^[M") + bs(byteArrayOf(35, 33, 33))).mouse!!.ev)
        assertEquals(MouseEv.wheel_down, Keys.parseKey(esc("^[M") + bs(byteArrayOf(97, 33, 33))).mouse!!.ev)
        assertEquals(KeyKind.incomplete, Keys.parseKey(esc("^[M") + bs(byteArrayOf(32))).kind)
        assertEquals(KeyKind.incomplete, Keys.parseKey(esc("^[M")).kind)
    }

    @Test
    fun mouseReportsNeverActAsKeys() {
        val app = fakeApp(Config(), false)
        app.hosts.add(Host("two", "/nonexistent-2"))
        val priv0 = Tui.privacy
        try {
            app.scr.resize(120, 40)
            app.draw()
            val rep = esc("^[<65;21;13M")
            for (cut in 1 until rep.length) {
                app.onKeys(rep.substring(0, cut))
                app.onKeys(rep.substring(cut))
                assertEquals(0, app.keyPend.length)
            }
            val leg = esc("^[M") + "q2p"
            for (cut in 1 until leg.length) {
                app.onKeys(leg.substring(0, cut))
                app.onKeys(leg.substring(cut))
            }
            val burst = StringBuilder()
            while (burst.length + rep.length <= READ_MAX) burst.append(rep)
            while (burst.length < READ_MAX) burst.append('x')
            burst.set(READ_MAX - 1, '\u001b')
            app.onKeys(burst.toString())
            assertEquals(1, app.keyPend.length)
            app.onKeys(rep.substring(1))
            assertEquals(0, app.keyPend.length)
            assertFalse(Keys.quitFlag)
            assertEquals(priv0, Tui.privacy)
            assertEquals(0, app.hostI)
            app.onKeys("\u001b")
            assertEquals(1, app.keyPend.length)
            app.keyPendNs = usatSub(app.keyPendNs, 2 * ESC_JOIN_NS)
            app.onKeys("p")
            assertEquals((priv0 + 1) % 3, Tui.privacy)
        } finally {
            Tui.privacy = priv0
            Keys.quitFlag = false
        }
    }

    private fun click(app: App, x: Int, y: Int): Boolean {
        var changed = app.onKeys(esc("^[<0;${x + 1};${y + 1}M"))
        changed = app.onKeys(esc("^[<0;${x + 1};${y + 1}m")) || changed
        app.draw()
        return changed
    }

    private fun hitOf(app: App, a: Int): Tui.Hit? {
        for (i in 0 until app.hits.n) if (app.hits.items[i].act == a) return app.hits.items[i]
        return null
    }

    @Test
    fun clicksSortTagsFooterKeys() {
        val app = fakeApp(Config(), true)
        fakePanels(app)
        val priv0 = Tui.privacy
        try {
            app.scr.resize(200, 55)
            app.draw()
            val m = assertNotNull(hitOf(app, Act.key('m')), "no sort tag")
            assertTrue(m.y < app.scr.h - 1)
            assertTrue(click(app, m.x + 1, m.y))
            assertEquals(Procs.Key.mem, app.pv.key)
            val ph = assertNotNull(hitOf(app, Act.key('p')), "no privacy hint")
            val phx = ph.x
            val phy = ph.y
            assertEquals(app.scr.h - 1, phy)
            assertTrue(click(app, phx, phy))
            assertEquals((priv0 + 1) % 3, Tui.privacy)
            val bh = assertNotNull(hitOf(app, Act.key('b')), "no style hint")
            val bx = bh.x
            val by = bh.y
            app.onKeys(esc("^[<0;1;1M"))
            app.onKeys(esc("^[<0;${bx + 1};${by + 1}M^[<32;${bx + 1};${by}M^[<0;${bx + 1};${by + 1}m"))
            assertEquals(UiStyle.btop, app.style)
            app.onKeys(esc("^[<0;${bx + 1};${by + 1}M^[<0;${phx + 1};${phy + 1}m"))
            assertEquals(UiStyle.btop, app.style)
            assertTrue(click(app, bx, by))
            assertEquals(UiStyle.classic, app.style)
            assertFalse(click(app, 0, app.scr.h - 1))
            assertFalse(Keys.quitFlag)
            assertFalse(click(app, app.scr.w / 2, app.scr.h / 2))
            val bh2 = assertNotNull(hitOf(app, Act.key('b')), "no style hint")
            app.onKeys(esc("^[<2;${bh2.x + 1};${bh2.y + 1}M^[<2;${bh2.x + 1};${bh2.y + 1}m"))
            assertEquals(UiStyle.classic, app.style)
        } finally {
            Tui.privacy = priv0
            Keys.quitFlag = false
        }
    }

    @Test
    fun narrowShortHostViewScrollsThePage() {
        val app = fakeApp(Config(), true)
        fakePanels(app)
        for (sz in arrayOf(intArrayOf(40, 80), intArrayOf(50, 100), intArrayOf(200, 55), intArrayOf(120, 40), intArrayOf(100, 30))) {
            app.scr.resize(sz[0], sz[1])
            app.draw()
            assertEquals(0, app.vmax, "${sz[0]}x${sz[1]}")
            assertFalse(app.onKeys(esc("^[H")))
            assertFalse(app.onKeys(esc("^[1;2B")))
        }
        app.scr.resize(60, 40)
        app.vscroll = 0
        app.draw()
        assertTrue(app.vmax > 0)
        assertEquals(39, app.vpage)
        val foot = BtopTest.line(app.scr, 39)
        assertTrue(foot.contains(u8("▼")) && !foot.contains(u8("▲")), foot.utf8Decode())
        assertTrue(app.onKeys(esc("^[<65;5;3M")))
        assertEquals(3, app.vscroll)
        assertTrue(app.onKeys(esc("^[<64;5;3M")))
        assertEquals(0, app.vscroll)
        assertFalse(app.onKeys(esc("^[<64;5;3M")))
        app.onKeys(esc("^[F"))
        assertEquals(app.vmax, app.vscroll)
        app.draw()
        val foot2 = BtopTest.line(app.scr, 39)
        assertTrue(foot2.contains(u8("▲")) && !foot2.contains(u8("▼")), foot2.utf8Decode())
        app.onKeys(esc("^[H"))
        assertEquals(0, app.vscroll)
        app.onKeys(esc("^[1;2B"))
        assertEquals(1, app.vscroll)
        app.onKeys(esc("^[6;2~"))
        assertEquals(minOf(1 + 38, app.vmax), app.vscroll)
        app.onKeys(esc("^[H"))
        app.draw()
        assertFalse(app.procsOnScreen)
        app.onKeys(esc("^[B"))
        assertEquals(1, app.vscroll)
        assertEquals(0, app.pv.scroll)
        app.onKeys(esc("^[F"))
        app.draw()
        assertTrue(app.procsOnScreen)
        val pr = assertNotNull(hitOf(app, Act.PROCS))
        assertTrue(app.onKeys(esc("^[<65;${pr.x + 3};${pr.y + 2}M")))
        assertEquals(3, app.pv.scroll)
        assertEquals(app.vmax, app.vscroll)
        app.onKeys(esc("^[B"))
        assertEquals(4, app.pv.scroll)
        app.onKeys(esc("^[A^[A^[A^[A"))
        assertEquals(0, app.pv.scroll)
        assertEquals(app.vmax, app.vscroll)
        app.onKeys(esc("^[A"))
        assertEquals(app.vmax - 1, app.vscroll)
        app.onKeys(esc("^[H"))
        app.draw()
        assertNull(hitOf(app, Act.key('m')))
    }
}

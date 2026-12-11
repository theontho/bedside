package vitals

import kotlin.test.Test
import kotlin.test.assertContentEquals
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

class TuiTest {
    @Test
    fun ucutCutsOnCodepoints() {
        assertEquals("ab", Tui.ucut("abc", 2))
        assertEquals(u8("€€"), Tui.ucut(u8("€€€"), 2))
        assertEquals(u8("€"), Tui.ucut(u8("€"), 9))
        assertEquals("a", Tui.ucut("aâ\u0082", 3))
    }

    @Test
    fun zoomModeRejectsLevelsPastTheLast() {
        assertEquals(Tui.Mode.mo1, Tui.zoomMode(4))
        assertEquals(Tui.Mode.live, Tui.zoomMode(0))
        assertNull(Tui.zoomMode(5))
        assertNull(Tui.zoomMode(255))
    }

    @Test
    fun parseDumpSize() {
        assertContentEquals(intArrayOf(120, 40), Tui.parseDumpSize("120x40"))
        assertContentEquals(intArrayOf(0, 0), Tui.parseDumpSize("0x0"))
        for (b in listOf("x", "99999x1", "80", "80x", "x24", "-1x5", "80x24x", "1x1001")) assertNull(Tui.parseDumpSize(b))
    }

    @Test
    fun layoutStaysPut() {
        var frame = 0
        val measure = { gh: Int, out: IntArray ->
            val src = if (frame % 2 == 0) intArrayOf(10, 10, 5, 5) else intArrayOf(10, 9, 5, 5)
            for (i in src.indices) out[i] = src[i] + gh
            src.size
        }
        val l = Tui.Layout()
        val h = IntArray(16)
        val key = Tui.LayoutKey(w = 160, h = 50, np = 4)
        l.plan(key, 50, 2, measure, h)
        val side0 = l.side.copyOf(4)
        val gh0 = l.gh
        frame = 1
        val fresh = Tui.Layout()
        fresh.plan(key, 50, 2, measure, h)
        assertFalse(side0.contentEquals(fresh.side.copyOf(4)))
        for (i in 0 until 20) {
            frame = i
            l.plan(key, 50, 2, measure, h)
            assertContentEquals(side0, l.side.copyOf(4))
            assertEquals(gh0, l.gh)
        }
        l.plan(key, 2 + 15 + 2 * gh0 - 2, 2, measure, h)
        assertContentEquals(side0, l.side.copyOf(4))
        assertTrue(l.gh < gh0)
        l.plan(Tui.LayoutKey(w = 100, h = 50, np = 4), 50, 2, measure, h)
        assertEquals(100, l.key.w)
    }

    private fun row(s: Screen, y: Int): String {
        val sb = StringBuilder()
        for (x in 0 until s.w) sb.append(cpStr(s.ch[y * s.w + x]))
        return sb.toString()
    }

    @Test
    fun hintLine() {
        val s = Screen()
        s.resize(30, 1)
        s.clear()
        val hits = Tui.Hits()
        val segs = listOf(Tui.Hint("q quits"), Tui.Hint("b classic", Act.key('b')), Tui.Hint("p privacy", Act.key('p')), Tui.Hint(u8("▼ 5 more"), Act.nav(Tui.Nav.page_down)))
        Tui.hintLine(s, 0, 30, segs, 3, hits)
        val line = row(s, 0)
        assertTrue(line.endsWith(u8("▼ 5 more")))
        assertTrue(line.startsWith(u8("q quits · b classic   ▼")))
        assertFalse(hits.has(Act.key('p')))
        assertEquals(Act.key('b'), hits.at(10, 0))
        assertEquals(Act.nav(Tui.Nav.page_down), hits.at(29, 0))
        assertEquals(Act.NONE, hits.at(0, 0))
        val h2 = Tui.Hits()
        h2.dy = 10
        h2.clipH = 5
        assertTrue(h2.add(0, 8, 10, 4, Act.PROCS))
        assertFalse(h2.add(0, 20, 10, 4, Act.key('c')))
        assertEquals(1, h2.n)
        assertEquals(Act.PROCS, h2.at(3, 1))
        assertEquals(Act.NONE, h2.at(3, 2))
    }

    @Test
    fun escapeSequencesParsedWhole() {
        assertEquals('Q'.code, Keys.parseKey("\u001bOQ").final)
        assertEquals(3, Keys.parseKey("\u001bOQq").len)
        val sr = Keys.parseKey("\u001b[1;2Cx")
        assertEquals(6, sr.len)
        assertEquals("1;2", sr.params)
        assertEquals('C'.code, sr.final)
        assertEquals(5, Keys.parseKey("\u001b[15~").len)
        assertEquals(KeyKind.incomplete, Keys.parseKey("\u001b[1;").kind)
        assertEquals(KeyKind.incomplete, Keys.parseKey("\u001bO").kind)
        assertEquals(2, Keys.parseKey("\u001bq").len)
        assertEquals(1, Keys.parseKey("\u001b\u001b[C").len)
        assertEquals('q'.code, Keys.parseKey("q").byte)
    }

    @Test
    fun mouseReports() {
        val p = Keys.parseKey("\u001b[<0;12;5Mq")
        assertEquals(10, p.len)
        assertEquals(Mouse(MouseEv.press, 0, 11, 4), p.mouse)
        assertEquals(Mouse(MouseEv.release, 0, 11, 4), Keys.parseKey("\u001b[<0;12;5m").mouse)
        assertEquals(MouseEv.wheel_up, Keys.parseKey("\u001b[<64;1;1M").mouse!!.ev)
        assertEquals(MouseEv.wheel_down, Keys.parseKey("\u001b[<65;1;1M").mouse!!.ev)
        assertEquals(MouseEv.wheel_down, Keys.parseKey("\u001b[<69;1;1M").mouse!!.ev)
        assertEquals(Mouse(MouseEv.drag, 0, 2, 7), Keys.parseKey("\u001b[<32;3;8M").mouse)
        assertEquals(MouseEv.release, Keys.parseKey("\u001b[<2;3;8m").mouse!!.ev)
        assertEquals(Mouse(MouseEv.press, 0, 299, 249), Keys.parseKey("\u001b[<0;300;250M").mouse)
        for (b in listOf("\u001b[<0;1M", "\u001b[<0;1;2;3M", "\u001b[<;1;1M", "\u001b[<99999999999;1;1M")) {
            val r = Keys.parseKey(b)
            assertEquals(KeyKind.ignored, r.kind)
            assertEquals(b.length, r.len)
        }
        assertEquals(KeyKind.incomplete, Keys.parseKey("\u001b[<0;12").kind)
        val x = Keys.parseKey("\u001b[M" + 32.toChar() + (32 + 10).toChar() + (32 + 5).toChar() + "z")
        assertEquals(6, x.len)
        assertEquals(Mouse(MouseEv.press, 0, 9, 4), x.mouse)
        assertEquals(MouseEv.release, Keys.parseKey("\u001b[M" + 35.toChar() + 33.toChar() + 33.toChar()).mouse!!.ev)
        assertEquals(MouseEv.wheel_down, Keys.parseKey("\u001b[M" + 97.toChar() + 33.toChar() + 33.toChar()).mouse!!.ev)
        assertEquals(KeyKind.incomplete, Keys.parseKey("\u001b[M" + 32.toChar()).kind)
        assertEquals(KeyKind.incomplete, Keys.parseKey("\u001b[M").kind)
    }

    @Test
    fun humanAndWatts() {
        assertEquals("660B", Tui.human(660.0, ""))
        assertEquals("7.1G", Tui.human(7.1 * 1024 * 1024 * 1024, ""))
        assertEquals("512M/s", Tui.human(512.0 * 1024 * 1024, "/s"))
        assertEquals("3.5W", Tui.wattsStr(3.5))
        assertEquals("12W", Tui.wattsStr(12.4))
        assertEquals("?", Tui.human(1e300, ""))
    }
}

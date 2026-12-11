package vitals

import vitals.BtopTest.fakeApp
import vitals.Tui.Mode
import vitals.Tui.UiStyle
import kotlin.random.Random
import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertTrue

// tui_hostile_test.zig: the TUI against a hostile or broken daemon (and
// tui.zig's fleet-click test, which needs the fleet).
class TuiHostileTest {
    private class Frame(val ty: Char, val p: ByteArray)

    private fun dirFrame(names: List<String>): ByteArray {
        val b = Buf()
        b.u32(1)
        b.u16(names.size)
        for (n in names) {
            Proto.str16(b, n)
            b.u32(1)
        }
        return b.items()
    }

    private fun liveFrame(t: Long, vals: IntArray): ByteArray {
        val b = Buf()
        b.i64(t)
        b.u16(vals.size)
        for (v in vals) b.i32(v)
        return b.items()
    }

    private fun resultFrame(names: List<String>, start: Long, nb: Int, step: Long, v: Long): ByteArray {
        val series = Array(names.size) { SeriesResult(names[it], 1, nb) }
        for (s in series) for (i in 0 until nb) s.addRaw(i, v)
        val res = QResult(start, step, nb, series, "raw")
        val fb = Buf()
        Proto.encodeResult(fb, res)
        return fb.items().copyOfRange(5, fb.len)
    }

    /** Deliver frames through the client's own path (Conn buffer -> drainFrames). */
    private fun feed(app: App, frames: List<Frame>) {
        val cn = app.conn!!
        val b = Buf()
        for (f in frames) {
            b.u32((f.p.size + 1).toLong())
            b.byte(f.ty.code)
            b.bytes(f.p)
        }
        if (cn.inb.size < b.len) cn.inb = ByteArray(b.len)
        b.a.copyInto(cn.inb, 0, 0, b.len)
        cn.inLen = b.len
        cn.start = 0
        app.drainFrames()
        cn.inLen = 0
        cn.start = 0
    }

    private fun drawAll(app: App, sizes: List<IntArray>) {
        for (sz in sizes) {
            app.scr.resize(sz[0], sz[1])
            for (sty in listOf(UiStyle.btop, UiStyle.classic)) for (jobs in listOf(false, true)) for (m in listOf(Mode.live, Mode.h1, Mode.mo1)) {
                app.style = sty
                app.showJobs = jobs
                app.mode = m
                app.scr.clear()
                app.draw()
            }
        }
        app.mode = Mode.live
    }

    private val hostileNames = listOf(
        "cpu", "mem.used", "mem.total", "n.rx", "n.tx", "n.rxtot", "n.txtot", "d.u", "d.r", "d.w",
        "fs.size", "fs.used", "fs..size", "g0.thr", "g0.u", "g0.pw", "g0.t", "c.", "c.0", "c.99999999999",
        "", "n.", "d.", "p.sys", "p.cpu", "load1", "swap.total", "swap.used", "t.cpu", "Ã",
        "cpu.mhz", "n.eÃ©.rx", "d.â\u0082.u", "fs.Ã.size", "a0.u", "m0.u", "mem.avail",
    )

    private val hostileInfo =
        "host=h" + u8("é".repeat(22)) + "\n" +
            "os=linux\njobs=1\ninterval=1e300\nboot=-1e300\ncores=12\ncores.e=99\ngpu.=x\ngpu.g0=" + u8("€".repeat(24)) + "\n" +
            "cpu=" + u8("€".repeat(23)) + "\n" +
            "if.=ether\nif.e" + u8("é") + "=ether\nfs.size.dev=d\nfs..dev=,,\nnote.rapl=x\n"

    private val hostileJobs = """{"live":[{"label":"a","lease":"L","wall":1e300,"res_cores":-5,"spark":[-1,-1e30,1e30,0,5,-0.5],"now":{"cpu":-1e300,"mem":1e300,"vram":-1,"sm":1e300,"w":-1e300}},
 {"label":"b","wall":-1e300,"res_cores":1e-300,"spark":[1e300,-1e300]}],
 "done":[{"label":"c","end":1e300,"wall":1e300},{"label":"d","end":-1e300},{"end":9.3e18},{"end":-9.3e18},{"end":1e999}]}"""

    @Test
    fun survivesHostileFrames() {
        val app = fakeApp(Config(), false)
        app.conn = TuiAppTest.deadConn()
        val bd = dirFrame(hostileNames)
        val vals = IntArray(hostileNames.size) {
            when (it % 4) { 0 -> Int.MAX_VALUE; 1 -> Int.MIN_VALUE + 1; 2 -> -1; else -> 0 }
        }
        feed(app, listOf(
            Frame('I', hostileInfo.toBytes()), Frame('D', bd),
            Frame('L', liveFrame(Long.MAX_VALUE, vals)), Frame('J', hostileJobs.toBytes()),
        ))
        val sizes = listOf(intArrayOf(200, 55), intArrayOf(120, 40), intArrayOf(80, 24), intArrayOf(40, 12))
        drawAll(app, sizes)
        feed(app, listOf(Frame('L', liveFrame(Long.MIN_VALUE, vals))))
        for (st in longArrayOf(Long.MAX_VALUE - 100, Long.MIN_VALUE, -(1L shl 61), 1L shl 61, 0)) for (step in longArrayOf(1, 0xffffffffL)) {
            feed(app, listOf(Frame('R', resultFrame(hostileNames, st, 8, step, Int.MAX_VALUE.toLong()))))
            drawAll(app, sizes.subList(1, 3))
        }
        for (cut in 1 until bd.size) {
            feed(app, listOf(Frame('D', bd.copyOf(cut))))
            for (n in app.dir.names) assertTrue(n.length >= 0)
        }
        drawAll(app, sizes.subList(2, 3))
    }

    @Test
    fun survivesTruncatedAndMutatedFrames() {
        val app = fakeApp(Config(), false)
        app.conn = TuiAppTest.deadConn()
        val bd = dirFrame(app.dir.names.toList())
        val bd2 = dirFrame(hostileNames)
        val bl = liveFrame(1_800_000_000, IntArray(app.dir.vals.size) { app.dir.vals[it].toInt() })
        val br = resultFrame(app.dir.names.toList().subList(0, 12), 1_800_000_000, 16, 60, 50)
        val info = "host=gpu-box\nos=linux\njobs=1\ncpu=Ryzen\ncores=12\ncores.e=2\nboot=1700000000\ninterval=1\ngpu.g0=RTX\nif.eno1=ether\n"
        val jobs = """{"live":[{"label":"a","lease":"L","wall":100,"res_cores":4,"spark":[1,2,3],"now":{"cpu":2,"mem":100,"w":50}}],"done":[{"label":"c","end":1800000000,"wall":60}]}"""
        val base = listOf(
            Frame('D', bd), Frame('D', bd2), Frame('L', bl), Frame('R', br), Frame('I', info.toBytes()),
            Frame('I', hostileInfo.toBytes()), Frame('J', jobs.toBytes()), Frame('J', hostileJobs.toBytes()),
        )
        val rnd = Random(0x5eed)
        val sizes = listOf(intArrayOf(160, 50), intArrayOf(100, 30), intArrayOf(60, 20), intArrayOf(30, 10))
        val modes = listOf(Mode.live, Mode.h1, Mode.d1)
        val ext = longArrayOf(0, -1, Long.MIN_VALUE, Long.MAX_VALUE, 0x80000000L, 0x7fffffffL, 0xffffL)
        for (it in 0 until 2500) {
            val f = base[rnd.nextInt(base.size)]
            var s = f.p.copyOf()
            when (rnd.nextInt(4)) {
                0 -> s = s.copyOf(rnd.nextInt(s.size + 1))
                1 -> for (k in 0 until 1 + rnd.nextInt(8)) {
                    if (s.isEmpty()) break
                    val i = rnd.nextInt(s.size)
                    s[i] = (s[i].toInt() xor (1 shl rnd.nextInt(8))).toByte()
                }
                2 -> if (s.size >= 8) {
                    val at = rnd.nextInt(s.size - 7)
                    val v = ext[rnd.nextInt(ext.size)]
                    for (k in 0 until 8) s[at + k] = (v shr (8 * k)).toByte()
                }
                else -> for (k in 0 until 1 + rnd.nextInt(4)) {
                    if (s.isEmpty()) break
                    s[rnd.nextInt(s.size)] = rnd.nextInt(256).toByte()
                }
            }
            feed(app, listOf(Frame(f.ty, s)))
            if (it % 5 == 0) {
                val sz = sizes[rnd.nextInt(sizes.size)]
                app.scr.resize(sz[0], sz[1])
                app.style = if (rnd.nextBoolean()) UiStyle.btop else UiStyle.classic
                app.showJobs = rnd.nextInt(4) == 0
                app.mode = modes[rnd.nextInt(modes.size)]
                app.scr.clear()
                app.draw()
            }
        }
        app.mode = Mode.live
    }

    private fun click(app: App, x: Int, y: Int): Boolean {
        var changed = app.onKeys("\u001b[<0;${x + 1};${y + 1}M")
        changed = app.onKeys("\u001b[<0;${x + 1};${y + 1}m") || changed
        app.draw()
        return changed
    }

    private fun hitOf(app: App, a: Int): Tui.Hit? {
        for (i in 0 until app.hits.n) if (app.hits.items[i].act == a) return app.hits.items[i]
        return null
    }

    @Test
    fun fleetClickOpensHostWheelAndKeysScrollByRows() {
        val app = fakeApp(Config(), false)
        for (i in 1 until 30) app.hosts.add(Host("h$i", "/nonexistent-h"))
        val f = Fleet.Fleet(app.hosts)
        app.fleet = f
        try {
            app.showFleet = true
            app.scr.resize(80, 24)
            app.draw()
            assertTrue(f.grid.scrolls())
            assertEquals(0, f.scroll)
            app.onKeys("\u001b[<65;10;10M")
            assertEquals(1, f.scroll)
            app.onKeys("\u001b[B")
            assertEquals(2, f.scroll)
            app.onKeys("\u001b[6~")
            assertEquals(2 + f.grid.vis - 1, f.scroll)
            app.onKeys("\u001b[F")
            assertEquals(f.grid.maxFirst(), f.scroll)
            assertTrue(!app.onKeys("\u001b[<65;10;10M"))
            app.onKeys("\u001b[H")
            assertEquals(0, f.scroll)
            val rh = f.grid.rowH(0)
            app.onKeys("\u001b[<0;5;${rh + 2}M\u001b[<32;5;2M\u001b[<0;5;2m")
            assertEquals(1, f.scroll)
            assertTrue(app.showFleet)
            app.draw()
            val more = hitOf(app, Act.nav(Tui.Nav.page_down))!!
            assertTrue(click(app, more.x, more.y))
            assertEquals(1 + f.grid.vis - 1, f.scroll)
            app.onKeys("\u001b[F")
            app.draw()
            val last = app.hosts.size - 1
            val card = hitOf(app, Act.host(last))!!
            assertTrue(click(app, card.x + 2, card.y + 1))
            assertTrue(!app.showFleet)
            assertEquals(last, app.hostI)
        } finally {
            app.conn?.close()
            app.conn = null
            f.deinit()
            app.fleet = null
        }
    }
}

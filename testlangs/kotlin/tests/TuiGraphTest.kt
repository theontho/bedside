package vitals

import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertTrue

class TuiGraphTest {
    private val up = Graph.Dir.up
    private val down = Graph.Dir.down

    @Test
    fun brailleCells() {
        assertEquals(0x2800, Graph.cell(0, 0, up))
        assertEquals(0x28FF, Graph.cell(4, 4, up))
        assertEquals(0x28FF, Graph.cell(4, 4, down))
        assertEquals(0x2840, Graph.cell(1, 0, up))
        assertEquals(0x2880, Graph.cell(0, 1, up))
        assertEquals(0x28C0, Graph.cell(1, 1, up))
        assertEquals(0x2809, Graph.cell(1, 1, down))
        assertEquals(0x2847, Graph.cell(4, 0, up))
        assertEquals(0x28F4, Graph.cell(2, 3, up))
    }

    @Test
    fun levelsAndScaling() {
        assertEquals(0, Graph.level(Float.NaN, 100.0, 2))
        assertEquals(0, Graph.level(0f, 100.0, 2))
        assertEquals(1, Graph.level(0.1f, 100.0, 2))
        assertEquals(4, Graph.level(50f, 100.0, 2))
        assertEquals(8, Graph.level(250f, 100.0, 2))
        assertEquals(1.0, Graph.niceTop(0.0))
        assertEquals(1.0, Graph.niceTop(1.0))
        assertEquals(2000.0, Graph.niceTop(1001.0))
        assertEquals(5e6, Graph.niceTop(3.3e6))
        assertEquals(0.5, Graph.niceTop(0.31))
        assertEquals(0.1, pow10(-1))
        assertEquals(1e22, pow10(22))
    }

    @Test
    fun gradient() {
        val g0 = Graph.gradient(0.0)
        val g1 = Graph.gradient(1.0)
        assertTrue(g0.g8() > g0.r8())
        assertTrue(g1.r8() > g1.g8())
        assertTrue(Graph.gradient(0.5).r8() > 0xc0 && Graph.gradient(0.5).g8() >= 0xc0)
        assertEquals(Graph.gradient(0.5), Graph.gradient(0.5001))
        assertEquals(Ink.rgb(0x77, 0xca, 0x9b), Graph.gradient(0.0))
        assertEquals(Ink.rgb(0xcb, 0xc0, 0x6c), Graph.gradient(0.5))
        assertEquals(Graph.gradient(0.0), Graph.gradient(-3.0))
        assertEquals(Graph.gradient(1.0), Graph.gradient(7.0))
    }

    @Test
    fun graphDrawsInsideItsBox() {
        val s = Screen()
        s.resize(10, 6)
        s.clear()
        val vals = Graph.Slice(floatArrayOf(0f, 25f, 50f, 100f, Float.NaN, 75f))
        Graph.draw(s, 2, 1, 3, 2, vals, Graph.Opts())
        Graph.draw(s, 2, 3, 3, 2, vals, Graph.Opts(dir = down, color = Graph.ColorBy.value))
        assertEquals(0, s.clipped)
        assertEquals(Graph.cell(0, 2, up), s.ch[2 * 10 + 2])
        assertEquals(' '.code, s.ch[1 * 10 + 2])
        assertEquals(Graph.cell(4, 4, up), s.ch[2 * 10 + 3])
        assertEquals(Graph.cell(0, 4, up), s.ch[1 * 10 + 3])
        assertEquals(Graph.cell(0, 2, down), s.ch[3 * 10 + 2])
        assertEquals(' '.code, s.ch[0])
        assertEquals(' '.code, s.ch[1 * 10 + 5])
        Graph.meter(s, 0, 5, 10, 40.0, Graph.MeterOpts())
        assertEquals(0, s.clipped)
        assertEquals(Ink.RGB, Style(s.st[5 * 10 + 3]).fg.kind)
    }
}

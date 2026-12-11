package vitals

import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertTrue

class TuiTermTest {
    @Test
    fun screenDiffOnlyWritesChanges() {
        val s = Screen()
        var last = 0
        s.sink = { _, n -> last = n }
        s.resize(10, 2)
        s.clear()
        s.text(0, 0, "hello", Style.bold_, 10)
        val first = s.flush()
        assertTrue(first > 20)
        s.clear()
        s.text(0, 0, "hello", Style.bold_, 10)
        assertEquals(0, s.flush())
        s.put(9, 1, 0x2588, Style.fgc(Color.red))
        val third = s.flush()
        assertTrue(third > 0 && third < 30)
        assertEquals(third, last)
    }

    @Test
    fun colourMapping() {
        assertEquals(16, Term.to256(0, 0, 0))
        assertEquals(231, Term.to256(255, 255, 255))
        assertEquals(196, Term.to256(255, 0, 0))
        assertEquals(46, Term.to256(0, 255, 0))
        assertEquals(244, Term.to256(128, 128, 128))
        val saved = Term.colorMode
        try {
            Term.colorMode = ColorMode.truecolor
            assertEquals("\u001b[0;1;38;2;1;2;3;48;5;236m", Screen.sgrStr(Style.of(fg = Ink.rgb(1, 2, 3), bg = Ink.idx(236), bold = true)))
            Term.colorMode = ColorMode.x256
            assertEquals("\u001b[0;38;5;196m", Screen.sgrStr(Style.of(fg = Ink.rgb(255, 0, 0))))
            assertEquals("\u001b[0;31m", Screen.sgrStr(Style.fgc(Color.red)))
            Term.colorMode = ColorMode.truecolor
            assertTrue(Screen.sgrStr(Style.of(fg = Ink.rgb(255, 255, 255), bg = Ink.rgb(255, 255, 255), bold = true, dim = true)).length <= Screen.MAX_SGR)
        } finally {
            Term.colorMode = saved
        }
    }

    @Test
    fun invalidUtf8ShowsReplacement() {
        val s = Screen()
        s.resize(8, 1)
        s.clear()
        assertEquals(3, s.text(0, 0, "aâ\u0082", Style.plain, 8))
        assertEquals(2, s.text(3, 0, "\u0080Ã©", Style.plain, 8))
        assertEquals('a'.code, s.ch[0])
        for (i in 1 until 4) assertEquals(0xFFFD, s.ch[i])
        assertEquals(0xE9, s.ch[4])
        s.clear()
        assertEquals(2, s.text(0, 0, "À\u0080", Style.plain, 8))
        assertEquals(3, s.text(0, 0, "í \u0080", Style.plain, 8))
        assertEquals(0xFFFD, s.ch[0])
    }

    @Test
    fun terminalModeSequences() {
        assertEquals("\u001b[?1000h\u001b[?1002h\u001b[?1006h", Term.mouseOn)
        assertEquals("\u001b[?1006l\u001b[?1002l\u001b[?1000l", Term.mouseOff)
    }
}

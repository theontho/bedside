package vitals

import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

class TuiBthemeTest {
    @Test
    fun themeColoursHexGreyDecimal() {
        assertEquals(Ink.rgb(0x2d, 0x35, 0x3b), Btheme.parseColor("#2d353b"))
        assertEquals(Ink.rgb(0x60, 0x60, 0x60), Btheme.parseColor("#60"))
        assertEquals(Ink.rgb(10, 20, 30), Btheme.parseColor("10 20 30"))
        assertNull(Btheme.parseColor(""))
    }

    @Test
    fun themeFileOverridesDefault() {
        val t = Btheme.defaultTheme.copy()
        Btheme.parseTheme(
            t,
            "# comment\n" +
                "theme[main_bg]=\"#2d353b\"\n" +
                "theme[cpu_box]=\"#d699b6\"\n" +
                "theme[cpu_start]=\"#83c092\"\n" +
                "theme[cpu_mid]=\"#7fbbb3\"\n" +
                "theme[cpu_end]=\"#d699b6\"\n" +
                "theme[temp_start]=\"#000000\"\n" +
                "theme[temp_mid]=\"\"\n" +
                "theme[temp_end]=\"#ffffff\"\n" +
                "theme[used_start]=\"#a7c080\"\n" +
                "theme[used_mid]=\"\"\n" +
                "theme[used_end]=\"\"",
        )
        assertEquals(Ink.rgb(0x2d, 0x35, 0x3b), t.mainBg)
        assertEquals(Ink.rgb(0xd6, 0x99, 0xb6), t.cpuBox)
        assertEquals(Ink.rgb(0x7f, 0xbb, 0xb3), t.cpu.m)
        assertEquals(Ink.rgb(0x80, 0x80, 0x80), t.temp.m) // two-stop
        assertEquals(t.used.s, t.used.e) // flat
        assertEquals(Btheme.defaultTheme.netBox, t.netBox) // untouched
    }

    @Test
    fun btopConfOptions() {
        val o = Btheme.Opts()
        val name = Btheme.parseConf(
            o,
            "color_theme = \"current\"\ntheme_background = false\nrounded_corners = true\ncpu_single_graph = false\n" +
                "show_coretemp = false\nnet_sync = true\nupdate_ms = 1500",
        )
        assertEquals("current", name)
        assertTrue(!o.background && o.rounded && !o.coretemp && o.netSync)
        assertEquals(1500L, o.updateMs)
        assertFalse(o.singleGraph)
    }
}

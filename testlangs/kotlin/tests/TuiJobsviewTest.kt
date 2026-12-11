package vitals

import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertTrue
import kotlin.test.assertFalse

class TuiJobsviewTest {
    private fun has(sc: Screen, needle: String): Boolean {
        val nd = u8(needle)
        for (y in 0 until sc.h) {
            val sb = StringBuilder()
            for (x in 0 until sc.w) sb.append(cpStr(sc.ch[y * sc.w + x]))
            if (sb.toString().contains(nd)) return true
        }
        return false
    }

    @Test
    fun untrackedHostSaysSo() {
        val s = Screen()
        s.resize(100, 6)
        val v = Jobsview.View()
        v.have = true
        s.clear()
        v.draw(s, "mac", true, false)
        assertTrue(has(s, "does not track agent-coord jobs (an older version)"))
        assertFalse(has(s, "no agent-coord jobs running"))
        v.off = true
        s.clear()
        v.draw(s, "mac", true, false)
        assertTrue(has(s, "job tracking is off on this host"))
        v.off = false
        s.clear()
        v.draw(s, "mac", true, null)
        assertTrue(has(s, "loading"))
        s.clear()
        v.draw(s, "gpu-box", true, true)
        assertTrue(has(s, "no agent-coord jobs running"))
        v.onJobs("{\"live\":[],\"done\":[],\"agent_coord\":false}".toBytes())
        s.clear()
        v.draw(s, "gpu-box", true, true)
        assertTrue(has(s, "agent-coord not found on this host"))
        assertFalse(has(s, "no agent-coord jobs running"))
        v.onJobs("{\"live\":[],\"done\":[]}".toBytes())
        s.clear()
        v.draw(s, "gpu-box", true, true)
        assertTrue(has(s, "no agent-coord jobs running"))
        // " · jobs" follows the host name by columns, not bytes
        s.clear()
        v.draw(s, u8("höst"), true, true)
        assertEquals(' '.code, s.ch[4])
        assertEquals(0xB7, s.ch[5])
    }

    @Test
    fun hostileJobValues() {
        val s = Screen()
        s.resize(140, 20)
        val v = Jobsview.View()
        v.onJobs(("{\"live\":[{\"label\":\"a\",\"wall\":1e300,\"res_cores\":2,\"spark\":[-1,-1e30,1e30,3],\"now\":{\"cpu\":1}}],\n" +
            " \"done\":[{\"label\":\"b\",\"end\":1e300,\"wall\":-1e300},{\"label\":\"c\",\"end\":-1e300,\"wall\":1e999}]}").toBytes())
        assertEquals(1, v.nLive)
        s.clear()
        v.draw(s, "h", true, true)
    }

    @Test
    fun durations() {
        assertEquals("1m05s", Jobsview.dur(65.0))
        assertEquals("1h01m", Jobsview.dur(3660.0))
        assertEquals("2d03h", Jobsview.dur(2 * 86400.0 + 3 * 3600))
        assertEquals("213503982334601d07h", Jobsview.dur(1e300))
        assertEquals("0m00s", Jobsview.dur(-5.0))
    }
}

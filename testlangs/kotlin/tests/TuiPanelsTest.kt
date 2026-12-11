package vitals

import kotlin.test.Test
import kotlin.test.assertEquals
import kotlin.test.assertFalse
import kotlin.test.assertNull
import kotlin.test.assertTrue

class TuiPanelsTest {
    @Test
    fun commandLineTailDropsTheProgramPath() {
        assertEquals("--x 1", Panels.argsTail("bun", "/opt/bin/bun --x 1"))
        assertEquals("", Panels.argsTail("corespotlightd", "/System/Library/corespotlightd"))
        assertEquals("claude --flag", Panels.argsTail("2.1.337", "claude --flag"))
        assertEquals("node a.js", Panels.argsTail("MainThread", "/usr/bin/node a.js"))
        assertEquals("-l", Panels.argsTail("identityservice", "/System/x/identityservicesd -l"))
        assertEquals("--type=gpu", Panels.argsTail("Brave Browser", "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser --type=gpu"))
    }

    @Test
    fun onlyOfferedSortKeysRespond() {
        val info = Tui.Info()
        info.set("host=x\nprocs=cpu,mem,disk,energy\n")
        val st = Panels.State()
        assertTrue(st.onKey('m'.code, info))
        assertEquals(Procs.Key.mem, st.key)
        assertFalse(st.onKey('n'.code, info))
        assertEquals(Procs.Key.mem, st.key)
        assertFalse(st.onKey('x'.code, info))
        info.set("host=x\n")
        assertFalse(st.onKey('c'.code, info))
        assertTrue(!Panels.supportsProcs(info) && !Panels.supportsSensors(info))
    }

    private fun quiet(s: Sock): Boolean = Net.poll(listOf(PollReq(s, Ev.IN)), 50) == 0

    @Test
    fun requestsReachOnlyDaemonsThatOfferThem() {
        val fds = Net.socketPair()
        val cn = Proto.Conn(fds[0])
        val peer = Proto.Conn(fds[1])
        try {
            val st = Panels.State()
            st.wantProcs = true
            st.wantSensors = true
            val info = Tui.Info()
            info.set("host=x\nproto=1\n")
            st.maybeRequest(cn, info, 1)
            assertTrue(quiet(fds[1]))
            info.set("host=x\nprocs=cpu,mem,disk,energy\nsensors=1\n")
            st.onKey('m'.code, info)
            st.maybeRequest(cn, info, 1)
            peer.fill(500)
            val f1 = peer.poll()!!
            assertEquals('p'.code, f1.ty)
            assertEquals(Procs.Key.mem.ordinal, f1.buf[f1.off].toInt())
            assertTrue(rdU16(f1.buf, f1.off + 1) >= 40)
            val f2 = peer.poll() ?: run {
                peer.fill(500)
                peer.poll()!!
            }
            assertEquals('n'.code, f2.ty)
            val b = Buf()
            var at = Proto.begin(b, Proto.RESP_PROCS)
            b.str("sort=mem\nkeys=cpu,mem\nprocs=2\nwindow=2.00\n\n7\troot\t1.5\t4096\t-\t-\t-\t-\t-\tinit\t/sbin/init\n")
            Proto.end(b, at)
            at = Proto.begin(b, Proto.RESP_SENSORS)
            b.str("t=1\n\nfans\tFan 1\trpm\t1200\t5000\n")
            Proto.end(b, at)
            peer.send(b)
            var got = 0
            while (got < 2) {
                cn.fill(500)
                while (true) {
                    val fr = cn.poll() ?: break
                    when (fr.ty) {
                        'P'.code -> { st.onProcs(fr.payload()); got++ }
                        'N'.code -> { st.onSensors(fr.payload()); got++ }
                    }
                }
            }
            assertEquals(1, st.nrows)
            assertEquals("init", st.rows[0].name)
            assertEquals(4096.0, st.rows[0].mem)
            assertNull(st.rows[0].rd)
            assertEquals(1, st.nents)
            assertEquals(5000.0, st.ents[0]!!.max)
            st.maybeRequest(cn, info, 2)
            assertTrue(quiet(fds[1]))
        } finally {
            cn.close()
            peer.close()
        }
    }
}

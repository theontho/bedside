package vitals

import kotlin.test.*

// Darwin / MacApi actuals and MacCollector on this Mac (skipped on Linux).
class DarwinTest {
    @Test fun listAllPidsHasUs() {
        if (!Os.isMacos) return
        val pids = Darwin.listAllPids()
        assertTrue(pids.size > 10)
        assertTrue(Os.getpid() in pids)
    }

    @Test fun rusageAndPidinfo() {
        if (!Os.isMacos) return
        val r = Darwin.procPidRusage(Os.getpid(), 6) ?: Darwin.procPidRusage(Os.getpid(), 4)
        assertNotNull(r)
        assertEquals(656, r.size)
        assertTrue(rdI64(r, 16 + 7 * 8) > 0) // phys_footprint
        val f = LongArray(80)
        assertTrue(MacApi.procPidRusage(Os.getpid(), 6, f))
        assertTrue(f[7] > 0 && f[8] != 0L) // footprint, start time
        val si = Darwin.procPidinfo(Os.getpid(), 13, 0, 64)
        assertNotNull(si)
        assertEquals(Os.getpid().toLong(), rdU32(si, 0))
        assertEquals(Os.getuid().toLong(), rdU32(si, 36))
        assertNull(Darwin.procPidinfo(Os.getpid(), 13, 0, 63))
        assertNotNull(Darwin.procName(Os.getpid()))
        assertNull(Darwin.procPidRusage(-5, 6))
    }

    @Test fun sysctls() {
        if (!Os.isMacos) return
        assertEquals("Darwin", bs(Darwin.sysctlbyname("kern.ostype")!!).trimEnd('\u0000'))
        assertEquals("Darwin", bs(Darwin.sysctl(intArrayOf(1, 1))!!).trimEnd('\u0000')) // CTL_KERN, KERN_OSTYPE
        assertNull(Darwin.sysctlbyname("no.such.sysctl"))
        val mem = Darwin.sysctlbyname("hw.memsize")!!
        assertEquals(8, mem.size)
        assertTrue(rdI64(mem, 0) > 1L shl 30)
        // a large one: the interface list (sized by asking first)
        val rt = Darwin.sysctl(intArrayOf(4, 17, 0, 0, 6, 0))
        assertNotNull(rt)
        assertTrue(rt.size > 100)
        val need = MacApi.sysctlInto(intArrayOf(4, 17, 0, 0, 6, 0), ByteArray(0), 0)
        assertTrue(need > 100)
        assertEquals(-1L, MacApi.sysctlInto(intArrayOf(4, 17, 0, 0, 6, 0), ByteArray(16), 16)) // too small fails, as in C
        val tb = Darwin.machTimebase()!!
        assertTrue(tb[0] > 0 && tb[1] > 0)
    }

    @Test fun getfsstatHasRoot() {
        if (!Os.isMacos) return
        val all = Darwin.getfsstat()
        assertTrue(all.isNotEmpty())
        assertTrue(all.all { it.size == 2168 })
        val mounts = all.map { b -> var n = 0; while (b[88 + n].toInt() != 0) n++; bs(b, 88, n) }
        assertTrue("/" in mounts, mounts.toString())
    }

    @Test fun coreFoundation() {
        if (!Os.isMacos) return
        val s = MacApi.cfstr("Bytes (Read)")
        assertNotEquals(0L, s)
        assertEquals("Bytes (Read)", MacApi.cfToStr(s, 64))
        assertEquals("", MacApi.cfToStr(s, 8)) // does not fit: "" as darwin.cfToStr
        assertNull(MacApi.cfToI64(s))
        val u = MacApi.cfstr(u8("café"))
        assertEquals(u8("café"), MacApi.cfToStr(u, 16))
        val n = MacApi.numberI32(-7)
        assertEquals(-7L, MacApi.cfToI64(n))
        assertEquals("", MacApi.cfToStr(n, 16))
        val d = MacApi.dictCreateMutable()
        MacApi.dictSet(d, s, n)
        assertTrue(MacApi.cfIsDict(d))
        assertFalse(MacApi.cfIsDict(s))
        assertEquals(1L, MacApi.dictCount(d))
        assertEquals(-7L, MacApi.cfToI64(MacApi.dictGet(d, s)))
        assertEquals(0L, MacApi.dictGet(d, u))
        val a = MacApi.arrayCreateMutable()
        MacApi.arrayAppend(a, s)
        MacApi.arrayAppend(a, u)
        assertEquals(2L, MacApi.arrayCount(a))
        assertEquals(u8("café"), MacApi.cfToStr(MacApi.arrayAt(a, 1), 16))
        for (h in longArrayOf(a, d, n, u, s)) MacApi.cfRelease(h)
    }

    @Test fun ioKitAndSmc() {
        if (!Os.isMacos) return
        val it = MacApi.getMatchingServices(MacApi.serviceMatching("IOBlockStorageDriver"))
        assertNotEquals(0, it)
        val o = MacApi.iteratorNext(it)
        assertNotEquals(0, o)
        assertNotNull(MacApi.regName(o))
        MacApi.objectRelease(o)
        MacApi.objectRelease(it)
        val smc = Smc.open() ?: return // Intel or a VM: no AppleSMCKeysEndpoint
        try {
            assertTrue(smc.keyCount() > 10)
            assertNull(smc.keyInfo(Smc.fourcc("zz~~")))
        } finally { smc.close() }
    }

    @Test fun macCollectorSamples() {
        if (!Os.isMacos) return
        val reg = Registry()
        val col = MacCollector(reg)
        try {
            val s = Sample()
            s.reset(reg.count(), Os.now())
            col.sample(s)
            Os.sleepMs(300)
            s.reset(reg.count(), Os.now())
            col.sample(s)
            val cpu = s.get(reg.find("cpu")!!)
            assertTrue(cpu != MISSING && cpu in 0..1000)
            assertTrue(s.get(reg.find("mem.total")!!) > 1000)
            assertNotNull(reg.find("c.0"))
            val b = Buf()
            col.info(b)
            val info = b.toBstr()
            assertTrue(info.startsWith("os=macos\n"), info)
            assertTrue(info.contains("\ncores="))
            assertTrue(col.shared.dtS > 0)
        } finally { col.close() }
    }

    @Test fun classifyAndPlausible() {
        assertEquals(0, MacCollector.classifyTemp("PMU tdie3"))
        assertEquals(1, MacCollector.classifyTemp("PMU TP2g"))
        assertNull(MacCollector.classifyTemp("PMU TP2s"))
        assertEquals(0, MacCollector.classifyTemp("pACC MTR Temp Sensor4"))
        assertEquals(1, MacCollector.classifyTemp("GPU MTR Temp Sensor1"))
        assertEquals(3, MacCollector.classifyTemp("gas gauge battery"))
        assertFalse(MacCollector.plausibleTemp(Double.NaN))
        assertFalse(MacCollector.plausibleTemp(Double.POSITIVE_INFINITY))
        assertFalse(MacCollector.plausibleTemp(0.0))
        assertTrue(MacCollector.plausibleTemp(45.5))
        val smp = Sample()
        smp.reset(1, 0)
        smp.setF(0, 1, Double.NaN)
        assertEquals(MISSING, smp.get(0))
        assertTrue(MacCollector.wantChannel("CPU Energy") && MacCollector.wantChannel("GPU0") && !MacCollector.wantChannel("EACC_CPU DTL"))
        assertEquals(0.002, MacCollector.energyJ(2.0, "mJ"))
        assertFalse(MacCollector.smcPlausible('P', 100.0))
        assertTrue(MacCollector.smcPlausible('P', 100.5))
        assertEquals("PSTR", Smc.keyStr(Smc.fourcc("PSTR")))
    }
}

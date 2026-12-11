package vitals

// collect_macos.zig: the macOS sampler (Apple Silicon and Intel), no sudo,
// no subprocesses. All the logic is here; the calls go through MacApi
// (handles as numbers) and Darwin.

private const val MAX_CORES = 64
private const val MAX_NETS = 8
private const val MAX_DISKS = 4
private const val MAX_TEMPS = 16
private const val MAX_FANS = 4
private const val IOR_EVERY_NS = 3900L * 1_000_000L
private const val NS_PER_S = 1_000_000_000L

/** collect_macos.Name: at most 32 bytes, never cut inside a character. */
private fun name32(s: String): String = utf8Prefix(s, 32)

private class MNet {
    var name = ""
    var kind = ""
    var index = 0
    var rx = 0
    var tx = 0
    var rxt = 0
    var txt = 0
    var prev: LongArray? = null
    var seen = false
}

private class MDisk(val obj: Int, val name: String, val r: Int, val w: Int, val u: Int) {
    var prev: LongArray? = null
}

private class MTemp(val svc: Long, val kind: Int) // kind: 0 cpu, 1 gpu, 2 ssd, 3 batt

private class SmcKey(val key: Long, val info: LongArray, val group: String, val what: String, var value: Double?, val rail: Boolean)

/** darwin.Smc: the AppleSMC user client (SMCKeyData_t, 80 bytes). */
class Smc private constructor(val conn: Int) {
    private val inp = ByteArray(80)
    private val outp = ByteArray(80)

    companion object {
        fun fourcc(k: String): Long =
            ((k.byteAt(0).toLong() shl 24) or (k.byteAt(1).toLong() shl 16) or (k.byteAt(2).toLong() shl 8) or k.byteAt(3).toLong())

        fun keyStr(key: Long): String = bs(byteArrayOf((key shr 24).toByte(), (key shr 16).toByte(), (key shr 8).toByte(), key.toByte()))

        fun open(): Smc? {
            val it = MacApi.getMatchingServices(MacApi.serviceMatching("AppleSMC"))
            if (it == 0) return null
            try {
                while (true) {
                    val o = MacApi.iteratorNext(it)
                    if (o == 0) return null
                    try {
                        val nm = MacApi.regName(o) ?: continue
                        if (nm != "AppleSMCKeysEndpoint") continue
                        val conn = MacApi.serviceOpen(o)
                        if (conn == 0) return null
                        return Smc(conn)
                    } finally { MacApi.objectRelease(o) }
                }
            } finally { MacApi.objectRelease(it) }
        }

        fun numericType(info: LongArray): Boolean = when (info[1]) {
            fourcc("flt ") -> info[0] == 4L
            fourcc("sp78"), fourcc("fpe2"), fourcc("ui16") -> info[0] == 2L
            fourcc("ui8 ") -> info[0] == 1L
            fourcc("ui32") -> info[0] == 4L
            else -> false
        }
    }

    fun close() = MacApi.serviceClose(conn)

    private fun put32(off: Int, v: Long) {
        inp[off] = v.toByte(); inp[off + 1] = (v shr 8).toByte(); inp[off + 2] = (v shr 16).toByte(); inp[off + 3] = (v shr 24).toByte()
    }

    /** One call: key, info_size, info_type, data8, data32 set; the rest 0. True when result == 0. */
    private fun call(key: Long, infoSize: Long, infoType: Long, data8: Int, data32: Long): Boolean {
        inp.fill(0)
        put32(0, key)
        put32(28, infoSize)
        put32(32, infoType)
        inp[42] = data8.toByte()
        put32(44, data32)
        outp.fill(0)
        if (!MacApi.smcCall(conn, inp, outp)) return false
        return outp[40].toInt() == 0
    }

    fun keyInfo(key: Long): LongArray? {
        if (!call(key, 0, 0, 9, 0)) return null
        return longArrayOf(rdU32(outp, 28), rdU32(outp, 32))
    }

    fun keyAt(index: Long): Long? {
        if (!call(0, 0, 0, 8, index)) return null
        return rdU32(outp, 0)
    }

    private fun be32(off: Int): Long =
        ((outp[off].toLong() and 0xff) shl 24) or ((outp[off + 1].toLong() and 0xff) shl 16) or
            ((outp[off + 2].toLong() and 0xff) shl 8) or (outp[off + 3].toLong() and 0xff)

    private fun be16(off: Int): Int = ((outp[off].toInt() and 0xff) shl 8) or (outp[off + 1].toInt() and 0xff)

    fun keyCount(): Long {
        val k = fourcc("#KEY")
        val inf = keyInfo(k) ?: return 0
        if (!call(k, inf[0], inf[1], 5, 0)) return 0
        return be32(48)
    }

    fun readValue(key: Long, info: LongArray): Double? {
        if (!numericType(info)) return null
        if (info[1] == fourcc("flt ")) return readFloat(key, info)?.toDouble()
        if (!call(key, info[0], info[1], 5, 0)) return null
        return when (info[1]) {
            fourcc("sp78") -> be16(48).toShort().toDouble() / 256
            fourcc("fpe2") -> be16(48).toDouble() / 4
            fourcc("ui8 ") -> (outp[48].toInt() and 0xff).toDouble()
            fourcc("ui16") -> be16(48).toDouble()
            fourcc("ui32") -> be32(48).toDouble()
            else -> null
        }
    }

    fun readFloat(key: Long, info: LongArray): Float? {
        if (info[0] != 4L || info[1] != fourcc("flt ")) return null
        if (!call(key, info[0], info[1], 5, 0)) return null
        val v = Float.fromBits(rdI32(outp, 48))
        return if (v.isFinite()) v else null
    }
}

/** RtIter: sysctl NET_RT_IFLIST2 RTM_IFINFO2 messages (if_data64 at 32: ibytes +64, obytes +72). */
private class RtIter(val buf: ByteArray, val len: Int) {
    var pos = 0
    var index = 0
    var flags = 0L
    var ibytes = 0L
    var obytes = 0L

    fun next(): Boolean {
        while (pos + 4 <= len) {
            val m = pos
            val mlen = rdU16(buf, m)
            if (mlen < 4 || mlen > len - m) return false
            pos += mlen
            if (buf[m + 3].toInt() != 0x12 || mlen < 32 + 80) continue
            flags = rdU32(buf, m + 8)
            index = rdU16(buf, m + 12)
            ibytes = rdI64(buf, m + 32 + 64)
            obytes = rdI64(buf, m + 32 + 72)
            return true
        }
        return false
    }
}

class MacCollector(val reg: Registry) : Collector {
    override val shared = Shared()

    companion object {
        /** bench-sample's per-phase CPU (collect_macos.prof_ns / prof_names). */
        val profNs = LongArray(10)
        val profNames = arrayOf("scan", "cpu", "mem", "net", "disk", "ioreport", "battery", "temps", "thermal", "procs")

        private val RT_MIB = intArrayOf(4, 17, 0, 0, 6, 0)

        fun wantChannel(name: String): Boolean {
            if (name.contains("DTL")) return false
            return name == "CPU Energy" || name == "GPU Energy" || name == "GPUPH" || name.startsWith("ANE") ||
                name.startsWith("DRAM") || name == "GPU0"
        }

        fun energyJ(v: Double, unit: String): Double = when (unit) {
            "mJ" -> v / 1e3
            "uJ" -> v / 1e6
            "nJ" -> v / 1e9
            else -> v / 1e3
        }

        /** Sensor product name -> kind (0 cpu, 1 gpu, 2 ssd, 3 batt). */
        fun classifyTemp(name: String): Int? {
            if (name.startsWith("PMU tdie") || name.contains("ACC MTR Temp")) return 0
            if (name.startsWith("GPU MTR Temp")) return 1
            if (name.startsWith("PMU TP") && name.length > 6 && name[name.length - 1] == 'g') return 1
            if (name.startsWith("NAND")) return 2
            if (name == "gas gauge battery") return 3
            return null
        }

        fun plausibleTemp(v: Double): Boolean = v > 0 && v <= 150

        fun smcPlausible(kind: Char, v: Double): Boolean = when (kind) {
            'T' -> v > 10 && v < 150
            'P' -> v != 0.0 && kotlin.math.abs(v) < 400 && !(kotlin.math.abs(v) >= 100 && v == zround(v))
            'V' -> v != 0.0 && kotlin.math.abs(v) <= 60
            else -> v != 0.0 && kotlin.math.abs(v) <= 40
        }

        private fun mark(slot: Int, t: LongArray) {
            val n = Os.threadCpuNs()
            profNs[slot] += n - t[0]
            t[0] = n
        }

        private fun sysctlInt(name: String, size: Int): Long? {
            val b = Darwin.sysctlbyname(name) ?: return null
            if (b.size > size) return null
            var v = 0L
            for (i in b.indices.reversed()) v = (v shl 8) or (b[i].toLong() and 0xff)
            return v
        }

        private fun sysctlStr(name: String, cap: Int): String? {
            val b = Darwin.sysctlbyname(name) ?: return null
            if (b.isEmpty() || b.size > cap) return null
            var n = 0
            while (n < b.size && b[n].toInt() != 0) n++
            return bs(b, 0, n)
        }
    }

    private val host = MacApi.hostSelf()
    private var page = 16384L
    private var ncores = 0
    private var nE = 0
    private var cpuName = ""
    private val fs = Fs.Fs()
    private var smc: Smc? = null
    private var smcSys: LongArray? = null
    private var smcDispKey = 0L
    private var smcDisp: LongArray? = null
    private var agx = 0
    private val prev = LongArray(MAX_CORES * 4)
    private val cur = LongArray(MAX_CORES * 4)
    private val loadBuf = IntArray(MAX_CORES * 4 * 2)
    private var havePrev = false
    private var vmBuf = ByteArray(152)
    private var prevVm: ByteArray? = null
    private var prevNs = 0L
    private var memTotal = 0L
    private val nets = ArrayList<MNet>()
    private val disks = ArrayList<MDisk>()
    private var rtbuf = ByteArray(64 * 1024)
    private var lastScan = 0L
    private var sysFromSmc = false
    private var lastSlow = 0L
    private var lastProcs = 0L
    // fans and battery power, every 10 s
    private val fanInfo = arrayOfNulls<LongArray>(MAX_FANS)
    private val fanIds = IntArray(MAX_FANS)
    private val fanMax = arrayOfNulls<Double>(MAX_FANS)
    private val fanMin = arrayOfNulls<Double>(MAX_FANS)
    private val fanLast = arrayOfNulls<Double>(MAX_FANS)
    private var nfans = 0
    private var battWId: Int? = null
    private var battWLast: Double? = null
    // sensors panel
    private val smcList = ArrayList<SmcKey>()
    private var smcEnumerated = false
    private var smcTempsNs = 0L
    private var smcTcur = 0
    private var smcRcur = 0
    // IOReport
    private var ior = false
    private var iorSub = 0L
    private var iorChans = 0L
    private var iorSubbed = 0L
    private var iorPrev = 0L
    private var iorPrevNs = 0L
    private val powerLast = arrayOfNulls<Double>(5)
    private val powerIds: IntArray
    // temperatures
    private var hid = false
    private var scTried = false
    private var sc = false
    private var hidClient = 0L
    private var hidServices = 0L
    private val temps = ArrayList<MTemp>()
    private val tempLast = arrayOfNulls<Double>(4)
    // battery
    private var batt = 0
    private var thermalToken: Int? = null
    private val la = DoubleArray(3)

    // CF keys (Keys, BattKeys, and the AGX ones), made once
    private val kStats = MacApi.cfstr("Statistics")
    private val kBytesR = MacApi.cfstr("Bytes (Read)")
    private val kBytesW = MacApi.cfstr("Bytes (Write)")
    private val kTimeR = MacApi.cfstr("Total Time (Read)")
    private val kTimeW = MacApi.cfstr("Total Time (Write)")
    private val kBsd = MacApi.cfstr("BSD Name")
    private val kTelemetry = MacApi.cfstr("PowerTelemetryData")
    private val kSysLoad = MacApi.cfstr("SystemLoad")
    private val kCurCap = MacApi.cfstr("CurrentCapacity")
    private val kMaxCap = MacApi.cfstr("MaxCapacity")
    private val kExt = MacApi.cfstr("ExternalConnected")
    private val kChannels = MacApi.cfstr("IOReportChannels")
    private val kProduct = MacApi.cfstr("Product")
    private val kProtoChars = MacApi.cfstr("Protocol Characteristics")
    private val kPhysIc = MacApi.cfstr("Physical Interconnect")
    private var bVoltage = 0L
    private var bAmperage = 0L
    private var bCycles = 0L
    private var bDesignCycles = 0L
    private var bToEmpty = 0L
    private var bToFull = 0L
    private var bCharging = 0L
    private var bFull = 0L
    private var bData = 0L
    private var bDesignCap = 0L
    private var bRawMax = 0L
    private var bNominal = 0L
    private var bAdapter = 0L
    private var bWatts = 0L
    private var bTemp = 0L
    private var kPerf = 0L
    private var kGin = 0L
    private var kGalloc = 0L

    // series ids
    private val idCpu: Int; private val idUsr: Int; private val idSys: Int; private val idNice: Int
    private val idCpuE: Int; private val idCpuP: Int
    private val idLoad1: Int; private val idLoad5: Int; private val idLoad15: Int
    private val idMtotal: Int; private val idMavail: Int; private val idMused: Int; private val idMcache: Int
    private val idMapp: Int; private val idMwired: Int; private val idMcomp: Int; private val idMfree: Int
    private val idSwtotal: Int; private val idSwused: Int; private val idSwin: Int; private val idSwout: Int
    private val idMajflt: Int; private val idProcs: Int
    private val idAg: IntArray
    private val idPCpu: Int; private val idPGpu: Int; private val idPAne: Int; private val idPDram: Int
    private val idPSys: Int; private val idPDisp: Int
    private val idGmem: Int; private val idGmemt: Int; private val idGpuU: Int
    private val idT: IntArray
    private val idBatt: Int; private val idAc: Int; private val idThermal: Int
    private val coreIds = IntArray(MAX_CORES)

    init {
        page = sysctlInt("hw.pagesize", 8) ?: 16384
        memTotal = sysctlInt("hw.memsize", 8) ?: 0
        ncores = minOf(sysctlInt("hw.ncpu", 4) ?: 1, MAX_CORES.toLong()).toInt()
        if ((sysctlInt("hw.nperflevels", 4) ?: 1) > 1) nE = (sysctlInt("hw.perflevel1.logicalcpu", 4) ?: 0).toInt()
        cpuName = name32(sysctlStr("machdep.cpu.brand_string", 128) ?: "Mac")
        idCpu = reg.add("cpu", 10)
        idUsr = reg.add("cpu.usr", 1)
        idSys = reg.add("cpu.sys", 1)
        idNice = reg.add("cpu.nice", 1)
        idCpuE = reg.add("cpu.e", 1)
        idCpuP = reg.add("cpu.p", 1)
        idLoad1 = reg.add("load1", 100)
        idLoad5 = reg.add("load5", 100)
        idLoad15 = reg.add("load15", 100)
        idMtotal = reg.add("mem.total", 1)
        idMavail = reg.add("mem.avail", 1)
        idMused = reg.add("mem.used", 1)
        idMcache = reg.add("mem.cache", 1)
        idMapp = reg.add("mem.app", 1)
        idMwired = reg.add("mem.wired", 1)
        idMcomp = reg.add("mem.comp", 1)
        idMfree = reg.add("mem.free", 1)
        idSwtotal = reg.add("swap.total", 1)
        idSwused = reg.add("swap.used", 1)
        idSwin = reg.add("swap.in", 1)
        idSwout = reg.add("swap.out", 1)
        idMajflt = reg.add("majflt", 1)
        idProcs = reg.add("procs", 1)
        idAg = intArrayOf(reg.add("ag.claude", 1), reg.add("ag.codex", 1), reg.add("ag.node", 1))
        idPCpu = reg.add("p.cpu", 10)
        idPGpu = reg.add("p.gpu", 10)
        idPAne = reg.add("p.ane", 10)
        idPDram = reg.add("p.dram", 10)
        idPSys = reg.add("p.sys", 10)
        idPDisp = reg.add("p.display", 10)
        idGmem = reg.add("m0.mem", 1)
        idGmemt = reg.add("m0.memt", 1)
        idGpuU = reg.add("m0.u", 1)
        idT = intArrayOf(reg.add("t.cpu", 1), reg.add("m0.t", 1), reg.add("t.ssd", 1), reg.add("t.batt", 1))
        idBatt = reg.add("batt", 1)
        idAc = reg.add("ac", 1)
        idThermal = reg.add("thermal", 1)
        for (i in 0 until ncores) coreIds[i] = reg.add("c.$i", 1)
        powerIds = intArrayOf(idPCpu, idPGpu, idPAne, idPDram, idGpuU)
        initIOReport()
        initTemps()
        batt = MacApi.getMatchingService(MacApi.serviceMatching("AppleSmartBattery"))
        initSmc()
        bVoltage = MacApi.cfstr("Voltage")
        bAmperage = MacApi.cfstr("Amperage")
        bCycles = MacApi.cfstr("CycleCount")
        bDesignCycles = MacApi.cfstr("DesignCycleCount9C")
        bToEmpty = MacApi.cfstr("AvgTimeToEmpty")
        bToFull = MacApi.cfstr("AvgTimeToFull")
        bCharging = MacApi.cfstr("IsCharging")
        bFull = MacApi.cfstr("FullyCharged")
        bData = MacApi.cfstr("BatteryData")
        bDesignCap = MacApi.cfstr("DesignCapacity")
        bRawMax = MacApi.cfstr("AppleRawMaxCapacity")
        bNominal = MacApi.cfstr("NominalChargeCapacity")
        bAdapter = MacApi.cfstr("AdapterDetails")
        bWatts = MacApi.cfstr("Watts")
        bTemp = MacApi.cfstr("Temperature")
        if (batt != 0) battWId = reg.add("batt.w", 10)
        initFans()
        agx = MacApi.getMatchingService(MacApi.serviceMatching("AGXAccelerator"))
        kPerf = MacApi.cfstr("PerformanceStatistics")
        kGin = MacApi.cfstr("In use system memory")
        kGalloc = MacApi.cfstr("Alloc system memory")
        thermalToken = MacApi.notifyRegisterCheck("com.apple.system.thermalpressurelevel")
        scan()
        lastScan = Os.monoNs()
    }

    private var closed = false

    override fun close() {
        if (closed) return
        closed = true
        for (dk in disks) MacApi.objectRelease(dk.obj)
        disks.clear()
        if (batt != 0) MacApi.objectRelease(batt)
        if (agx != 0) MacApi.objectRelease(agx)
        batt = 0; agx = 0
        smc?.close(); smc = null
        for (h in longArrayOf(iorPrev, iorSub, iorChans, iorSubbed, hidServices, hidClient)) if (h != 0L) MacApi.cfRelease(h)
        iorPrev = 0; iorSub = 0; iorChans = 0; iorSubbed = 0; hidServices = 0; hidClient = 0
        ior = false; hid = false
        thermalToken?.let { MacApi.notifyCancel(it) }
        thermalToken = null
        for (k in longArrayOf(
            kStats, kBytesR, kBytesW, kTimeR, kTimeW, kBsd, kTelemetry, kSysLoad, kCurCap, kMaxCap, kExt, kChannels, kProduct,
            kProtoChars, kPhysIc, kPerf, kGin, kGalloc, bVoltage, bAmperage, bCycles, bDesignCycles, bToEmpty, bToFull, bCharging,
            bFull, bData, bDesignCap, bRawMax, bNominal, bAdapter, bWatts, bTemp,
        )) if (k != 0L) MacApi.cfRelease(k)
        MacApi.portDeallocate(host)
    }

    // ------------------------------------------------------------ setup

    private fun initIOReport() {
        if (!MacApi.iorLoad()) return
        var chans = 0L
        for ((a, b) in listOf("Energy Model" to null, "GPU Stats" to "GPU Performance States")) {
            val g0 = MacApi.cfstr(a)
            val g1 = if (b != null) MacApi.cfstr(b) else 0L
            val ch = MacApi.iorCopyChannelsInGroup(g0, g1)
            if (ch != 0L) {
                if (chans == 0L) chans = MacApi.dictMutableCopy(MacApi.dictCount(ch), ch) else MacApi.iorMergeChannels(chans, ch)
                MacApi.cfRelease(ch)
            }
            if (g1 != 0L) MacApi.cfRelease(g1)
            MacApi.cfRelease(g0)
        }
        val all = chans
        if (all == 0L) return
        try {
            // subscribe only to the channels read: sampling cost scales with the channel count
            val ch = MacApi.dictMutableCopy(0, all)
            if (ch == 0L) return
            var ok = false
            try {
                val arr = MacApi.dictGet(all, kChannels)
                if (arr != 0L) {
                    val keep = MacApi.arrayCreateMutable()
                    if (keep == 0L) return
                    val n = MacApi.arrayCount(arr)
                    for (i in 0 until n) {
                        val it = MacApi.arrayAt(arr, i)
                        if (it == 0L) continue
                        if (wantChannel(MacApi.cfToStr(MacApi.iorChannelName(it), 64))) MacApi.arrayAppend(keep, it)
                    }
                    MacApi.dictSet(ch, kChannels, keep)
                    MacApi.cfRelease(keep)
                }
                val subbed = LongArray(1)
                val sub = MacApi.iorCreateSubscription(ch, subbed)
                if (sub == 0L) {
                    if (subbed[0] != 0L) MacApi.cfRelease(subbed[0])
                    return
                }
                ok = true
                ior = true
                iorSub = sub
                iorChans = ch
                iorSubbed = subbed[0]
            } finally { if (!ok) MacApi.cfRelease(ch) }
        } finally { MacApi.cfRelease(all) }
    }

    private fun initTemps() {
        if (!MacApi.hidLoad()) return
        val cl = MacApi.hidClientCreate()
        if (cl == 0L) return
        var ok = false
        try {
            val match = MacApi.dictCreateMutable()
            if (match == 0L) return
            try {
                val np = MacApi.numberI32(0xff00)
                if (np == 0L) return
                try {
                    val nu = MacApi.numberI32(5)
                    if (nu == 0L) return
                    try {
                        val kp = MacApi.cfstr("PrimaryUsagePage")
                        val ku = MacApi.cfstr("PrimaryUsage")
                        MacApi.dictSet(match, kp, np)
                        MacApi.dictSet(match, ku, nu)
                        MacApi.cfRelease(ku)
                        MacApi.cfRelease(kp)
                        MacApi.hidSetMatching(cl, match)
                        val svcs = MacApi.hidCopyServices(cl)
                        if (svcs == 0L) return
                        ok = true
                        hid = true
                        hidClient = cl
                        hidServices = svcs
                        // a handful of sensors per kind: reading each one is an IPC
                        val per = IntArray(4)
                        val n = MacApi.arrayCount(svcs)
                        for (i in 0 until n) {
                            val s = MacApi.arrayAt(svcs, i)
                            if (s == 0L) continue
                            val p = MacApi.hidServiceCopyProperty(s, kProduct)
                            if (p == 0L) continue
                            val name = MacApi.cfToStr(p, 96)
                            MacApi.cfRelease(p)
                            val kind = classifyTemp(name) ?: continue
                            val cap = when (kind) { 0 -> 6; 1 -> 4; else -> 1 }
                            if (per[kind] >= cap || temps.size == MAX_TEMPS) continue
                            per[kind]++
                            temps.add(MTemp(s, kind))
                        }
                    } finally { MacApi.cfRelease(nu) }
                } finally { MacApi.cfRelease(np) }
            } finally { MacApi.cfRelease(match) }
        } finally { if (!ok) MacApi.cfRelease(cl) }
    }

    /** Interfaces and disks (startup and every 60 s). */
    private fun scan() {
        scanNets()
        if (disks.isEmpty()) scanDisks()
    }

    private fun scanNets() {
        val wifi = ArrayList<String>()
        val ether = ArrayList<String>()
        if (!scTried) {
            scTried = true
            sc = MacApi.scLoad()
        }
        if (sc) {
            val all = MacApi.scCopyAll()
            if (all != 0L) {
                val n = MacApi.arrayCount(all)
                for (i in 0 until n) {
                    val ifc = MacApi.arrayAt(all, i)
                    if (ifc == 0L) continue
                    val bsd = MacApi.cfToStr(MacApi.scBsdName(ifc), 32)
                    val ty = MacApi.cfToStr(MacApi.scType(ifc), 32)
                    if (bsd.isEmpty()) continue
                    if (ty == "IEEE80211" && wifi.size < 8) wifi.add(name32(bsd))
                    else if (ty == "Ethernet" && ether.size < 8) ether.add(name32(bsd))
                }
                MacApi.cfRelease(all)
            }
        }
        // Tailscale: utun with an IPv4 address in 100.64.0.0/10
        var tsName = ""
        for ((nm, a) in Os.ipv4Addrs()) {
            val o = a.split('.')
            if (o.size != 4) continue
            val a0 = o[0].toIntOrNull() ?: continue
            val a1 = o[1].toIntOrNull() ?: continue
            if (nm.startsWith("utun") && a0 == 100 && (a1 and 0xc0) == 64) tsName = name32(nm)
        }
        for (n in nets) n.seen = false
        val it = rtIter() ?: return
        while (it.next()) {
            val name = MacApi.ifIndexToName(it.index) ?: continue
            val kind = when {
                tsName.isNotEmpty() && name == tsName -> "tailscale"
                wifi.any { w -> w == name } -> "wifi"
                ether.any { w -> w == name } -> "ether"
                else -> continue
            }
            // only interfaces that are up and have carried traffic
            if (it.flags and 1L == 0L || (it.ibytes == 0L && it.obytes == 0L)) continue
            var found: MNet? = null
            for (n in nets) if (n.name == name) found = n
            if (found != null) {
                found.seen = true
                found.index = it.index
                continue
            }
            if (nets.size == MAX_NETS) continue
            val n = MNet()
            n.index = it.index
            n.seen = true
            n.name = name32(name)
            n.kind = name32(kind)
            n.rx = reg.add("n.$name.rx", 1)
            n.tx = reg.add("n.$name.tx", 1)
            n.rxt = reg.add("n.$name.rxtot", 1)
            n.txt = reg.add("n.$name.txtot", 1)
            nets.add(n)
        }
    }

    private fun scanDisks() {
        val iter = MacApi.getMatchingServices(MacApi.serviceMatching("IOBlockStorageDriver"))
        if (iter == 0) return
        try {
            while (true) {
                val obj = MacApi.iteratorNext(iter)
                if (obj == 0) break
                var nm = ""
                val child = MacApi.regChild(obj, "IOService")
                if (child != 0) {
                    val p = MacApi.regCreateProperty(child, kBsd)
                    if (p != 0L) {
                        nm = MacApi.cfToStr(p, 32)
                        MacApi.cfRelease(p)
                    }
                    MacApi.objectRelease(child)
                }
                // physical disks only: skip disk images and idle readers
                if (nm.isEmpty() || disks.size == MAX_DISKS || isVirtual(obj) || !diskHasIo(obj)) {
                    MacApi.objectRelease(obj)
                    continue
                }
                disks.add(MDisk(obj, name32(nm), reg.add("d.$nm.r", 1), reg.add("d.$nm.w", 1), reg.add("d.$nm.u", 1)))
            }
        } finally { MacApi.objectRelease(iter) }
    }

    /** The interface list, the buffer grown to what sysctl says it needs. */
    private fun rtIter(): RtIter? {
        val need = MacApi.sysctlInto(RT_MIB, rtbuf, 0)
        if (need > rtbuf.size) rtbuf = ByteArray((need + need / 4).toInt())
        val len = MacApi.sysctlInto(RT_MIB, rtbuf, rtbuf.size)
        if (len < 0) return null
        return RtIter(rtbuf, len.toInt())
    }

    private fun isVirtual(obj: Int): Boolean {
        val pc = MacApi.regSearchProperty(obj, "IOService", kProtoChars, 3)
        if (pc == 0L) return false
        try {
            if (!MacApi.cfIsDict(pc)) return false
            return MacApi.cfToStr(MacApi.dictGet(pc, kPhysIc), 64) == "Virtual Interface"
        } finally { MacApi.cfRelease(pc) }
    }

    private fun diskHasIo(obj: Int): Boolean {
        val st = diskStats(obj) ?: return false
        return st[0] != 0L || st[1] != 0L
    }

    private fun dictI64(d: Long, key: Long): Long? = MacApi.cfToI64(MacApi.dictGet(d, key))

    private fun diskStats(obj: Int): LongArray? {
        val p = MacApi.regCreateProperty(obj, kStats)
        if (p == 0L) return null
        try {
            if (!MacApi.cfIsDict(p)) return null
            val r = maxOf(dictI64(p, kBytesR) ?: 0, 0)
            val w = maxOf(dictI64(p, kBytesW) ?: 0, 0)
            val tr = maxOf(dictI64(p, kTimeR) ?: 0, 0)
            val tw = maxOf(dictI64(p, kTimeW) ?: 0, 0)
            return longArrayOf(r, w, satAdd(tr, tw))
        } finally { MacApi.cfRelease(p) }
    }

    // ------------------------------------------------------------ sampling

    private val pt = LongArray(1)

    override fun sample(s: Sample) {
        val nowNs = Os.monoNs()
        val dt = if (prevNs > 0) (nowNs - prevNs).toDouble() / 1e9 else 0.0
        prevNs = nowNs
        shared.dtS = dt
        shared.busyUs = 0.0
        shared.pkgW = null
        shared.gpuW.fill(null)
        pt[0] = Os.threadCpuNs()
        if (nowNs - lastScan > 60 * NS_PER_S) {
            lastScan = nowNs
            scan()
        }
        mark(0, pt)
        sampleCpu(s)
        if (MacApi.loadavg(la) == 3) {
            s.setF(idLoad1, 100, la[0])
            s.setF(idLoad5, 100, la[1])
            s.setF(idLoad15, 100, la[2])
        }
        mark(1, pt)
        sampleMem(s, dt)
        mark(2, pt)
        sampleNet(s, dt)
        mark(3, pt)
        sampleDisk(s, dt)
        fs.sample(reg, s, nowNs)
        mark(4, pt)
        // IOReport every ~4 s (it costs ~4.5 ms of CPU); counters are cumulative
        if (iorPrevNs == 0L || nowNs - iorPrevNs >= IOR_EVERY_NS) samplePower(nowNs)
        for (i in 0 until 5) powerLast[i]?.let { w -> s.setF(powerIds[i], if (i == 4) 1 else 10, w) }
        shared.pkgW = powerLast[0]
        shared.gpuW[0] = powerLast[1]
        mark(5, pt)
        // SMC first: the battery's SystemLoad is the fallback
        sampleSmc(s)
        sampleBattery(s)
        sampleGpuMem(s)
        mark(6, pt)
        if (nowNs - lastSlow >= 10 * NS_PER_S || lastSlow == 0L) {
            lastSlow = nowNs
            readTemps()
            readFans()
            battWLast = batteryWatts()
        }
        for (k in 0 until nfans) fanLast[k]?.let { v -> s.setF(fanIds[k], 1, v) }
        battWId?.let { bid -> battWLast?.let { w -> s.setF(bid, 10, w) } }
        for (i in 0 until 4) tempLast[i]?.let { v -> s.setF(idT[i], 1, v) }
        mark(7, pt)
        thermalToken?.let { tok ->
            val st = MacApi.notifyGetState(tok)
            if (st != null) s.set(idThermal, if (ult(st, 100)) st else 100)
        }
        mark(8, pt)
        if (nowNs - lastProcs >= 30 * NS_PER_S || lastProcs == 0L) {
            lastProcs = nowNs
            scanProcs(s)
        }
        mark(9, pt)
    }

    private fun sampleCpu(s: Sample) {
        val ncpu = MacApi.cpuLoad(host, loadBuf)
        if (ncpu < 0) return
        val n = minOf(ncpu, ncores)
        for (i in 0 until n) for (k in 0 until 4) cur[i * 4 + k] = loadBuf[i * 4 + k].toLong() and 0xffffffffL
        if (havePrev) {
            val tot = LongArray(4)
            var gEb = 0.0; var gEa = 0.0; var gPb = 0.0; var gPa = 0.0
            val dl = LongArray(4)
            for (i in 0 until n) {
                var all = 0L
                for (k in 0 until 4) {
                    dl[k] = (cur[i * 4 + k] - prev[i * 4 + k]) and 0xffffffffL
                    tot[k] += dl[k]
                    all += dl[k]
                }
                if (all == 0L) continue
                val busy = all - dl[2]
                s.setF(coreIds[i], 1, 100 * busy.toDouble() / all.toDouble())
                if (i < nE) { gEb += busy.toDouble(); gEa += all.toDouble() } else { gPb += busy.toDouble(); gPa += all.toDouble() }
            }
            val all = tot[0] + tot[1] + tot[2] + tot[3]
            if (all > 0) {
                val f = 100 / all.toDouble()
                s.setF(idCpu, 10, (all - tot[2]).toDouble() * f)
                s.setF(idUsr, 1, tot[0].toDouble() * f)
                s.setF(idSys, 1, tot[1].toDouble() * f)
                s.setF(idNice, 1, tot[3].toDouble() * f)
                // ticks are 1/100 s
                shared.busyUs = (all - tot[2]).toDouble() * 10000
            }
            if (nE > 0 && gEa > 0) s.setF(idCpuE, 1, 100 * gEb / gEa)
            if (nE > 0 && gPa > 0) s.setF(idCpuP, 1, 100 * gPb / gPa)
        }
        cur.copyInto(prev, 0, 0, n * 4)
        havePrev = true
    }

    private fun vm32(b: ByteArray, off: Int): Long = rdU32(b, off)

    private fun sampleMem(s: Sample, dt: Double) {
        if (MacApi.vmStats(host, vmBuf)) {
            val vm = vmBuf
            val pg = page
            val purgeable = vm32(vm, 88)
            val app = usatSub(vm32(vm, 140), purgeable) * pg
            val wired = vm32(vm, 12) * pg
            val compressed = vm32(vm, 128) * pg
            val used = app + wired + compressed
            val cache = (vm32(vm, 136) + purgeable) * pg
            s.set(idMtotal, memTotal ushr 20)
            s.set(idMused, used ushr 20)
            s.set(idMavail, usatSub(memTotal, used) ushr 20)
            s.set(idMcache, cache ushr 20)
            s.set(idMapp, app ushr 20)
            s.set(idMwired, wired ushr 20)
            s.set(idMcomp, compressed ushr 20)
            s.set(idMfree, ((vm32(vm, 0) + vm32(vm, 92)) * pg) ushr 20)
            val p = prevVm
            if (p != null && dt > 0) {
                s.setF(idSwin, 1, Parse.sig(usatSub(rdI64(vm, 112), rdI64(p, 112)).toULong().toDouble() / dt, 2))
                s.setF(idSwout, 1, Parse.sig(usatSub(rdI64(vm, 120), rdI64(p, 120)).toULong().toDouble() / dt, 2))
                s.setF(idMajflt, 1, Parse.sig(usatSub(rdI64(vm, 32), rdI64(p, 32)).toULong().toDouble() / dt, 2))
            }
            // keep this reading; the next one goes to the other buffer
            val old = prevVm
            prevVm = vmBuf
            vmBuf = old ?: ByteArray(152)
        }
        val xs = Darwin.sysctlbyname("vm.swapusage")
        if (xs != null && xs.size == 32) {
            s.set(idSwtotal, rdI64(xs, 0) ushr 20)
            s.set(idSwused, rdI64(xs, 16) ushr 20)
        }
    }

    private fun sampleNet(s: Sample, dt: Double) {
        if (nets.isEmpty()) return
        val it = rtIter() ?: return
        while (it.next()) {
            for (n in nets) {
                if (n.index != it.index || !n.seen) continue
                val p = n.prev
                if (p != null && dt > 0 && !ult(it.ibytes, p[0]) && !ult(it.obytes, p[1])) {
                    s.setF(n.rx, 1, Parse.sig((it.ibytes - p[0]).toULong().toDouble() / 1024 / dt, 2))
                    s.setF(n.tx, 1, Parse.sig((it.obytes - p[1]).toULong().toDouble() / 1024 / dt, 2))
                }
                if (p == null) n.prev = longArrayOf(it.ibytes, it.obytes) else { p[0] = it.ibytes; p[1] = it.obytes }
                s.set(n.rxt, it.ibytes ushr 20)
                s.set(n.txt, it.obytes ushr 20)
            }
        }
    }

    private fun sampleDisk(s: Sample, dt: Double) {
        for (dk in disks) {
            val c = diskStats(dk.obj) ?: continue
            val p = dk.prev
            if (p != null && dt > 0) {
                s.setF(dk.r, 1, Parse.sig(usatSub(c[0], p[0]).toDouble() / 1024 / dt, 2))
                s.setF(dk.w, 1, Parse.sig(usatSub(c[1], p[1]).toDouble() / 1024 / dt, 2))
                s.setF(dk.u, 1, minOf(100.0, usatSub(c[2], p[2]).toDouble() / 1e7 / dt))
            }
            dk.prev = c
        }
    }

    private fun samplePower(nowNs: Long) {
        if (!ior) return
        val cur = MacApi.iorCreateSamples(iorSub, iorChans)
        if (cur == 0L) return
        val prev = iorPrev
        val prevNs = iorPrevNs
        iorPrev = cur
        iorPrevNs = nowNs
        if (prev == 0L) return
        try {
            val dt = (nowNs - prevNs).toDouble() / 1e9
            if (dt <= 0) return
            val delta = MacApi.iorCreateSamplesDelta(prev, cur)
            if (delta == 0L) return
            try {
                val arr = MacApi.dictGet(delta, kChannels)
                if (arr == 0L) return
                var cpuJ = 0.0; var gpuJ = 0.0; var aneJ = 0.0; var dramJ = 0.0
                var gpuBusy = 0.0; var gpuAll = 0.0
                var haveGpuEnergy = false
                var gpu0J = 0.0
                val n = MacApi.arrayCount(arr)
                for (i in 0 until n) {
                    val it = MacApi.arrayAt(arr, i)
                    if (it == 0L) continue
                    val grp = MacApi.cfToStr(MacApi.iorChannelGroup(it), 32)
                    val name = MacApi.cfToStr(MacApi.iorChannelName(it), 64)
                    if (grp == "Energy Model") {
                        if (name.contains("DTL")) continue
                        val unit = MacApi.cfToStr(MacApi.iorChannelUnit(it), 8)
                        val j = energyJ(MacApi.iorSimpleInt(it, 0).toDouble(), unit)
                        when {
                            name == "CPU Energy" -> cpuJ += j
                            name == "GPU Energy" -> { gpuJ += j; haveGpuEnergy = true }
                            name.startsWith("GPU") && !name.startsWith("GPU SRAM") -> gpu0J += j
                            name.startsWith("ANE") -> aneJ += j
                            name.startsWith("DRAM") -> dramJ += j
                        }
                    } else if (grp == "GPU Stats" && name == "GPUPH") {
                        val sc = MacApi.iorStateCount(it)
                        for (k in 0 until sc) {
                            val res = MacApi.iorStateResidency(it, k).toDouble()
                            val st = MacApi.cfToStr(MacApi.iorStateName(it, k), 32)
                            gpuAll += res
                            if (st != "OFF" && st != "IDLE" && st != "DOWN") gpuBusy += res
                        }
                    }
                }
                if (!haveGpuEnergy) gpuJ = gpu0J
                powerLast[0] = cpuJ / dt
                powerLast[1] = gpuJ / dt
                powerLast[2] = aneJ / dt
                powerLast[3] = dramJ / dt
                powerLast[4] = if (gpuAll > 0) 100 * gpuBusy / gpuAll else null
            } finally { MacApi.cfRelease(delta) }
        } finally { MacApi.cfRelease(prev) }
    }

    /** SMC power keys: PSTR whole system, PDBR (M1-M4) or PBwo (M5) display backlight. */
    private fun initSmc() {
        val sm = Smc.open() ?: return
        smcSys = sm.keyInfo(Smc.fourcc("PSTR"))
        for (k in arrayOf("PDBR", "PBwo")) {
            val inf = sm.keyInfo(Smc.fourcc(k))
            if (inf != null) {
                smcDispKey = Smc.fourcc(k)
                smcDisp = inf
                break
            }
        }
        smc = sm
    }

    private fun sampleSmc(s: Sample) {
        sysFromSmc = false
        val sm = smc ?: return
        smcSys?.let { inf ->
            sm.readFloat(Smc.fourcc("PSTR"), inf)?.let { w ->
                if (w > 0) {
                    s.setF(idPSys, 10, w.toDouble())
                    sysFromSmc = true
                }
            }
        }
        smcDisp?.let { inf -> sm.readFloat(smcDispKey, inf)?.let { w -> if (w >= 0) s.setF(idPDisp, 10, w.toDouble()) } }
    }

    private fun sampleGpuMem(s: Sample) {
        if (agx == 0) return
        val ps = MacApi.regCreateProperty(agx, kPerf)
        if (ps == 0L) return
        try {
            if (!MacApi.cfIsDict(ps)) return
            val used = dictI64(ps, kGin) ?: return
            val alloc = dictI64(ps, kGalloc) ?: return
            if (used < 0 || alloc <= 0) return
            s.set(idGmem, used shr 20)
            s.set(idGmemt, alloc shr 20)
        } finally { MacApi.cfRelease(ps) }
    }

    private fun sampleBattery(s: Sample) {
        if (batt == 0) return
        val t = MacApi.regCreateProperty(batt, kTelemetry)
        if (t != 0L) {
            if (MacApi.cfIsDict(t) && !sysFromSmc) {
                val mw = dictI64(t, kSysLoad)
                if (mw != null && mw > 0) s.setF(idPSys, 10, mw.toDouble() / 1000)
            }
            MacApi.cfRelease(t)
        }
        val cur = prop(kCurCap)
        val max = prop(kMaxCap)
        if (cur != null && max != null && max > 0) s.setF(idBatt, 1, 100 * cur.toDouble() / max.toDouble())
        prop(kExt)?.let { e -> s.set(idAc, e) }
    }

    private fun prop(key: Long): Long? {
        val p = MacApi.regCreateProperty(batt, key)
        if (p == 0L) return null
        try { return MacApi.cfToI64(p) } finally { MacApi.cfRelease(p) }
    }

    /** Fans from the SMC: F<n>Ac (actual rpm), F<n>Mn / F<n>Mx (limits). */
    private fun initFans() {
        val sm = smc ?: return
        var n = 0
        sm.keyInfo(Smc.fourcc("FNum"))?.let { inf -> n = clampUsize(sm.readValue(Smc.fourcc("FNum"), inf) ?: 0.0, MAX_FANS.toLong()).toInt() }
        for (i in 0 until minOf(n, MAX_FANS)) {
            val key = Smc.fourcc("F${i}Ac")
            val inf = sm.keyInfo(key) ?: continue
            if (!Smc.numericType(inf)) continue
            val k = nfans
            fanInfo[k] = inf
            fanIds[k] = reg.add("fan.$k", 1)
            for ((j, ch) in charArrayOf('x', 'n').withIndex()) {
                val lk = Smc.fourcc("F${i}M$ch")
                val li = sm.keyInfo(lk) ?: continue
                val v = sm.readValue(lk, li)
                if (j == 0) fanMax[k] = v else fanMin[k] = v
            }
            nfans++
        }
    }

    private fun readFans() {
        val sm = smc ?: return
        for (k in 0 until nfans) {
            // as Zig: the k-th fan found reads F<k>Ac
            val v = sm.readValue(Smc.fourcc("F${k}Ac"), fanInfo[k]!!)
            fanLast[k] = if (v != null && v >= 0 && v < 30000) v else null
        }
    }

    /** Battery power: + charging, - discharging (Voltage mV x Amperage mA). */
    private fun batteryWatts(): Double? {
        if (batt == 0) return null
        val v = prop(bVoltage) ?: return null
        val a = prop(bAmperage) ?: return null
        return v.toDouble() * a.toDouble() / 1e6
    }

    private fun battery(s: Sample): Sensors.Battery? {
        if (batt == 0) return null
        val b = Sensors.Battery()
        val cur = prop(kCurCap)
        val max = prop(kMaxCap)
        if (cur != null && max != null && max > 0) b.pct = 100 * cur.toDouble() / max.toDouble()
        b.cycles = prop(bCycles)?.toDouble()
        b.designCycles = prop(bDesignCycles)?.toDouble()
        prop(bVoltage)?.let { v -> b.volts = v.toDouble() / 1000 }
        prop(bAmperage)?.let { a -> b.amps = a.toDouble() / 1000 }
        if (b.volts != null && b.amps != null) b.watts = b.volts!! * b.amps!!
        val ext = (prop(kExt) ?: 0) != 0L
        val charging = (prop(bCharging) ?: 0) != 0L
        val full = (prop(bFull) ?: 0) != 0L
        b.state = if (charging) "charging" else if (full) "full" else if (ext) "on AC, not charging" else "discharging"
        val mins = if (charging) prop(bToFull) else if (!ext) prop(bToEmpty) else null
        if (mins != null && mins > 0 && mins < 65535) b.minutes = mins.toDouble()
        val dd = MacApi.regCreateProperty(batt, bData)
        if (dd != 0L) {
            if (MacApi.cfIsDict(dd)) {
                val design = dictI64(dd, bDesignCap)
                val raw = dictI64(dd, bRawMax) ?: dictI64(dd, bNominal)
                b.designMah = design?.toDouble()
                b.fullMah = raw?.toDouble()
                if (design != null && raw != null && design > 0) b.health = 100 * raw.toDouble() / design.toDouble()
            }
            MacApi.cfRelease(dd)
        }
        val ad = MacApi.regCreateProperty(batt, bAdapter)
        if (ad != 0L) {
            if (ext && MacApi.cfIsDict(ad)) b.adapterW = dictI64(ad, bWatts)?.toDouble()
            MacApi.cfRelease(ad)
        }
        // Intel Macs report Temperature in 0.01 C; Apple Silicon has the gas gauge sensor
        val t = prop(bTemp)
        if (t != null) b.temp = t.toDouble() / 100 else if (s.get(idT[3]) != MISSING) b.temp = s.get(idT[3]).toDouble()
        return b
    }

    /** Every SMC temperature, power, voltage and current key, once. */
    private fun enumerateSmc() {
        smcEnumerated = true
        val sm = smc ?: return
        val n = sm.keyCount()
        var i = 0L
        while (i < n && i < 8192) {
            val key = sm.keyAt(i)
            i++
            if (key == null) continue
            val kb = Smc.keyStr(key)
            val grp = Sensors.smcGroup(kb) ?: continue
            val inf = sm.keyInfo(key) ?: continue
            if (!Smc.numericType(inf)) continue
            val v = sm.readValue(key, inf) ?: continue
            val rail = kb[0] != 'T'
            if (!smcPlausible(kb[0], v)) continue
            smcList.add(SmcKey(key, inf, grp.group, grp.what, v, rail))
        }
        smcTempsNs = Os.monoNs()
    }

    /** Sensor rows for the sensors panel ('N'): SMC keys re-read in slices (40 temperatures, 8 rails per 4 s). */
    override fun sensorList(out: Buf, s: Sample) {
        if (!smcEnumerated) enumerateSmc()
        val now = Os.monoNs()
        if (usatSub(now, smcTempsNs) >= 4 * NS_PER_S) {
            smcTempsNs = now
            val sm = smc
            if (sm != null) {
                val n = smcList.size
                var temps = 0
                var rails = 0
                var i = 0
                while (i < n && temps < 40) {
                    i++
                    smcTcur = (smcTcur + 1) % n
                    val k = smcList[smcTcur]
                    if (k.rail) continue
                    k.value = sm.readValue(k.key, k.info)
                    temps++
                }
                i = 0
                while (i < n && rails < 8) {
                    i++
                    smcRcur = (smcRcur + 1) % n
                    val k = smcList[smcRcur]
                    if (!k.rail) continue
                    k.value = sm.readValue(k.key, k.info)
                    rails++
                }
            }
        }
        for (k in smcList) {
            val kb = Smc.keyStr(k.key)
            val label = if (k.what.isNotEmpty()) "${k.what} $kb" else kb
            val unit = when (kb[0]) { 'T' -> "C"; 'P' -> "W"; 'V' -> "V"; else -> "A" }
            val v = k.value?.let { x -> if (smcPlausible(kb[0], x)) x else null }
            Sensors.writeRow(out, k.group, label, unit, v, null)
        }
        for (k in 0 until nfans) Sensors.writeRow(out, "fans", "Fan ${k + 1}", "rpm", fanLast[k], fanMax[k])
        battery(s)?.write(out)
    }

    private fun readTemps() {
        if (!hid) return
        val sum = DoubleArray(4)
        val max = DoubleArray(4) { -1000.0 }
        val cnt = DoubleArray(4)
        for (t in temps) {
            val ev = MacApi.hidServiceCopyEvent(t.svc, 15, 0, 0)
            if (ev == 0L) continue
            val v = MacApi.hidEventFloat(ev, 15 shl 16)
            MacApi.cfRelease(ev)
            if (!plausibleTemp(v)) continue
            sum[t.kind] += v
            cnt[t.kind] += 1.0
            max[t.kind] = maxOf(max[t.kind], v)
        }
        // CPU: hottest die sensor; others: average
        for (k in 0 until 4) tempLast[k] = if (cnt[k] == 0.0) null else if (k == 0) max[k] else sum[k] / cnt[k]
    }

    private fun scanProcs(s: Sample) {
        val pids = Darwin.listAllPids()
        if (pids.isEmpty()) return
        val ag = LongArray(3)
        for (pid in pids) {
            val nm = MacApi.procName64(pid) ?: continue
            LinuxCollector.agentKind(nm)?.let { a -> ag[a]++ }
        }
        s.set(idProcs, pids.size.toLong())
        for (k in 0 until 3) s.set(idAg[k], ag[k])
    }

    /** Host description for clients (key=value lines). */
    override fun info(out: Buf) {
        out.str("os=macos\n")
        fs.info(out)
        out.str("cpu=$cpuName\ncores=$ncores\n")
        if (nE > 0) out.str("cores.e=$nE\n")
        val bt = Darwin.sysctlbyname("kern.boottime")
        if (bt != null && bt.size <= 16 && bt.size >= 8) {
            val sec = rdI64(bt, 0)
            if (sec > 0) out.str("boot=$sec\n")
        }
        if (ior) out.str("gpu.m0=$cpuName GPU\n")
        for (n in nets) {
            out.str("if.${n.name}=${n.kind}\n")
            ipv4Of(n.name)?.let { a -> out.str("addr.${n.name}=$a\n") }
        }
        if (!ior) out.str("note.power=IOReport unavailable\n")
        for (k in 0 until nfans) {
            out.str("fan.$k=Fan ${k + 1}\n")
            fanMax[k]?.let { x -> out.str("fan.$k.max=${zfmt(x, 0)}\n") }
        }
        if (smc != null || batt != 0) out.str("sensors=1\n")
    }
}

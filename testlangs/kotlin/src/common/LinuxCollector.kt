package vitals

// collect_linux.zig: the Linux sampler. /proc and /sys through files kept
// open and re-read with pread, NVML through NvmlLib, RAPL directly or through
// the vitals-rapl helper. Plain file I/O through Os, so the same code runs in
// the native Linux binary and in the JVM jar on Linux.

private const val MAX_CORES = 256
private const val MAX_ITEMS = 32
private const val RESCAN_NS = 60_000_000_000L
private const val SLOW_NS = 30_000_000_000L
private const val USER_HZ = 100
/** CPU frequency and per-core temperatures are read every 5 s and held. */
private const val MEDIUM_NS = 5_000_000_000L
private const val MAX_CORETEMPS = 128
/** NAME_MAX: any directory entry fits, so a stored name always compares equal to its source. */
private const val NAME_MAX = 255

private fun nameFits(s: String) = s.length <= NAME_MAX
private fun nameSet(s: String) = utf8Prefix(s, NAME_MAX)

private fun openOrNull(path: String): VFile? = try { Os.open(path, O.RDONLY) } catch (e: VErr) { null }

private class DiskState(val name: String, val r: Int, val w: Int, val u: Int) {
    var prev: LongArray? = null
    var seen = false
}

private class NetState(val name: String, val kind: String, val rx: Int, val tx: Int, val rxt: Int, val txt: Int) {
    var prev: LongArray? = null
    var seen = false
}

private class TempState(val name: String, val fd: VFile, val id: Int) {
    var last: Long? = null
}

private class AmdState {
    var dev = ""
    var apu = false
    var busy: VFile? = null
    var vram: VFile? = null
    var gtt: VFile? = null
    var power: VFile? = null
    var metrics: VFile? = null
    var vramTotal = 0L
    var gttTotal = 0L
    /** u vram vramt gtt gttt pw cpu soc gfx t */
    val ids = IntArray(10)
    var temp: VFile? = null
}

/** RAPL package and core energy, read directly or through the vitals-rapl helper. */
class Rapl {
    enum class Mode { none, direct, helper }

    var mode = Mode.none
    private val fds = arrayOfNulls<VFile>(2)
    val max = LongArray(2)
    private var child: Child? = null
    var legacy = false
    private val prev = arrayOfNulls<Long>(2)
    private var prevNs = 0L
    var problem = ""
    private val line = ByteArray(128)
    private val rb = ByteArray(32)

    fun init() {
        if (!Os.exists(ZONE_E[0])) {
            problem = "no RAPL powercap zone"
            return
        }
        for (i in 0 until 2) readSmall(ZONE_M[i], 32)?.let { max[i] = Parse.parseU64(it) ?: 0 }
        val f = openOrNull(ZONE_E[0])
        if (f != null) {
            val ok = try { preadFill(f, rb); true } catch (e: VErr) { false }
            if (ok) {
                fds[0] = f
                fds[1] = openOrNull(ZONE_E[1])
                mode = Mode.direct
                return
            }
            f.close()
        }
        spawnHelper()
    }

    private fun spawnHelper() {
        val paths = arrayOfNulls<String>(2)
        val exe = selfExePath()
        if (exe != null && exe.isNotEmpty()) {
            val e = if (exe.length > 1023) exe.substring(0, 1023) else exe
            val slash = e.lastIndexOf('/')
            if (slash >= 0) paths[0] = e.substring(0, slash) + "/vitals-rapl"
        }
        paths[1] = "/usr/local/bin/vitals-rapl"
        for (p in paths) {
            if (p == null || p.length >= 1023) continue
            if (!Os.isExecutable(p)) continue
            if (tryHelper(p)) return
        }
        problem = "RAPL is root-only; install vitals-rapl with cap_dac_read_search (see README)"
    }

    private fun tryHelper(path: String): Boolean {
        child = Os.spawn(listOf(path), emptyList()) ?: return false
        val first = readLine()
        if (first == null || Parse.parseU64(first) == null) {
            stopHelper()
            return false
        }
        // probe the extended request; a legacy helper answers with one number
        val resp = request()
        if (resp == null) {
            stopHelper()
            return false
        }
        legacy = Parse.fields(resp).size < 4
        mode = Mode.helper
        return true
    }

    private fun readLine(): String? {
        val c = child ?: return null
        var n = 0
        while (n < line.size) {
            val k = c.readTimeout(line, n, line.size - n, 500)
            if (k <= 0) return null
            n += k
            for (i in 0 until n) if (line[i].toInt() == '\n'.code) return bs(line, 0, i).trimSet(" \r")
        }
        return null
    }

    private fun request(): String? {
        val c = child ?: return null
        if (!c.write(REQ)) return null
        return readLine()
    }

    private fun stopHelper() {
        val c = child
        if (c != null) {
            c.closePipes()
            c.kill(SIGTERM)
            c.waitFor()
        }
        child = null
        mode = Mode.none
    }

    fun deinit() {
        if (mode == Mode.helper) stopHelper()
        for (f in fds) f?.close()
    }

    /** Current (pkg, core) energy counters in microjoules. */
    private fun read(): Array<Long?> {
        val out = arrayOfNulls<Long>(2)
        when (mode) {
            Mode.none -> {}
            Mode.direct -> for (i in 0 until 2) {
                val f = fds[i] ?: continue
                val n = try { preadFill(f, rb) } catch (e: VErr) { continue }
                out[i] = Parse.parseU64(bs(rb, 0, n).trimSet(" \n"))
            }
            Mode.helper -> {
                val resp = request()
                if (resp == null) {
                    stopHelper()
                    problem = "vitals-rapl helper stopped answering"
                    return out
                }
                return parseHelperReply(resp, legacy, max)
            }
        }
        return out
    }

    /** Watts for (pkg, core) since the previous call. */
    fun watts(nowNs: Long): Array<Double?> {
        val e = read()
        val out = arrayOfNulls<Double>(2)
        val dt = ufloat(nowNs - prevNs) / 1e9
        for (i in 0 until 2) {
            val cur = e[i]
            val p = prev[i]
            if (cur != null && p != null && dt > 0.05) {
                val d = Parse.wrapDelta(cur, p, max[i])
                out[i] = ufloat(d) / 1e6 / dt
            }
            prev[i] = e[i]
        }
        prevNs = nowNs
        return out
    }

    companion object {
        val ZONE_E = arrayOf("/sys/class/powercap/intel-rapl:0/energy_uj", "/sys/class/powercap/intel-rapl:0:0/energy_uj")
        val ZONE_M = arrayOf("/sys/class/powercap/intel-rapl:0/max_energy_range_uj", "/sys/class/powercap/intel-rapl:0:0/max_energy_range_uj")
        private val REQ = "z\n".toBytes()

        /**
         * "<pkg_uj> <core_uj> <pkg_max> <core_max>" ("-" if absent; a legacy
         * helper sends only pkg). Each token is read in place, so a missing
         * core max never takes the package's.
         */
        fun parseHelperReply(resp: String, legacy: Boolean, max: LongArray): Array<Long?> {
            val f = Parse.Fields(resp)
            val out = arrayOf(Parse.parseU64(f.next() ?: "-"), null)
            if (legacy) return out
            out[1] = Parse.parseU64(f.next() ?: "-")
            for (i in max.indices) {
                val v = Parse.parseU64(f.next() ?: "-")
                if (max[i] == 0L) max[i] = v ?: 0
            }
            return out
        }
    }
}

class LinuxCollector(val reg: Registry) : Collector {
    override val shared = Shared()

    private var buf = ByteArray(256 * 1024)
    private var coresPrev = Array(MAX_CORES) { LongArray(8) }
    private var coresCur = Array(MAX_CORES) { LongArray(8) }
    private var ncores = 0
    private var totalPrev: LongArray? = null
    private var forksPrev: Long? = null
    private var prevNs = 0L
    private val fdStat = openOrNull("/proc/stat")
    private val fdLoad = openOrNull("/proc/loadavg")
    private val fdMem = openOrNull("/proc/meminfo")
    private val fdVm = openOrNull("/proc/vmstat")
    private val fdDisk = openOrNull("/proc/diskstats")
    private val fdNet = openOrNull("/proc/net/dev")
    private val fdPsi = arrayOf(openOrNull("/proc/pressure/cpu"), openOrNull("/proc/pressure/memory"), openOrNull("/proc/pressure/io"))
    private val psiPrev = Array(3) { arrayOfNulls<Long>(2) }
    private var vmPrev: Parse.VmStat? = null
    private val fdArc = openOrNull("/proc/spl/kstat/zfs/arcstats")
    private var arcPrev: Parse.Arc? = null
    private val zram = ArrayList<VFile>()
    private val disks = ArrayList<DiskState>()
    private val nets = ArrayList<NetState>()
    private val temps = ArrayList<TempState>()
    private val amd = ArrayList<AmdState>()
    /** NVML, when an NVIDIA GPU is present (the job tracker reads per-process figures from it). */
    var nv: Nvml.Dev? = null
        private set
    private val nvIds = Array(Nvml.MAX_DEVS) { IntArray(12) }
    private val nvSlow = Array(Nvml.MAX_DEVS) { arrayOfNulls<Double>(3) }
    private var lastSlowDev = 0L
    private var nvPaged = 0L
    val rapl = Rapl()
    private var lastScan = 0L
    private var lastSlow = 0L
    val fs = Fs.Fs()
    private var cpuName = ""
    private var bootTime: Long? = null
    // CPU frequency: scaling_cur_freq per CPU (kHz), else /proc/cpuinfo
    private val freqFds = ArrayList<VFile>()
    private var fdCpuinfo: VFile? = null
    private var mhzLast: Double? = null
    private var lastMedium = 0L
    // Intel coretemp "Core K" sensors mapped to logical CPUs (t.c.N)
    private val ctFds = ArrayList<VFile>()
    private val ctLast = arrayOfNulls<Long>(MAX_CORETEMPS)
    private val ctOfCpu = IntArray(MAX_CORES) { -1 }
    private val ctIds = IntArray(MAX_CORES)
    private var ctScanned = false
    /** every hwmon reading: the sensors panel (on demand), t.board and fan.N */
    val hw = Sensors.Hwmon()
    private var boardId: Int? = null
    private val fanIds = IntArray(16)
    private val fanItems = IntArray(16)
    private var nfans = 0
    private var battId: Int? = null
    private val battBuf = ByteArray(2048)
    private val numBuf = ByteArray(64)
    private val metricsBuf = ByteArray(512)

    // fixed ids
    private var idCpu = 0; private var idUsr = 0; private var idSys = 0; private var idIow = 0; private var idNice = 0
    private var idLoad1 = 0; private var idLoad5 = 0; private var idLoad15 = 0; private var idMhz = 0
    private var idRun = 0; private var idBlk = 0; private var idForks = 0
    private val idPsi = IntArray(6)
    private var idMtotal = 0; private var idMavail = 0; private var idMused = 0; private var idMcache = 0
    private var idMfree = 0; private var idMwired = 0; private var idMapp = 0
    private var idSwused = 0; private var idSwtotal = 0; private var idSwin = 0; private var idSwout = 0; private var idMajflt = 0
    private var idZorig = 0; private var idZmem = 0; private var idArc = 0; private var idArchit = 0
    private var idPkg = 0; private var idCore = 0; private var idProcs = 0
    private val idAg = IntArray(3)
    private val coreIds = IntArray(MAX_CORES)

    init {
        registerFixed()
        readCpuName()
        openFreq()
        nv = Nvml.load()
        nv?.let { d ->
            d.read(0, true)
            nvPaged = Nvml.pageOutInitMemory()
            val names = arrayOf("u", "mu", "mem", "memt", "pw", "pl", "t", "sm", "mclk", "thr", "fan", "ps")
            val scales = longArrayOf(1, 1, 1, 1, 10, 1, 1, 1, 1, 1, 1, 1)
            for (i in 0 until d.n) for (k in names.indices) nvIds[i][k] = reg.add("g$i.${names[k]}", scales[k])
        }
        rapl.init()
        if (rapl.mode != Rapl.Mode.none) {
            idPkg = reg.add("p.pkg", 10)
            idCore = reg.add("p.core", 10)
        }
        rescan()
        lastScan = Os.monoNs()
    }

    override fun close() {
        rapl.deinit()
        hw.deinit()
    }

    private fun registerFixed() {
        val r = reg
        idCpu = r.add("cpu", 10)
        idUsr = r.add("cpu.usr", 1)
        idSys = r.add("cpu.sys", 1)
        idIow = r.add("cpu.iow", 1)
        idNice = r.add("cpu.nice", 1)
        idLoad1 = r.add("load1", 100)
        idLoad5 = r.add("load5", 100)
        idLoad15 = r.add("load15", 100)
        idRun = r.add("procs.run", 1)
        idBlk = r.add("procs.blk", 1)
        idForks = r.add("forks", 1)
        val pn = arrayOf("psi.cpu", "psi.cpu.f", "psi.mem", "psi.mem.f", "psi.io", "psi.io.f")
        for (i in pn.indices) idPsi[i] = r.add(pn[i], 1)
        idMtotal = r.add("mem.total", 1)
        idMavail = r.add("mem.avail", 1)
        idMused = r.add("mem.used", 1)
        idMcache = r.add("mem.cache", 1)
        idMfree = r.add("mem.free", 1)
        idMwired = r.add("mem.wired", 1)
        idMapp = r.add("mem.app", 1)
        idSwused = r.add("swap.used", 1)
        idSwtotal = r.add("swap.total", 1)
        idSwin = r.add("swap.in", 1)
        idSwout = r.add("swap.out", 1)
        idMajflt = r.add("majflt", 1)
        idProcs = r.add("procs", 1)
        idAg[0] = r.add("ag.claude", 1)
        idAg[1] = r.add("ag.codex", 1)
        idAg[2] = r.add("ag.node", 1)
        if (fdArc != null) {
            idArc = r.add("arc.size", 1)
            idArchit = r.add("arc.hit", 1)
        }
    }

    private fun openFreq() {
        for (i in 0 until MAX_CORES) {
            val f = openOrNull("/sys/devices/system/cpu/cpu$i/cpufreq/scaling_cur_freq") ?: break
            freqFds.add(f)
        }
        if (freqFds.isEmpty()) {
            fdCpuinfo = openOrNull("/proc/cpuinfo")
            if (fdCpuinfo == null) return
        }
        idMhz = reg.add("cpu.mhz", 1)
    }

    private fun readMhz(): Double? {
        if (freqFds.isNotEmpty()) {
            var sum = 0.0
            var n = 0
            for (f in freqFds) {
                val v = readNum(f) ?: continue
                sum += ufloat(v)
                n++
            }
            return if (n > 0) sum / n / 1000 else null
        }
        val text = readFd(fdCpuinfo) ?: return null
        return Parse.parseCpuinfoMhz(text)
    }

    /** Map coretemp "Core K" inputs of package P to the logical CPUs whose topology says (package P, core K). */
    private fun scanCoreTemps(hwName: String) {
        // package index from the device name "coretemp.P"
        var pkg = 0L
        val l = Os.readlink("/sys/class/hwmon/$hwName/device")
        if (l != null && l.isNotEmpty()) {
            val target = if (l.length > 128) l.substring(0, 128) else l
            val base = target.substring(target.lastIndexOf('/') + 1)
            val dot = base.lastIndexOf('.')
            if (dot >= 0) pkg = parseU32(base.substring(dot + 1)) ?: 0
        }
        var k = 1
        while (k < 256) {
            val label = readSmall("/sys/class/hwmon/$hwName/temp${k}_label", 32)
            if (label == null) {
                if (k > 2) break
                k++
                continue
            }
            val core = Parse.coreLabel(label)
            if (core == null) { k++; continue }
            if (ctFds.size == MAX_CORETEMPS) return
            val f = openOrNull("/sys/class/hwmon/$hwName/temp${k}_input")
            if (f == null) { k++; continue }
            val slot = ctFds.size
            ctFds.add(f)
            for (cpu in 0 until MAX_CORES) {
                val topo = Parse.readCpuTopo("/sys/devices/system/cpu", cpu) ?: break
                if (topo.core != core || topo.pkg != pkg) continue
                ctOfCpu[cpu] = slot
                ctIds[cpu] = reg.add("t.c.$cpu", 1)
            }
            k++
        }
    }

    private fun readCpuName() {
        openOrNull("/proc/stat")?.let { f ->
            // btime comes after the per-CPU and intr lines: read it whole
            try { readFd(f)?.let { bootTime = Parse.parseBtime(it) } } finally { f.close() }
        }
        val f = openOrNull("/proc/cpuinfo") ?: return
        val text = try { bs(buf, 0, preadFill(f, buf, 16384)) } catch (e: VErr) { return } finally { f.close() }
        for (line in text.split('\n')) {
            if (!line.startsWith("model name")) continue
            val colon = line.indexOf(':')
            if (colon < 0) continue
            cpuName = nameSet(cleanCpuName(line.substring(colon + 1).trimSet(" "), 48))
            return
        }
        cpuName = "CPU"
    }

    // ------------------------------------------------------------ discovery

    private fun rescan() {
        scanDisks()
        scanNets()
        scanTemps()
        ctScanned = true // coretemp inputs are fixed; map them once
        scanZram()
        scanAmd()
        scanSensors()
    }

    /** Board temperatures and chassis fans become series (t.board, fan.N); a battery gives batt.w. */
    private fun scanSensors() {
        hw.scan()
        hw.scanNs = Os.monoNs()
        nfans = 0
        for ((i, it) in hw.items.withIndex()) {
            if (it.board && boardId == null) boardId = reg.add("t.board", 1)
            if (it.kind == Sensors.Kind.fan && it.group == "fans" && nfans < fanIds.size) {
                fanIds[nfans] = reg.add("fan.$nfans", 1)
                fanItems[nfans] = i
                nfans++
            }
        }
        if (battId == null && Sensors.linuxBattery(battBuf) != null) battId = reg.add("batt.w", 10)
    }

    /** Sensor list for the sensors panel (docs/PROTOCOL.md, `N`). */
    override fun sensorList(out: Buf, s: Sample) {
        hw.refreshAll(Os.monoNs())
        hw.write(out)
        if (rapl.mode != Rapl.Mode.none) {
            Sensors.writeRow(out, "cpu", "CPU package", "W", sval(reg, s, idPkg), null)
            Sensors.writeRow(out, "cpu", "CPU cores", "W", sval(reg, s, idCore), null)
        }
        nv?.let { d ->
            for (i in 0 until d.n) {
                val ids = nvIds[i]
                val name = d.devName(i)
                Sensors.writeRow(out, "gpu", fit96("$name temperature", "GPU temperature"), "C", sval(reg, s, ids[6]), null)
                Sensors.writeRow(out, "gpu", fit96("$name fan", "GPU fan"), "%", sval(reg, s, ids[10]), 100.0)
                Sensors.writeRow(out, "gpu", fit96("$name power", "GPU power"), "W", sval(reg, s, ids[4]), sval(reg, s, ids[5]))
            }
        }
        for (a in amd) if (a.apu) {
            Sensors.writeRow(out, "power", "APU package", "W", sval(reg, s, a.ids[5]), null)
            Sensors.writeRow(out, "power", "APU CPU", "W", sval(reg, s, a.ids[6]), null)
            Sensors.writeRow(out, "power", "APU SoC", "W", sval(reg, s, a.ids[7]), null)
            Sensors.writeRow(out, "power", "APU GFX", "W", sval(reg, s, a.ids[8]), null)
        }
        Sensors.linuxBattery(battBuf)?.write(out)
    }

    private fun fit96(s: String, alt: String) = if (s.length > 96) alt else s

    private fun scanDisks() {
        val list = Os.listDir("/sys/block") ?: return
        for (d in disks) d.seen = false
        for (name in list) {
            var bad = false
            for (p in DISK_SKIP) if (name.startsWith(p)) bad = true
            if (bad || !nameFits(name)) continue
            if (!Os.exists("/sys/block/$name/device")) continue
            var d = findDisk(name)
            if (d == null) {
                if (disks.size == MAX_ITEMS) continue
                d = DiskState(nameSet(name), reg.add("d.$name.r", 1), reg.add("d.$name.w", 1), reg.add("d.$name.u", 1))
                disks.add(d)
            }
            d.seen = true
        }
    }

    private fun findDisk(name: String): DiskState? {
        for (d in disks) if (d.name == name) return d
        return null
    }

    private fun scanNets() {
        val list = Os.listDir("/sys/class/net") ?: return
        for (n in nets) n.seen = false
        for (name in list) {
            if (!nameFits(name)) continue
            val kind = if (name.startsWith("tailscale")) "tailscale"
            else if (name.startsWith("wg")) "vpn"
            else if (Os.exists("/sys/class/net/$name/device")) {
                val wireless = Os.exists("/sys/class/net/$name/wireless") || Os.exists("/sys/class/net/$name/phy80211")
                if (wireless) "wifi" else "ether"
            } else continue
            var n = findNet(name)
            if (n == null) {
                if (nets.size == MAX_ITEMS) continue
                n = NetState(nameSet(name), kind, reg.add("n.$name.rx", 1), reg.add("n.$name.tx", 1), reg.add("n.$name.rxtot", 1), reg.add("n.$name.txtot", 1))
                nets.add(n)
            }
            n.seen = true
        }
    }

    private fun findNet(name: String): NetState? {
        for (n in nets) if (n.name == name) return n
        return null
    }

    private fun addTemp(name: String, path: String) {
        if (!nameFits(name)) return
        for (t in temps) if (t.name == name) return
        if (temps.size == MAX_ITEMS) return
        val f = openOrNull(path) ?: return
        temps.add(TempState(nameSet(name), f, reg.add("t.$name", 1)))
    }

    private fun scanTemps() {
        val list = Os.listDir("/sys/class/hwmon") ?: return
        var nvmeN = 0
        for (hwName in list) {
            val name = readSmall("/sys/class/hwmon/$hwName/name", 64) ?: continue
            val input = "/sys/class/hwmon/$hwName/temp1_input"
            when (name) {
                "k10temp", "zenpower" -> addTemp("cpu", input)
                "coretemp" -> {
                    addTemp("cpu", input)
                    if (!ctScanned) scanCoreTemps(hwName)
                }
                "nvme" -> {
                    var devName = ""
                    val l = Os.readlink("/sys/class/hwmon/$hwName/device")
                    if (l != null && l.isNotEmpty()) {
                        val target = if (l.length > 256) l.substring(0, 256) else l
                        devName = target.substring(target.lastIndexOf('/') + 1)
                    }
                    val key = if (devName.startsWith("nvme")) devName else "nvme$nvmeN"
                    nvmeN++
                    addTemp(key, input)
                }
                "drivetemp" -> {
                    val bl = Os.listDir("/sys/class/hwmon/$hwName/device/block") ?: continue
                    val disk = bl.firstOrNull() ?: continue
                    if (disk.length > 48) continue
                    addTemp(disk, input)
                }
            }
        }
    }

    private fun scanZram() {
        if (zram.isNotEmpty()) return
        val list = Os.listDir("/sys/block") ?: return
        for (name in list) {
            if (!name.startsWith("zram") || zram.size == 8) continue
            zram.add(openOrNull("/sys/block/$name/mm_stat") ?: continue)
        }
        if (zram.isNotEmpty()) {
            idZorig = reg.add("zram.orig", 1)
            idZmem = reg.add("zram.mem", 1)
        }
    }

    private fun scanAmd() {
        if (amd.isNotEmpty()) return
        val list = Os.listDir("/sys/class/drm") ?: return
        for (card in list) {
            if (!card.startsWith("card") || card.indexOf('-') >= 0) continue
            if (amd.size == 4) break
            val vendor = readSmall("/sys/class/drm/$card/device/vendor", 64) ?: continue
            if (vendor != "0x1002") continue
            val dev = "/sys/class/drm/$card/device"
            if (dev.length > 128) continue
            val a = AmdState()
            a.dev = nameSet(dev)
            a.busy = openOrNull("$dev/gpu_busy_percent")
            a.vram = openOrNull("$dev/mem_info_vram_used")
            a.gtt = openOrNull("$dev/mem_info_gtt_used")
            a.metrics = openOrNull("$dev/gpu_metrics")
            readSmall("$dev/mem_info_vram_total", 64)?.let { a.vramTotal = Parse.parseU64(it) ?: 0 }
            readSmall("$dev/mem_info_gtt_total", 64)?.let { a.gttTotal = Parse.parseU64(it) ?: 0 }
            a.apu = !ult(2L shl 30, a.vramTotal)
            // hwmon power + temp
            val hdir = "$dev/hwmon"
            Os.listDir(hdir)?.firstOrNull()?.let { h ->
                a.power = openOrNull("$hdir/$h/power1_average") ?: openOrNull("$hdir/$h/power1_input")
                a.temp = openOrNull("$hdir/$h/temp1_input")
            }
            val i = amd.size
            val names = arrayOf("u", "vram", "vramt", "gtt", "gttt", "pw", "", "", "", "t")
            for (k in names.indices) {
                if (names[k].isEmpty()) continue
                a.ids[k] = reg.add("a$i.${names[k]}", if (k == 5) 10 else 1)
            }
            if (a.apu) {
                a.ids[5] = reg.add("p.apu", 10)
                a.ids[6] = reg.add("p.apu.cpu", 10)
                a.ids[7] = reg.add("p.apu.soc", 10)
                a.ids[8] = reg.add("p.apu.gfx", 10)
            }
            amd.add(a)
        }
    }

    // ------------------------------------------------------------ sampling

    /** Read a whole /proc or /sys file; the buffer grows (up to 64 MiB) rather than cutting a long file. */
    private fun readFd(f: VFile?): String? {
        if (f == null) return null
        while (true) {
            val n = try { preadFill(f, buf) } catch (e: VErr) { return null }
            if (n < buf.size || buf.size >= (64 shl 20)) return bs(buf, 0, n)
            buf = ByteArray(buf.size * 2)
        }
    }

    private fun readNum(f: VFile?): Long? {
        if (f == null) return null
        val n = try { preadFill(f, numBuf) } catch (e: VErr) { return null }
        return Parse.parseU64(bs(numBuf, 0, n).trimSet(" \n"))
    }

    private fun readSigned(f: VFile?): Long? {
        if (f == null) return null
        val n = try { preadFill(f, numBuf) } catch (e: VErr) { return null }
        return Parse.parseI64(bs(numBuf, 0, n))
    }

    private var pt = 0L
    private fun mark(slot: Int) {
        if (!profile) return
        val t = Os.monoNs()
        profNs[slot] += t - pt
        pt = t
    }

    private fun mib(kb: Long): Long = (usatAdd(kb, 512).toULong() / 1024UL).toLong()

    override fun sample(s: Sample) {
        val nowNs = Os.monoNs()
        pt = nowNs
        if (nowNs - lastScan >= RESCAN_NS) {
            try { rescan() } catch (e: VErr) {}
            lastScan = nowNs
        }
        val havePrev = prevNs != 0L
        val dt = if (havePrev) ufloat(nowNs - prevNs) / 1e9 else 0.0
        shared.dtS = dt
        // a failed /proc/stat read must not leave the last busy figure to be
        // counted again in job energy
        shared.busyUs = 0.0

        // CPU
        readFd(fdStat)?.let { text ->
            val st = Parse.parseStat(text, coresCur)
            if (st.ncores != ncores) {
                for (i in ncores until st.ncores) coreIds[i] = reg.add("c.$i", 1)
            }
            totalPrev?.let { p ->
                Parse.cpuSplit(p, st.total)?.let { sp ->
                    s.setF(idCpu, 10, sp.busy)
                    s.setF(idUsr, 1, sp.usr)
                    s.setF(idSys, 1, sp.sys)
                    s.setF(idIow, 1, sp.iow)
                    s.setF(idNice, 1, sp.nice)
                    var busyTicks = 0.0
                    for (k in 0 until 8) {
                        if (k == 3 || k == 4) continue
                        busyTicks += ufloat(usatSub(st.total[k], p[k]))
                    }
                    shared.busyUs = busyTicks * (1e6 / USER_HZ)
                }
            }
            if (st.ncores == ncores) {
                for (i in 0 until st.ncores) Parse.cpuSplit(coresPrev[i], coresCur[i])?.let { s.setF(coreIds[i], 1, it.busy) }
            }
            totalPrev = st.total
            ncores = st.ncores
            val t = coresPrev; coresPrev = coresCur; coresCur = t
            s.set(idRun, toI64(st.procsRunning))
            s.set(idBlk, toI64(st.procsBlocked))
            forksPrev?.let { fp -> if (dt > 0) s.setF(idForks, 1, Parse.sig(ufloat(usatSub(st.forks, fp)) / dt, 2)) }
            forksPrev = st.forks
        }
        readFd(fdLoad)?.let { text ->
            Parse.parseLoad(text)?.let { v ->
                s.setF(idLoad1, 100, v[0])
                s.setF(idLoad5, 100, v[1])
                s.setF(idLoad15, 100, v[2])
            }
        }
        mark(5)

        // PSI: % of the interval stalled (exact, from the total= counters)
        for (k in 0 until 3) {
            val text = readFd(fdPsi[k]) ?: continue
            val p = Parse.parsePressure(text)
            val cur = arrayOf(p.someUs, p.fullUs)
            for (j in 0 until 2) {
                val v = cur[j]
                val pv = psiPrev[k][j]
                if (v != null && pv != null && dt > 0) {
                    s.setF(idPsi[k * 2 + j], 1, minOf(100.0, ufloat(usatSub(v, pv)) / (dt * 1e4)))
                }
                psiPrev[k][j] = cur[j]
            }
        }

        mark(6)
        // memory
        var meminfo: Parse.MemInfo? = null
        readFd(fdMem)?.let { text ->
            val m = Parse.parseMeminfo(text)
            meminfo = m
            s.set(idMtotal, mib(m.total))
            s.set(idMavail, mib(m.available))
            s.set(idMused, mib(usatSub(m.total, m.available)))
            s.set(idMcache, mib(usatAdd(usatAdd(m.buffers, m.cached), m.sreclaimable)))
            s.set(idSwtotal, mib(m.swapTotal))
            s.set(idSwused, mib(usatSub(m.swapTotal, m.swapFree)))
            s.set(idMfree, mib(m.free))
            s.set(idMwired, mib(m.wired()))
        }
        readFd(fdVm)?.let { text ->
            val v = Parse.parseVmstat(text)
            val p = vmPrev
            if (p != null && dt > 0) {
                s.setF(idSwin, 1, Parse.sig(ufloat(usatSub(v.pswpin, p.pswpin)) / dt, 2))
                s.setF(idSwout, 1, Parse.sig(ufloat(usatSub(v.pswpout, p.pswpout)) / dt, 2))
                s.setF(idMajflt, 1, Parse.sig(ufloat(usatSub(v.pgmajfault, p.pgmajfault)) / dt, 2))
            }
            vmPrev = v
        }
        var zramKb = 0L
        if (zram.isNotEmpty()) {
            var orig = 0L
            var used = 0L
            for (f in zram) {
                val text = readFd(f) ?: continue
                val mm = Parse.parseMmStat(text) ?: continue
                orig = usatAdd(orig, mm[0])
                used = usatAdd(used, mm[2])
            }
            s.set(idZorig, orig ushr 20)
            s.set(idZmem, used ushr 20)
            zramKb = used ushr 10
        }
        // app = used - wired - compressed (zram), as macOS splits it
        meminfo?.let { m ->
            s.set(idMapp, (usatAdd(usatSub(usatSub(usatSub(m.total, m.available), m.wired()), zramKb), 512).toULong() / 1024UL).toLong())
        }
        if (fdArc != null) readFd(fdArc)?.let { text ->
            val a = Parse.parseArcstats(text)
            s.set(idArc, a.size ushr 20)
            arcPrev?.let { p ->
                val h = usatSub(a.hits, p.hits)
                val m = usatSub(a.misses, p.misses)
                if (usatAdd(h, m) != 0L) s.setF(idArchit, 1, 100 * ufloat(h) / ufloat(usatAdd(h, m)))
            }
            arcPrev = a
        }

        mark(7)
        // disks
        readFd(fdDisk)?.let { text ->
            Parse.diskstats(text) { d ->
                val ds = findDisk(d.name)
                if (ds != null && ds.seen) {
                    val p = ds.prev
                    if (p != null && dt > 0) {
                        s.setF(ds.r, 1, Parse.sig(ufloat(usatSub(d.rdSectors, p[0])) * 0.5 / dt, 2))
                        s.setF(ds.w, 1, Parse.sig(ufloat(usatSub(d.wrSectors, p[1])) * 0.5 / dt, 2))
                        s.setF(ds.u, 1, minOf(100.0, ufloat(usatSub(d.ioMs, p[2])) / 10 / dt))
                    }
                    ds.prev = longArrayOf(d.rdSectors, d.wrSectors, d.ioMs)
                }
            }
        }
        // network
        readFd(fdNet)?.let { text ->
            Parse.netdev(text) { n ->
                val ns = findNet(n.name)
                if (ns != null && ns.seen) {
                    val p = ns.prev
                    if (p != null && dt > 0 && !ult(n.rx, p[0]) && !ult(n.tx, p[1])) {
                        s.setF(ns.rx, 1, Parse.sig(ufloat(n.rx - p[0]) / 1024 / dt, 2))
                        s.setF(ns.tx, 1, Parse.sig(ufloat(n.tx - p[1]) / 1024 / dt, 2))
                    }
                    ns.prev = longArrayOf(n.rx, n.tx)
                    s.set(ns.rxt, n.rx ushr 20)
                    s.set(ns.txt, n.tx ushr 20)
                }
            }
        }
        mark(8)
        // temperatures (millidegrees): only the CPU sensor every sample; NVMe
        // and drive sensors issue device commands, so they refresh every 10 s
        val slowTick = nowNs - lastSlowDev >= 10_000_000_000L
        for (t in temps) {
            if (slowTick || t.last == null || t.name == "cpu") {
                readSigned(t.fd)?.let { v -> t.last = floorDiv(satAdd(v, 500), 1000) }
            }
            t.last?.let { s.set(t.id, it) }
        }
        val mediumTick = nowNs - lastMedium >= MEDIUM_NS
        if (mediumTick) {
            lastMedium = nowNs
            for (k in ctFds.indices) ctLast[k] = readSigned(ctFds[k])?.let { v -> floorDiv(satAdd(v, 500), 1000) }
            if (freqFds.isNotEmpty() || fdCpuinfo != null) mhzLast = readMhz()
        }
        if (ctFds.isNotEmpty()) for (cpu in 0 until minOf(ncores, MAX_CORES)) {
            val slot = ctOfCpu[cpu]
            if (slot < 0) continue
            ctLast[slot]?.let { s.set(ctIds[cpu], it) }
        }
        mhzLast?.let { s.setF(idMhz, 1, it) }

        if (slowTick) hw.refreshStored(nowNs)
        boardId?.let { bid -> hw.boardMax()?.let { v -> s.set(bid, zround(v).toLong()) } }
        for (k in 0 until nfans) hw.valueAt(fanItems[k])?.let { v -> s.set(fanIds[k], zround(v).toLong()) }
        battId?.let { bid -> Sensors.linuxBattery(battBuf)?.watts?.let { w -> s.setF(bid, 10, w) } }
        mark(0)
        // RAPL
        if (rapl.mode != Rapl.Mode.none) {
            val w = rapl.watts(nowNs)
            w[0]?.let { s.setF(idPkg, 10, it) }
            w[1]?.let { s.setF(idCore, 10, it) }
            shared.pkgW = w[0]
        }

        mark(1)
        // NVIDIA
        nv?.let { d ->
            for (i in 0 until d.n) {
                val g = d.read(i, slowTick)
                val ids = nvIds[i]
                // hold the slow fields between refreshes
                if (slowTick) {
                    nvSlow[i][0] = g.limitW
                    nvSlow[i][1] = g.fan?.let { ufloat(it) }
                    nvSlow[i][2] = g.pstate?.toDouble()
                } else {
                    g.limitW = nvSlow[i][0]
                    nvSlow[i][1]?.let { g.fan = it.toLong() }
                    nvSlow[i][2]?.let { g.pstate = it.toInt() }
                }
                g.util?.let { s.set(ids[0], it) }
                g.memUtil?.let { s.set(ids[1], it) }
                g.memUsed?.let { s.set(ids[2], it ushr 20) }
                g.memTotal?.let { s.set(ids[3], it ushr 20) }
                val pw = g.powerW
                pw?.let { s.setF(ids[4], 10, it) }
                shared.gpuW[i] = pw
                g.limitW?.let { s.setF(ids[5], 1, it) }
                g.temp?.let { s.set(ids[6], it) }
                g.smMhz?.let { s.set(ids[7], it) }
                g.memMhz?.let { s.set(ids[8], it) }
                g.reasons?.let { s.set(ids[9], it and 0x7fffffffL) }
                g.fan?.let { s.set(ids[10], it) }
                g.pstate?.let { s.set(ids[11], it.toLong()) }
            }
        }

        mark(2)
        // AMD
        for (a in amd) {
            readNum(a.busy)?.let { s.set(a.ids[0], toI64(it)) }
            readNum(a.vram)?.let { s.set(a.ids[1], it ushr 20) }
            s.set(a.ids[2], a.vramTotal ushr 20)
            readNum(a.gtt)?.let { s.set(a.ids[3], it ushr 20) }
            s.set(a.ids[4], a.gttTotal ushr 20)
            readSigned(a.temp)?.let { s.set(a.ids[9], floorDiv(satAdd(it, 500), 1000)) }
            var pw: Double? = null
            readNum(a.power)?.let { pw = ufloat(it) / 1e6 }
            val mf = a.metrics
            if (a.apu && mf != null) {
                val n = try { preadFill(mf, metricsBuf) } catch (e: VErr) { 0 }
                Parse.parseGpuMetricsV2(metricsBuf, n)?.let { sp ->
                    sp.socket?.let { pw = it }
                    s.setF(a.ids[6], 10, sp.cpu)
                    val gfx = sp.gfx
                    if (gfx != null) {
                        s.setF(a.ids[8], 10, gfx)
                        s.setF(a.ids[7], 10, maxOf(0.0, sp.soc - gfx))
                    } else s.setF(a.ids[7], 10, sp.soc)
                }
            }
            pw?.let { s.setF(a.ids[5], 10, it) }
        }

        mark(3)
        if (slowTick) lastSlowDev = nowNs
        fs.sample(reg, s, nowNs)
        // sparse: process and agent counts
        if (nowNs - lastSlow >= SLOW_NS) {
            lastSlow = nowNs
            scanProcs(s)
        }
        mark(4)
        prevNs = nowNs
    }

    private fun scanProcs(s: Sample) {
        val list = Os.listDir("/proc") ?: return
        var total = 0L
        val ag = LongArray(3)
        for (name in list) {
            if (name.isEmpty() || name[0] !in '0'..'9') continue
            total++
            if (name.length > 50) continue
            val comm = readSmall("/proc/$name/comm", 32) ?: continue
            agentKind(comm)?.let { ag[it]++ }
        }
        s.set(idProcs, total)
        for (k in 0 until 3) s.set(idAg[k], ag[k])
    }

    /** Host description for clients (key=value lines; docs/PROTOCOL.md). */
    override fun info(out: Buf) {
        out.str("os=linux\n")
        fs.info(out)
        out.str("cpu=$cpuName\ncores=$ncores\n")
        bootTime?.let { out.str("boot=$it\n") }
        nv?.let { d -> for (i in 0 until d.n) out.str("gpu.g$i=${d.devName(i)}\n") }
        for ((i, a) in amd.withIndex()) out.str("gpu.a$i=${if (a.apu) "Radeon (integrated)" else "Radeon"}\n")
        if (nets.isNotEmpty()) {
            val addrs = Os.ipv4Addrs()
            for (n in nets) {
                out.str("if.${n.name}=${n.kind}\n")
                addrs.firstOrNull { it.first == n.name }?.let { out.str("addr.${n.name}=${it.second}\n") }
            }
        }
        if (rapl.problem.isNotEmpty() && rapl.mode == Rapl.Mode.none) out.str("note.rapl=${rapl.problem}\n")
        if (rapl.mode == Rapl.Mode.helper) out.str(if (rapl.legacy) "rapl=helper-legacy\n" else "rapl=helper\n")
        if (rapl.mode == Rapl.Mode.direct) out.str("rapl=direct\n")
        for (k in 0 until nfans) {
            val it = hw.items[fanItems[k]]
            out.str("fan.$k=${it.labelStr()}\n")
            it.max?.let { x -> out.str("fan.$k.max=${zfmt(x, 0)}\n") }
        }
        out.str("sensors=1\n")
        if (nvPaged > 0) out.str("nvml_paged_kib=${nvPaged / 1024}\n")
    }

    companion object {
        private val DISK_SKIP = arrayOf("loop", "ram", "zram", "dm-", "md", "sr", "fd", "nbd")

        /** bench-sample: per-phase wall time (ns) when `profile` is on. */
        var profile = false
        val profNs = LongArray(12)
        val profNames = listOf("temps", "rapl", "nvml", "amd", "procs", "stat", "psi", "mem", "disk+net")

        /** A sample value in real units, or null. */
        fun sval(reg: Registry, s: Sample, id: Int): Double? {
            if (id >= reg.count()) return null
            val v = s.get(id)
            if (v == MISSING) return null
            return v.toDouble() / reg.get(id).scale.toDouble()
        }

        /** Agent process classification from comm: 0 claude, 1 codex, 2 node. */
        fun agentKind(comm: String): Int? {
            if (comm == "claude") return 0
            // Claude Code's native binary is named after its version (e.g. 2.1.3)
            var dots = 0
            var ok = comm.isNotEmpty()
            for (ch in comm) {
                if (ch == '.') dots++ else if (ch !in '0'..'9') ok = false
            }
            if (ok && dots == 2) return 0
            if (comm == "codex") return 1
            if (comm == "node" || comm.startsWith("node-")) return 2
            return null
        }

        /** "AMD Ryzen 5 5600X 6-Core Processor" -> "Ryzen 5 5600X 6-Core" (at most `outLen` bytes). */
        fun cleanCpuName(raw: String, outLen: Int): String {
            val junk = arrayOf("AMD ", "Intel(R) ", "Core(TM) ", "(R)", "(TM)", " Processor", " CPU", " with Radeon Graphics")
            val tmp = StringBuilder()
            var i = 0
            outer@ while (i < raw.length) {
                for (j in junk) if (raw.startsWith(j, i)) {
                    i += j.length
                    continue@outer
                }
                if (tmp.length < 256) tmp.append(raw[i])
                i++
            }
            var n = tmp.length
            // cut at tmp's end: drop a trailing partial UTF-8 sequence
            if (n == 256) {
                while (n > 0 && (tmp[n - 1].code and 0xC0) == 0x80) n--
                if (n > 0 && tmp[n - 1].code >= 0xC0) n--
            }
            val out = StringBuilder()
            var words = 0
            for (w in tmp.substring(0, n).split(' ')) {
                if (w.isEmpty()) continue
                if (words == 4) break
                if (out.isNotEmpty() && out.length < outLen) out.append(' ')
                out.append(utf8Prefix(w, outLen - out.length))
                words++
            }
            return out.toString()
        }
    }
}

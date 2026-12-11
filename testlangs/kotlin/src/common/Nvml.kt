package vitals

// nvml.zig: the NVIDIA Management Library (no process is ever spawned).
// Every symbol is optional except init/count/handle. The library itself is
// reached through NvmlLib (dlopen on native, FFM on the JVM).

object Nvml {
    const val MAX_DEVS = 8
    /** room for per-process answers (Zig's 256-entry buffers in jobs.zig) */
    const val MAX_PROCS = 256

    // scratch layout (NvmlLib out-parameters)
    private const val OUT = 0
    private const val NAME = 64
    private const val NAME_LEN = 96
    private const val PROCS = 256
    private const val PINFO = 24 // nvmlProcessInfo_t (v2/v3)
    private const val PUTIL = PROCS + MAX_PROCS * PINFO
    private const val PUSZ = 32 // nvmlProcessUtilizationSample_t

    class Stats {
        var util: Long? = null
        var memUtil: Long? = null
        var memUsed: Long? = null
        var memTotal: Long? = null
        var powerW: Double? = null
        var limitW: Double? = null
        var temp: Long? = null
        var smMhz: Long? = null
        var memMhz: Long? = null
        var reasons: Long? = null
        var fan: Long? = null
        var pstate: Int? = null
        var energyMj: Long? = null
    }

    internal class Fns(val lib: NvmlLib) {
        var init = -1; var shutdown = -1; var count = -1; var handle = -1; var name = -1; var util = -1
        var mem = -1; var power = -1; var limit = -1; var temp = -1; var clock = -1; var reasons = -1
        var fan = -1; var pstate = -1; var energy = -1; var compute = -1; var graphics = -1; var putil = -1
    }

    private class NoNvml : Exception()

    /**
     * Load NVML and list its devices. Without a usable device (the library
     * is installed but there is no NVIDIA GPU, or init fails) NVML is shut
     * down and unloaded again: its init leaves ~18 MiB resident.
     */
    fun load(): Dev? {
        // no NVIDIA kernel driver: nvmlInit would fail, and it loads libcuda
        // first, which stays mapped after dlclose
        if (!driverLoaded("/proc/driver/nvidia/version")) return null
        val lib = nvmlOpen("libnvidia-ml.so.1") ?: return null
        val f = Fns(lib)
        var inited = false
        try {
            return loadFrom(f) { inited = true }
        } catch (e: NoNvml) {
            if (inited && f.shutdown >= 0) lib.call0(f.shutdown)
            lib.close()
            return null
        }
    }

    private fun loadFrom(f: Fns, onInit: () -> Unit): Dev {
        val l = f.lib
        f.init = l.sym("nvmlInit_v2").also { if (it < 0) throw NoNvml() }
        f.count = l.sym("nvmlDeviceGetCount_v2").also { if (it < 0) throw NoNvml() }
        f.handle = l.sym("nvmlDeviceGetHandleByIndex_v2").also { if (it < 0) throw NoNvml() }
        f.shutdown = l.sym("nvmlShutdown")
        f.name = l.sym("nvmlDeviceGetName")
        f.util = l.sym("nvmlDeviceGetUtilizationRates")
        f.mem = l.sym("nvmlDeviceGetMemoryInfo")
        f.power = l.sym("nvmlDeviceGetPowerUsage")
        f.limit = l.sym("nvmlDeviceGetEnforcedPowerLimit")
        f.temp = l.sym("nvmlDeviceGetTemperature")
        f.clock = l.sym("nvmlDeviceGetClockInfo")
        f.reasons = l.sym("nvmlDeviceGetCurrentClocksEventReasons").let { if (it >= 0) it else l.sym("nvmlDeviceGetCurrentClocksThrottleReasons") }
        f.fan = l.sym("nvmlDeviceGetFanSpeed")
        f.pstate = l.sym("nvmlDeviceGetPerformanceState")
        f.energy = l.sym("nvmlDeviceGetTotalEnergyConsumption")
        f.compute = l.sym("nvmlDeviceGetComputeRunningProcesses_v3").let { if (it >= 0) it else l.sym("nvmlDeviceGetComputeRunningProcesses_v2") }
        f.graphics = l.sym("nvmlDeviceGetGraphicsRunningProcesses_v3").let { if (it >= 0) it else l.sym("nvmlDeviceGetGraphicsRunningProcesses_v2") }
        f.putil = l.sym("nvmlDeviceGetProcessUtilization")
        if (l.call0(f.init) != 0) throw NoNvml()
        onInit()
        val self = Dev(f)
        l.setI32(OUT, 0)
        if (l.callP(f.count, OUT) != 0) throw NoNvml()
        val count = l.getI32(OUT).toLong() and 0xffffffffL
        var i = 0L
        while (i < count && self.n < MAX_DEVS) {
            l.setI64(OUT, 0)
            val hr = l.callUP(f.handle, i.toInt(), OUT)
            i++
            if (hr != 0) continue
            val h = l.getI64(OUT)
            self.devs[self.n] = h
            var name = "NVIDIA GPU"
            if (f.name >= 0) {
                l.fill(NAME, NAME_LEN, 0)
                if (l.callDPU(f.name, h, NAME, NAME_LEN) == 0) {
                    val b = l.bytes(NAME, NAME_LEN)
                    var z = 0
                    while (z < b.size && b[z].toInt() != 0) z++
                    name = bs(b, 0, z)
                }
            }
            name = strip(strip(name, "NVIDIA "), "GeForce ")
            self.names[self.n] = utf8Prefix(name, 63)
            self.n++
        }
        if (self.n == 0) throw NoNvml()
        return self
    }

    /**
     * nvmlInit touches ~18 MiB of libnvidia-ml's .bss and never reads it
     * again. Ask the kernel to page those anonymous mappings out
     * (MADV_PAGEOUT, Linux 5.4+). Without swap this is a no-op.
     */
    fun pageOutInitMemory(): Long {
        if (!Os.isLinux) return 0
        // read the whole map: a cut table could end in the middle of the NVIDIA mappings
        val maps = readText("/proc/self/maps", 64L shl 20) ?: return 0
        var prevNv = false
        var total = 0L
        for (l in maps.split('\n')) {
            val sp = l.indexOf(' ')
            val range = if (sp >= 0) l.substring(0, sp) else l
            val path = mapsPath(l)
            val dash = range.indexOf('-')
            if (dash < 0) continue
            val lo = range.substring(0, dash).toULongOrNull(16) ?: continue
            val hi = range.substring(dash + 1).toULongOrNull(16) ?: continue
            if (path.isEmpty() && prevNv && hi - lo >= (1UL shl 20)) {
                if (lMadvise(lo.toLong(), (hi - lo).toLong(), 21)) total += (hi - lo).toLong()
            }
            prevNv = path.contains("libnvidia-ml") || path.contains("libcuda")
        }
        return total
    }

    private fun driverLoaded(path: String): Boolean {
        if (!Os.isLinux) return true
        return Os.exists(path)
    }

    /** The path of a /proc/self/maps line: everything after the five fields, spaces included. */
    fun mapsPath(line: String): String {
        var i = 0
        repeat(5) {
            while (i < line.length && line[i] == ' ') i++
            while (i < line.length && line[i] != ' ') i++
        }
        while (i < line.length && line[i] == ' ') i++
        return line.substring(i)
    }

    private fun strip(s: String, prefix: String): String = if (s.startsWith(prefix)) s.substring(prefix.length) else s

    /** A loaded NVML with its devices (Zig's Nvml struct). */
    class Dev internal constructor(internal val fns: Fns) {
        private val lib = fns.lib
        val devs = LongArray(MAX_DEVS)
        val names = Array(MAX_DEVS) { "" }
        var n = 0
        private val lastPutilTs = LongArray(MAX_DEVS)
        /** processes(): pid and VRAM bytes */
        val procPid = LongArray(MAX_PROCS)
        val procMem = LongArray(MAX_PROCS)
        /** processUtil(): pid, timestamp, SM % */
        val utilPid = LongArray(MAX_PROCS)
        val utilTs = LongArray(MAX_PROCS)
        val utilSm = LongArray(MAX_PROCS)

        fun devName(i: Int): String = names[i]

        private fun u32(off: Int) = lib.getI32(off).toLong() and 0xffffffffL

        /**
         * Read device i. `slow` also reads the rarely changing, expensive fields
         * (fan, limit, pstate); the energy counter is never read per sample.
         */
        fun read(i: Int, slow: Boolean): Stats {
            val f = fns
            val l = lib
            val h = devs[i]
            val s = Stats()
            if (f.util >= 0 && l.callDP(f.util, h, OUT) == 0) {
                s.util = u32(OUT)
                s.memUtil = u32(OUT + 4)
            }
            if (f.mem >= 0 && l.callDP(f.mem, h, OUT) == 0) {
                s.memTotal = l.getI64(OUT)
                s.memUsed = l.getI64(OUT + 16)
            }
            if (f.power >= 0 && l.callDP(f.power, h, OUT) == 0) s.powerW = u32(OUT).toDouble() / 1000
            if (slow && f.limit >= 0 && l.callDP(f.limit, h, OUT) == 0) s.limitW = u32(OUT).toDouble() / 1000
            if (f.temp >= 0 && l.callDIP(f.temp, h, 0, OUT) == 0) s.temp = u32(OUT)
            if (f.clock >= 0) {
                if (l.callDIP(f.clock, h, 1, OUT) == 0) s.smMhz = u32(OUT) // NVML_CLOCK_SM
                if (l.callDIP(f.clock, h, 2, OUT) == 0) s.memMhz = u32(OUT) // NVML_CLOCK_MEM
            }
            if (f.reasons >= 0) {
                l.setI64(OUT, 0)
                if (l.callDP(f.reasons, h, OUT) == 0) s.reasons = l.getI64(OUT)
            }
            if (slow) {
                if (f.fan >= 0 && l.callDP(f.fan, h, OUT) == 0) s.fan = u32(OUT)
                if (f.pstate >= 0) {
                    l.setI32(OUT, 0)
                    if (l.callDP(f.pstate, h, OUT) == 0) s.pstate = l.getI32(OUT)
                }
            }
            return s
        }

        /** Processes using device i (compute and graphics) into procPid/procMem (at most `max`); the count. */
        fun processes(i: Int, max: Int = MAX_PROCS): Int {
            val f = fns
            val l = lib
            var n = 0
            for (fi in intArrayOf(f.compute, f.graphics)) {
                if (fi < 0) continue
                val room = max - n
                l.setI32(OUT, room)
                // trust the driver's count only up to the room it was given
                if (room > 0 && l.callDPP(fi, devs[i], OUT, PROCS + n * PINFO) == 0) {
                    val cnt = minOf(u32(OUT), room.toLong()).toInt()
                    for (k in n until n + cnt) {
                        procPid[k] = u32(PROCS + k * PINFO)
                        procMem[k] = l.getI64(PROCS + k * PINFO + 8)
                    }
                    n += cnt
                }
            }
            return n
        }

        /** Per-process SM utilization samples since the previous call into utilPid/utilTs/utilSm; the count. */
        fun processUtil(i: Int, max: Int = MAX_PROCS): Int {
            val f = fns
            val l = lib
            if (f.putil < 0) return 0
            l.setI32(OUT, max)
            val r = l.callDPPL(f.putil, devs[i], PUTIL, OUT, lastPutilTs[i])
            if (r != 0) return 0
            val cnt = minOf(u32(OUT), max.toLong()).toInt()
            var newest = lastPutilTs[i]
            for (k in 0 until cnt) {
                val o = PUTIL + k * PUSZ
                utilPid[k] = u32(o)
                utilTs[k] = l.getI64(o + 8)
                utilSm[k] = u32(o + 16)
                newest = umax(newest, utilTs[k])
            }
            lastPutilTs[i] = newest
            return cnt
        }
    }
}

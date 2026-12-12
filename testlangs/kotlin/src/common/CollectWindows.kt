package vitals

import kotlin.math.exp

// Windows collector, modeled on src/collect/windows.rs and testlangs/csharp/src/CollectWindows.cs
// (Win32 and Native APIs via WinApi: no WMI, no PDH, no administrator rights).

class WindowsCollector(private val reg: Registry) : Collector {
    override val shared = Shared()

    private val idCpu = reg.add("cpu", 10)
    private val idUsr = reg.add("cpu.usr", 1)
    private val idSys = reg.add("cpu.sys", 1)
    private val idLoad1 = reg.add("load1", 100)
    private val idLoad5 = reg.add("load5", 100)
    private val idLoad15 = reg.add("load15", 100)
    private val idRun = reg.add("procs.run", 1)
    private val idMtotal = reg.add("mem.total", 1)
    private val idMavail = reg.add("mem.avail", 1)
    private val idMused = reg.add("mem.used", 1)
    private val idMcache = reg.add("mem.cache", 1)
    private val idMfree = reg.add("mem.free", 1)
    private val idMwired = reg.add("mem.wired", 1)
    private val idMapp = reg.add("mem.app", 1)
    private val idSwused = reg.add("swap.used", 1)
    private val idSwtotal = reg.add("swap.total", 1)
    private val idProcs = reg.add("procs", 1)
    private val idAg = intArrayOf(reg.add("ag.claude", 1), reg.add("ag.codex", 1), reg.add("ag.node", 1))
    private val idCmax = reg.add("cpu.max", 10)
    private val idCbusy = reg.add("cpu.nbusy", 1)
    private val idMhz = reg.add("cpu.mhz", 1)
    private val battIds: IntArray?

    private val coreIds = ArrayList<Int>()
    private var prevCpu: LongArray? = null
    private var ncores = 0
    private var prevNs = 0L

    private class Disk(
        val name: String,
        val handle: Long,
        val idR: Int,
        val idW: Int,
        val idU: Int,
    ) {
        var havePrev = false
        var prevR = 0L
        var prevW = 0L
        var prevIdle = 0L
        var prevQuery = 0L
    }

    private class NetIf(
        val luid: Long,
        val index: Int,
        val name: String,
        val kind: String,
        val idRx: Int,
        val idTx: Int,
        val idRxTot: Int,
        val idTxTot: Int,
    ) {
        var havePrev = false
        var prevRx = 0L
        var prevTx = 0L
        var seen = false
    }

    private val disks = ArrayList<Disk>()
    private val nets = ArrayList<NetIf>()
    private val diskOut = LongArray(4)
    private val netOut = LongArray(2)
    private var lastScan = 0L
    private var lastMedium: Long? = null
    private var mhzLast: Double? = null
    private val fs = Fs.Fs()
    private val cpuName: String
    private val boot: Long

    private var load: DoubleArray? = null
    private var lastLoad: Long? = null
    private val busy = ArrayList<Double>()

    init {
        boot = Os.now() - (WinApi.tickCountMs() ushr 0) / 1000L
        val rawCpu = WinApi.cpuName()
        cpuName = if (rawCpu.isNullOrEmpty()) "CPU" else LinuxCollector.cleanCpuName(rawCpu, 128)
        val batt = WinApi.battery()
        battIds = if (batt != null && batt[1] != 128 && batt[1] != 255) {
            intArrayOf(reg.add("batt", 1), reg.add("ac", 1), reg.add("batt.min", 1))
        } else null
        scanDisks()
        lastScan = Os.monoNs()
    }

    override fun close() {
        for (d in disks) {
            if (d.handle != 0L) WinApi.diskClose(d.handle)
        }
        disks.clear()
    }

    private fun scanDisks() {
        for (n in 0 until MAX_DISKS) {
            val name = "disk$n"
            if (disks.any { it.name == name }) continue
            val h = WinApi.diskOpen(n)
            if (h == 0L) continue
            if (!WinApi.diskPerf(h, diskOut)) {
                WinApi.diskClose(h)
                continue
            }
            disks.add(
                Disk(
                    name = name,
                    handle = h,
                    idR = reg.add("d.$name.r", 1),
                    idW = reg.add("d.$name.w", 1),
                    idU = reg.add("d.$name.u", 1),
                ),
            )
        }
    }

    override fun sample(s: Sample) {
        val nowNs = Os.monoNs()
        val rescan = usatSub(nowNs, lastScan) >= RESCAN_NS
        if (rescan) {
            scanDisks()
            lastScan = nowNs
        }
        val dt = if (prevNs != 0L) usatSub(nowNs, prevNs).toDouble() / 1e9 else 0.0
        shared.dtS = dt
        sampleCpu(s)
        val ll = lastLoad
        if (ll == null || usatSub(nowNs, ll) >= LOAD_NS) {
            val ldt = if (ll != null) usatSub(nowNs, ll).toDouble() / 1e9 else 0.0
            lastLoad = nowNs
            sampleProcs(s, ldt)
        }
        load?.let { ld ->
            s.setF(idLoad1, 100, ld[0])
            s.setF(idLoad5, 100, ld[1])
            s.setF(idLoad15, 100, ld[2])
        }
        sampleMem(s)
        sampleDisks(s, dt)
        sampleNets(s, dt, rescan || prevNs == 0L)
        val lm = lastMedium
        if (lm == null || usatSub(nowNs, lm) >= MEDIUM_NS) {
            lastMedium = nowNs
            mhzLast = WinApi.cpuMhz(maxOf(ncores, 1))
        }
        mhzLast?.let { s.setF(idMhz, 1, it) }
        sampleBattery(s)
        fs.sample(reg, s, nowNs)
        prevNs = nowNs
    }

    private fun sampleCpu(s: Sample) {
        shared.busyUs = 0.0
        val cur = WinApi.cpuTimes(MAX_CORES) ?: return
        val n = cur.size / 3
        if (n <= 0) return
        while (coreIds.size < n) coreIds.add(reg.add("c.${coreIds.size}", 1))
        val prev = prevCpu
        if (prev != null && prev.size == cur.size) {
            var tot = 0L
            var idle = 0L
            var user = 0L
            busy.clear()
            for (i in 0 until n) {
                val base = i * 3
                val di = maxOf(cur[base] - prev[base], 0L)
                val dk = maxOf(cur[base + 1] - prev[base + 1], 0L)
                val du = maxOf(cur[base + 2] - prev[base + 2], 0L)
                val t = dk + du // KernelTime includes IdleTime
                tot += t
                val im = minOf(di, t)
                idle += im
                user += du
                if (t > 0L) {
                    val b = 100.0 * (t - im).toDouble() / t.toDouble()
                    s.setF(coreIds[i], 1, b)
                    busy.add(b)
                }
            }
            if (tot > 0L) {
                val b = (tot - idle).toDouble()
                s.setF(idCpu, 10, 100.0 * b / tot.toDouble())
                s.setF(idUsr, 1, 100.0 * user.toDouble() / tot.toDouble())
                s.setF(idSys, 1, 100.0 * maxOf(b - user.toDouble(), 0.0) / tot.toDouble())
                shared.busyUs = b / 10.0
            }
            if (busy.isNotEmpty()) {
                var mx = 0.0
                var nb = 0L
                for (v in busy) {
                    if (v > mx) mx = v
                    if (v >= 50.0) nb++
                }
                s.setF(idCmax, 10, mx)
                s.set(idCbusy, nb)
            }
        }
        ncores = n
        prevCpu = cur
    }

    private fun sampleProcs(s: Sample, dt: Double) {
        val procs = WinApi.scanProcs() ?: return
        var run = 0L
        var ag0 = 0L
        var ag1 = 0L
        var ag2 = 0L
        for (p in procs) {
            run += p.runnable
            var lower = p.name.lowercase()
            if (lower.endsWith(".exe")) lower = lower.substring(0, lower.length - 4)
            when (LinuxCollector.agentKind(lower)) {
                0 -> ag0++
                1 -> ag1++
                2 -> ag2++
            }
        }
        s.set(idProcs, procs.size.toLong())
        s.set(idRun, run)
        s.set(idAg[0], ag0)
        s.set(idAg[1], ag1)
        s.set(idAg[2], ag2)
        val r = run.toDouble()
        val ld = load
        if (ld == null) {
            load = doubleArrayOf(r, r, r)
        } else if (dt > 0.0) {
            damp(ld, r, dt)
        }
    }

    private fun mib(b: Long): Long =
        if (b < 0L) (b ushr 20) else ((b + (1L shl 19)) ushr 20)

    private fun sampleMem(s: Sample) {
        val m = WinApi.memInfo() ?: return
        val totalPhys = m[0]
        val availPhys = m[1]
        if (totalPhys > 0L) {
            val used = usatSub(totalPhys, availPhys)
            s.set(idMtotal, mib(totalPhys))
            s.set(idMavail, mib(availPhys))
            s.set(idMused, mib(used))
            val page = m[2]
            if (page > 0L) {
                val wired = m[3] * page
                val cache = m[4] * page
                s.set(idMwired, mib(wired))
                s.set(idMcache, mib(cache))
                s.set(idMfree, mib(usatSub(availPhys, cache)))
                s.set(idMapp, mib(usatSub(used, wired)))
            }
        }
        if (m[5] >= 0L) {
            s.set(idSwtotal, mib(m[5]))
            s.set(idSwused, mib(m[6]))
        }
    }

    private fun sampleDisks(s: Sample, dt: Double) {
        for (d in disks) {
            if (!WinApi.diskPerf(d.handle, diskOut)) continue
            val curR = diskOut[0]
            val curW = diskOut[1]
            val curIdle = diskOut[2]
            val curQuery = diskOut[3]
            if (d.havePrev && dt > 0.0) {
                s.setF(d.idR, 1, usatSub(curR, d.prevR).toDouble() / 1024.0 / dt)
                s.setF(d.idW, 1, usatSub(curW, d.prevW).toDouble() / 1024.0 / dt)
                val q = usatSub(curQuery, d.prevQuery)
                if (q > 0L) {
                    val idle = minOf(usatSub(curIdle, d.prevIdle), q)
                    s.setF(d.idU, 1, 100.0 * (q - idle).toDouble() / q.toDouble())
                }
            }
            d.prevR = curR
            d.prevW = curW
            d.prevIdle = curIdle
            d.prevQuery = curQuery
            d.havePrev = true
        }
    }

    private fun sampleNets(s: Sample, dt: Double, rescan: Boolean) {
        if (rescan) scanNets()
        for (n in nets) {
            n.seen = WinApi.netEntry(n.luid, netOut)
            if (!n.seen) {
                n.havePrev = false
                continue
            }
            val inOct = netOut[0]
            val outOct = netOut[1]
            if (n.havePrev && dt > 0.0) {
                s.setF(n.idRx, 1, usatSub(inOct, n.prevRx).toDouble() / 1024.0 / dt)
                s.setF(n.idTx, 1, usatSub(outOct, n.prevTx).toDouble() / 1024.0 / dt)
            }
            s.set(n.idRxTot, inOct ushr 20)
            s.set(n.idTxTot, outOct ushr 20)
            n.prevRx = inOct
            n.prevTx = outOct
            n.havePrev = true
        }
    }

    private fun scanNets() {
        for (r in WinApi.netTable()) {
            if (nets.size >= MAX_NETS) break
            if (nets.any { it.luid == r.luid }) continue
            val hw = (r.flags and 1) != 0
            val filter = (r.flags and 2) != 0
            val kind = when {
                r.alias.startsWith("tailscale", ignoreCase = true) -> "tailscale"
                !hw || filter -> continue
                r.type == 71 -> "wifi"
                r.type == 6 -> "ether"
                else -> continue
            }
            var name = netName(r.alias)
            if (nets.any { it.name == name }) name = "$name-${r.index}"
            nets.add(
                NetIf(
                    luid = r.luid,
                    index = r.index,
                    name = name,
                    kind = kind,
                    idRx = reg.add("n.$name.rx", 1),
                    idTx = reg.add("n.$name.tx", 1),
                    idRxTot = reg.add("n.$name.rxtot", 1),
                    idTxTot = reg.add("n.$name.txtot", 1),
                ),
            )
        }
    }

    private fun sampleBattery(s: Sample) {
        val ids = battIds ?: return
        val ps = WinApi.battery() ?: return
        val ac = ps[0]
        val pct = ps[2]
        val life = ps[3]
        if (pct in 0..100) s.set(ids[0], pct.toLong())
        if (ac in 0..1) s.set(ids[1], ac.toLong())
        if (life != -1 && ac == 0) s.set(ids[2], (life.toLong() and 0xffffffffL) / 60L)
    }

    override fun sensorList(out: Buf, s: Sample) {}

    override fun info(out: Buf) {
        out.str("os=windows\n")
        fs.info(out)
        out.str("cpu=$cpuName\ncores=$ncores\nboot=$boot\n")
        val addrs = WinApi.ipv4ByIndex()
        for (n in nets) {
            if (!n.seen) continue
            out.str("if.${n.name}=${n.kind}\n")
            val ip = addrs.firstOrNull { it.first == n.index }?.second
            if (ip != null) out.str("addr.${n.name}=$ip\n")
        }
    }

    companion object {
        private const val MAX_CORES = 1024
        private const val MAX_DISKS = 16
        private const val MAX_NETS = 16
        private const val RESCAN_NS = 60_000_000_000L
        private const val MEDIUM_NS = 5_000_000_000L
        private const val LOAD_NS = 5_000_000_000L

        /** "Ethernet 2" -> "ethernet-2": series names keep [a-z0-9_.-]. */
        fun netName(alias: String): String {
            val sb = StringBuilder(alias.length)
            for (c in alias) {
                when {
                    c in 'A'..'Z' -> sb.append((c.code + 32).toChar())
                    c in 'a'..'z' || c in '0'..'9' || c == '_' || c == '-' -> sb.append(c)
                    sb.isNotEmpty() && sb[sb.length - 1] != '-' -> sb.append('-')
                }
            }
            val t = sb.toString().trim('-')
            return if (t.isEmpty()) "if" else utf8Prefix(t, 32)
        }

        /** Exponentially damped moving averages (1, 5, 15 min) as Unix kernels keep them. */
        fun damp(load: DoubleArray, n: Double, dt: Double) {
            val periods = doubleArrayOf(60.0, 300.0, 900.0)
            for (i in 0..2) {
                val e = exp(-dt / periods[i])
                load[i] = load[i] * e + n * (1.0 - e)
            }
        }
    }
}

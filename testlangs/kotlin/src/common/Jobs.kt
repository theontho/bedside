package vitals

// jobs.zig: per-job tracking for agent-coord leases.
//
// Linux (cgroup v2), every 2 s: discover agent-coord job cgroups under the
// user manager, map them to leases from agent-coord's state.json (read-only),
// and sample cpu.stat, memory.current/peak, io.stat, pressure and NVML
// per-process VRAM/SM. macOS (no cgroups): walk each lease's process tree
// from its `pid` in one KERN_PROC_ALL snapshot, summing proc_pid_rusage.
// Series go to jobs/<day>.vjs in 5-minute blocks; a summary line goes to
// jobs/<YYYY-MM>.jsonl when the job ends (docs/FORMAT.md, "Job files").

object Jobs {
    const val INTERVAL: Long = 2
    /** 5 minutes per block */
    const val BLOCK_SLOTS = 150
    private const val GPU_EVERY: Long = 10
    private const val MAX_JOBS = 64

    val seriesNames = listOf("cpu", "cpu.sys", "mem", "io.r", "io.w", "psi.cpu", "psi.mem", "psi.io", "vram", "sm", "w")
    val seriesScales = longArrayOf(100, 100, 1, 1, 1, 1, 1, 1, 1, 1, 10)
    private const val S_CPU = 0
    private const val S_CPU_SYS = 1
    private const val S_MEM = 2
    private const val S_IO_R = 3
    private const val S_IO_W = 4
    private const val S_PSI_CPU = 5
    private const val S_VRAM = 8
    private const val S_SM = 9
    private const val S_W = 10
    private const val NS = 11
    private const val I32_MIN = Int.MIN_VALUE

    /** NAME_MAX: a unit name always fits whole; longer values are cut on a UTF-8 boundary. */
    private const val STR_MAX = 255
    fun strFits(v: String) = v.length <= STR_MAX
    fun strSet(v: String) = utf8Prefix(v, STR_MAX)

    /** Job tracking is off in the daemon's config. */
    const val MSG_OFF = "job tracking is off on this host (jobs = false in its vitals config)"
    /** The daemon predates job tracking on this OS (no `jobs` info key). */
    const val MSG_OLD = "this host's vitals daemon does not track agent-coord jobs (an older version)"
    /** No agent-coord state on the host: agent-coord is optional. */
    const val MSG_NO_AGENT_COORD = "agent-coord not found on this host (no state.json): no jobs to track"

    class Lease {
        var id = ""
        /** macOS: root of the job's process tree (0: none) */
        var pid = 0L
        var agent = ""
        var label = ""
        var repo = ""
        var runUnit = ""
        var unit = ""
        var cores = 0.0
        var mem = 0.0
        var gpuLock = false
        var locks = ""
        var granted = 0.0
    }

    class Job(val lease: Lease, var start: Long, val seenStart: Long, var lastSeen: Long) {
        var unit = ""
        /** cpu.stat memory.current memory.peak io.stat cpu/mem/io.pressure cgroup.procs */
        val fds = arrayOfNulls<VFile>(8)
        var prevCpu: Parse.CpuStat? = null
        var prevIo: LongArray? = null
        val prevPsi = arrayOfNulls<Long>(3)
        var prevNs = 0L
        // last absolute readings (kept after the cgroup disappears)
        var cpu = Parse.CpuStat()
        var io = longArrayOf(0, 0)
        val psiUs = LongArray(3)
        val psiBase = arrayOfNulls<Long>(3)
        var cpuBase: Parse.CpuStat? = null
        var ioBase: LongArray? = null
        var memPeak = 0L
        var memSum = 0.0
        var memN = 0L
        var coresMax = 0.0
        /** cores in 0.25 steps */
        val hist = LongArray(256)
        var vramPeak = 0L
        var smSum = 0.0
        var smN = 0L
        var gpuActiveS = 0.0
        var eCpuJ = 0.0
        var eGpuJ = 0.0
        // GPU readings of the current tick
        var vramNow = 0L
        var smNow = 0.0
        var smSeen = false
        var cpuDeltaUs = 0.0
        // current block
        var blockStart = 0L
        val block = Array(NS) { IntArray(BLOCK_SLOTS) }
        var blockUsed = false
        // last values for live view
        val last = LongArray(NS) { MISSING }
        /** cores, last 2 minutes */
        val spark = FloatArray(60) { Float.NaN }
        var sparkHead = 0
        var alive = true
        // macOS: the lease's process tree
        var tree: Tree? = null
        var treeRoot = 0
        /** the root's start time (µs), 0 until seen */
        var treeStart = 0L
        /** tree CPU (ns) from before the grant */
        val lifeBase = longArrayOf(0, 0)
        /** energy counter (nJ) at the previous tick (macOS, measured) */
        var prevE: Long? = null

        fun clearBlock(start: Long) {
            blockStart = start
            for (col in block) col.fill(I32_MIN)
            blockUsed = false
        }
    }

    // ------------------------------------------------------------ macOS process trees

    /** One process of the system process table (macOS KERN_PROC_ALL). */
    class ProcEntry(val pid: Int, val ppid: Int, val startUs: Long)

    /** Cumulative counters of one process (proc_pid_rusage): CPU ns (own and reaped children), disk bytes, energy nJ, footprint now. */
    class Usage(
        var u: Long = 0, var s: Long = 0, var cu: Long = 0, var cs: Long = 0, var rd: Long = 0, var wr: Long = 0,
        var e: Long = 0, var mem: Long = 0, var hasE: Boolean = false,
    ) {
        fun copy() = Usage(u, s, cu, cs, rd, wr, e, mem, hasE)
    }

    fun interface UsageReader {
        fun read(pid: Int): Usage?
    }

    class Member(val pid: Int, val ppid: Int, val startUs: Long) {
        var use = Usage()
        // CPU already counted for vanished children that the parent's reaped
        // child time has not absorbed yet
        var credU = 0L
        var credS = 0L
        var readOk = false
    }

    const val MAX_MEMBERS = 4096

    /** A lease's process tree: its members at the last tick and monotonic totals. */
    class Tree {
        var members = ArrayList<Member>()
        var next = ArrayList<Member>()
        var u = 0L
        var s = 0L
        var rd = 0L
        var wr = 0L
        var e = 0L
        var mem = 0L
        var hasE = false

        private fun byPid(list: List<Member>, pid: Int): Member? {
            var lo = 0
            var hi = list.size
            while (lo < hi) {
                val mid = (lo + hi) / 2
                if (list[mid].pid < pid) lo = mid + 1 else hi = mid
            }
            return if (lo < list.size && list[lo].pid == pid) list[lo] else null
        }

        private fun findIn(list: List<Member>, pid: Int, startUs: Long): Member? {
            val m = byPid(list, pid) ?: return null
            return if (m.startUs == startUs) m else null
        }

        /**
         * Walk the tree of `root` in `procs` (sorted by ppid, then pid) and add
         * what its members used since the last call. False: the root is gone
         * (or its pid now names another process).
         */
        fun sample(procs: List<ProcEntry>, root: Int, rootStartUs: Long, reader: UsageReader): Boolean {
            val re = procs.firstOrNull { it.pid == root } ?: return false
            if (re.startUs != rootStartUs) return false
            next.clear()
            next.add(Member(re.pid, re.ppid, re.startUs))
            var k = 0
            while (k < next.size) {
                val pid = next[k].pid
                var lo = 0
                var hi = procs.size
                while (lo < hi) {
                    val mid = (lo + hi) / 2
                    if (procs[mid].ppid < pid) lo = mid + 1 else hi = mid
                }
                var i = lo
                while (i < procs.size && procs[i].ppid == pid) {
                    val ch = procs[i]
                    i++
                    if (ch.pid == pid || ch.pid <= 0) continue
                    if (next.size >= MAX_MEMBERS) break
                    next.add(Member(ch.pid, ch.ppid, ch.startUs))
                }
                k++
            }
            next.sortBy { it.pid }
            for (m in next) {
                val u = reader.read(m.pid)
                if (u != null) {
                    m.use = u
                    m.readOk = true
                } else findIn(members, m.pid, m.startUs)?.let { o ->
                    // unreadable now: keep the last counters
                    m.use = o.use.copy()
                    m.use.mem = 0
                }
            }
            // members that vanished: their counted CPU goes to the parent's credit
            for (o in members) {
                if (findIn(next, o.pid, o.startUs) != null) continue
                byPid(next, o.ppid)?.let { p ->
                    p.credU = usatAdd(p.credU, usatAdd(usatAdd(o.use.u, o.use.cu), o.credU))
                    p.credS = usatAdd(p.credS, usatAdd(usatAdd(o.use.s, o.use.cs), o.credS))
                }
            }
            var mem = 0L
            var hasE = false
            for (m in next) {
                val o = findIn(members, m.pid, m.startUs) ?: Member(m.pid, m.ppid, m.startUs)
                var dcu = usatSub(m.use.cu, o.use.cu)
                var cred = usatAdd(o.credU, m.credU)
                var take = umin(dcu, cred)
                dcu -= take
                m.credU = cred - take
                u = usatAdd(u, usatAdd(usatSub(m.use.u, o.use.u), dcu))
                var dcs = usatSub(m.use.cs, o.use.cs)
                cred = usatAdd(o.credS, m.credS)
                take = umin(dcs, cred)
                dcs -= take
                m.credS = cred - take
                s = usatAdd(s, usatAdd(usatSub(m.use.s, o.use.s), dcs))
                rd = usatAdd(rd, usatSub(m.use.rd, o.use.rd))
                wr = usatAdd(wr, usatSub(m.use.wr, o.use.wr))
                e = usatAdd(e, usatSub(m.use.e, o.use.e))
                if (m.readOk) mem = usatAdd(mem, m.use.mem)
                hasE = hasE || m.use.hasE
            }
            this.mem = mem
            this.hasE = hasE
            val t = members; members = next; next = t
            return true
        }
    }

    /** The process table (macOS): one KERN_PROC_ALL snapshot, sorted by ppid then pid. */
    private class ProcTable {
        val procs = ArrayList<ProcEntry>()

        fun has(pid: Int): Boolean = procs.any { it.pid == pid }

        // struct kinfo_proc (LP64): 648 bytes; p_starttime at 0, p_pid at 40, e_ppid at 560
        fun load(): Boolean {
            if (!Os.isMacos) return false
            procs.clear()
            val raw = Darwin.sysctl(intArrayOf(1, 14, 0)) ?: return false
            val n = raw.size / KP_SIZE
            for (i in 0 until n) {
                val o = i * KP_SIZE
                val sec = rdI64(raw, o)
                val usec = rdI32(raw, o + 8)
                val start = maxOf(sec, 0) * 1_000_000 + maxOf(usec, 0)
                procs.add(ProcEntry(rdI32(raw, o + 40), rdI32(raw, o + 560), start))
            }
            procs.sortWith { a, b -> if (a.ppid != b.ppid) a.ppid.compareTo(b.ppid) else a.pid.compareTo(b.pid) }
            return true
        }

        companion object { const val KP_SIZE = 648 }
    }

    /** proc_pid_rusage reader (macOS): v6 for energy, v4 before macOS 14. */
    private class RusageReader : UsageReader {
        var tbNum = 1L
        var tbDen = 1L
        var v6Ok = false

        override fun read(pid: Int): Usage? {
            if (!Os.isMacos) return null
            var v6 = true
            var ri = Darwin.procPidRusage(pid, 6)
            if (ri == null) {
                v6 = false
                if (v6Ok) return null
                ri = Darwin.procPidRusage(pid, 4) ?: return null
            }
            if (v6) v6Ok = true
            fun f(i: Int): Long = if (16 + 8 * i + 8 <= ri.size) rdI64(ri, 16 + 8 * i) else 0
            fun t(v: Long): Long = (usatMul(v, tbNum).toULong() / tbDen.toULong()).toLong()
            return Usage(
                u = t(f(0)), s = t(f(1)), cu = t(f(10)), cs = t(f(11)),
                rd = f(16), wr = f(17), e = if (v6) f(40) else 0, mem = f(7), hasE = v6,
            )
        }
    }

    /** Per-phase thread CPU time for `vitals bench-jobs`. */
    val profNs = LongArray(8)
    val profNames = listOf("leases", "discover", "cgroups", "nvml", "files", "other", "nv.procs", "nv.util")
    private var pt = 0L
    private fun mark(slot: Int) {
        val n = Os.threadCpuNs()
        profNs[slot] += n - pt
        pt = n
    }

    class Tracker(val cfg: Config, @Suppress("UNUSED_PARAMETER") col: Collector) {
        val jobs = ArrayList<Job>()
        val leases = ArrayList<Lease>()
        private var stateMtime = 0L
        private var stateCheckedNs = 0L
        // accumulated machine energy since the last job tick
        private var accBusyUs = 0.0
        private var accPkgJ = 0.0
        private var accPkgKnown = false
        private val accGpuJ = DoubleArray(Nvml.MAX_DEVS)
        private var lastGpuQuery = 0L
        private var lastPersist = 0L
        private var lastRetention = 0L
        val jobsDir: String = "${cfg.dataDir}/jobs"
        private val scratch = Codec.Scratch()
        private var restored = false
        private val table = ProcTable()
        private val reader = RusageReader()
        private val rbuf = ByteArray(4096)

        init {
            mkdirp(jobsDir)
            if (Os.isMacos) {
                val tb = Darwin.machTimebase()
                if (tb != null && tb[1] > 0) {
                    reader.tbNum = tb[0]
                    reader.tbDen = tb[1]
                }
            }
        }

        fun close() {
            persist(Os.now())
            for (j in jobs) {
                flushBlock(j)
                closeJob(j)
            }
        }

        // ------------------------------------------------------------ agent-coord state

        /** Re-read the leases from state.json if it changed (rate-limited). */
        private fun refreshLeases(force: Boolean) {
            val nowNs = Os.monoNs()
            if (!force && nowNs - stateCheckedNs < 60_000_000_000L) return
            stateCheckedNs = nowNs
            val path = "${cfg.agentCoordDir}/state.json"
            if (path.length >= 1023) return
            val mt = Os.mtimeNs(path) ?: return
            if (mt == stateMtime) return
            val data = try { bs(Os.readFile(path, 64L shl 20)) } catch (e: VErr) { return }
            val slice = leasesSlice(data) ?: return
            val parsed = Json.parseOrNull(slice) as? JVal.Arr ?: return
            leases.clear()
            for (x in parsed.items) {
                val o = x as? JVal.Obj ?: continue
                val l = Lease()
                l.id = strSet(jstr(o.get("id")))
                l.agent = strSet(jstr(o.get("agent")))
                l.label = strSet(jstr(o.get("label")))
                val pid = jnum(o.get("pid"))
                l.pid = if (pid >= 1 && pid <= Int.MAX_VALUE.toDouble()) pid.toLong() else 0
                l.repo = strSet(jstr(o.get("repo")))
                l.runUnit = strSet(jstr(o.get("run_unit")))
                l.unit = strSet(jstr(o.get("unit")))
                l.cores = jnum(o.get("cores"))
                l.mem = jnum(o.get("mem"))
                l.granted = jnum(o.get("granted"))
                (o.get("locks") as? JVal.Arr)?.let { lk ->
                    val sb = StringBuilder()
                    for (item in lk.items) {
                        val s = (item as? JVal.Str)?.s ?: continue
                        if (s == "gpu") l.gpuLock = true
                        val w = (if (sb.isNotEmpty()) "," else "") + s
                        if (sb.length + w.length > 96) break
                        sb.append(w)
                    }
                    l.locks = strSet(sb.toString())
                }
                if (l.id.isNotEmpty()) leases.add(l)
            }
            stateMtime = mt
        }

        private fun findLease(id: String): Lease? = leases.firstOrNull { it.id == id }

        private fun findLeaseByUnit(unit: String): Lease? = leases.firstOrNull {
            (it.runUnit.isNotEmpty() && it.runUnit == unit) || (it.unit.isNotEmpty() && it.unit == unit)
        }

        // ------------------------------------------------------------ discovery

        private fun findJob(unit: String): Job? = jobs.firstOrNull { it.unit == unit }

        private fun discover(now: Long) {
            val slices = Os.listDir(cfg.cgroupRoot) ?: return
            for (sliceName in slices) {
                if (!sliceName.endsWith(".slice")) continue
                val sdir = "${cfg.cgroupRoot}/$sliceName"
                if (sdir.length > 1024) continue
                val units = Os.listDir(sdir) ?: continue
                for (unit in units) {
                    val isScope = unit.startsWith("agent-coord-L") && unit.endsWith(".scope")
                    val isService = unit.endsWith(".service") && unit != "agent-coord.service"
                    if (!isScope && !isService) continue
                    if (!strFits(unit)) continue
                    val found = findJob(unit)
                    if (found != null) {
                        found.lastSeen = now
                        continue
                    }
                    val lease: Lease
                    if (isScope) {
                        val rest = unit.substring("agent-coord-".length)
                        val dash = rest.indexOf('-').let { if (it < 0) rest.length else it }
                        val id = rest.substring(0, dash)
                        lease = findLease(id) ?: run {
                            refreshLeases(true)
                            findLease(id) ?: Lease().also { it.id = strSet(id) }
                        }
                    } else {
                        lease = findLeaseByUnit(unit) ?: continue
                    }
                    if (jobs.size >= MAX_JOBS) return
                    val cdir = "$sdir/$unit"
                    if (cdir.length > 1024) continue
                    addJob(lease, unit, cdir, now)
                }
            }
        }

        private fun addJob(lease: Lease, unit: String, cdir: String, now: Long) {
            // a restarted managed unit keeps its lease: reuse the finished entry
            for (j in jobs) {
                if (j.lease.id == lease.id && lease.id.isNotEmpty()) {
                    closeJob(j)
                    j.unit = strSet(unit)
                    j.alive = true
                    j.prevCpu = null
                    j.prevIo = null
                    j.prevPsi.fill(null)
                    j.cpuBase = null
                    j.ioBase = null
                    j.psiBase.fill(null)
                    openFds(j, cdir)
                    return
                }
            }
            val j = Job(lease, grantTime(lease.granted, now), now, now)
            j.unit = strSet(unit)
            j.clearBlock(now - floorMod(now, INTERVAL))
            openFds(j, cdir)
            jobs.add(j)
            restore(j)
        }

        private fun openFds(j: Job, cdir: String) {
            val files = arrayOf("cpu.stat", "memory.current", "memory.peak", "io.stat", "cpu.pressure", "memory.pressure", "io.pressure", "cgroup.procs")
            for (i in files.indices) {
                val p = "$cdir/${files[i]}"
                j.fds[i] = if (p.length >= 1023) null else try { Os.open(p, O.RDONLY) } catch (e: VErr) { null }
            }
        }

        private fun closeJob(j: Job) {
            for (i in j.fds.indices) {
                j.fds[i]?.close()
                j.fds[i] = null
            }
        }

        // ------------------------------------------------------------ sampling

        /** Called every daemon tick (1 s); samples jobs every 2 s. */
        fun tick(now: Long, col: Collector) {
            val sh = col.shared
            accBusyUs += sh.busyUs
            sh.pkgW?.let { w ->
                accPkgJ += w * sh.dtS
                accPkgKnown = true
            }
            for (i in 0 until Nvml.MAX_DEVS) sh.gpuW[i]?.let { w -> accGpuJ[i] += w * sh.dtS }
            if (floorMod(now, INTERVAL) != 0L) return
            if (!restored) restored = true
            pt = Os.threadCpuNs()
            if (Os.isMacos) {
                accBusyUs = 0.0
                accPkgJ = 0.0
                accPkgKnown = false
                accGpuJ.fill(0.0)
                tickTrees(now)
                endTick(now)
                return
            }
            refreshLeases(false)
            mark(0)
            discover(now)
            mark(1)
            val nowNs = Os.monoNs()
            // per-job cgroup counters
            var totalJobCpu = 0.0
            for (j in jobs) {
                if (!j.alive) continue
                sampleJob(j, nowNs)
                totalJobCpu += j.cpuDeltaUs
            }
            mark(2)
            sampleGpu(col, now)
            mark(3)
            // energy apportioning
            val busy = maxOf(accBusyUs, totalJobCpu)
            var smTotal = 0.0
            var lockHolders = 0
            for (j in jobs) {
                if (!j.alive) continue
                if (j.smSeen) smTotal += j.smNow
                if (j.lease.gpuLock) lockHolders++
            }
            var gpuJ = 0.0
            for (x in accGpuJ) gpuJ += x
            for (j in jobs) {
                if (!j.alive) continue
                var ej = 0.0
                if (accPkgKnown && busy > 0) ej = accPkgJ * (j.cpuDeltaUs / busy)
                var eg = 0.0
                if (smTotal > 0) eg = gpuJ * (j.smNow / smTotal)
                else if (lockHolders > 0 && j.lease.gpuLock) eg = gpuJ / lockHolders
                j.eCpuJ += ej
                j.eGpuJ += eg
                val w = (ej + eg) / INTERVAL
                record(j, now, S_W, satI64(zround(w * 10)))
                if (j.vramNow != 0L || j.smSeen) {
                    record(j, now, S_VRAM, j.vramNow ushr 20)
                    record(j, now, S_SM, satI64(zround(j.smNow)))
                }
            }
            accBusyUs = 0.0
            accPkgJ = 0.0
            accPkgKnown = false
            accGpuJ.fill(0.0)
            endTick(now)
        }

        /** Drop finished jobs (summary line), persist and apply retention. */
        private fun endTick(now: Long) {
            var i = 0
            while (i < jobs.size) {
                val j = jobs[i]
                if (!j.alive && now - j.lastSeen > 10) {
                    finish(j, now)
                    // swapRemove
                    val lastJ = jobs.removeAt(jobs.size - 1)
                    if (i < jobs.size) jobs[i] = lastJ
                } else i++
            }
            mark(5)
            if (now - lastPersist >= 60) {
                persist(now)
                lastPersist = now
            }
            if (now - lastRetention >= 86400) {
                retention(now)
                lastRetention = now
            }
            mark(4)
        }

        // ------------------------------------------------------------ macOS trees

        private fun tickTrees(now: Long) {
            refreshLeases(true)
            mark(0)
            for (j in jobs) j.alive = false
            var wantNew = false
            for (l in leases) {
                if (l.pid <= 0) continue
                val j = jobOfLease(l.id)
                if (j == null) {
                    wantNew = true
                    continue
                }
                if (j.treeRoot.toLong() != l.pid) restartTree(j, l)
                j.alive = true
            }
            var any = wantNew
            for (j in jobs) any = any || j.alive
            if (!any) return
            if (!table.load()) return
            mark(1)
            // a lease becomes a job once its process is seen
            if (wantNew) for (l in leases) {
                if (l.pid <= 0 || jobOfLease(l.id) != null) continue
                if (jobs.size >= MAX_JOBS) break
                if (!table.has(l.pid.toInt())) continue
                addTreeJob(l, now)
            }
            val nowNs = Os.monoNs()
            for (j in jobs) {
                if (!j.alive) continue
                sampleTree(j, now, nowNs)
            }
            mark(2)
        }

        private fun jobOfLease(id: String): Job? = jobs.firstOrNull { it.lease.id == id }

        private fun treeUnit(l: Lease): String {
            if (l.runUnit.isNotEmpty()) return strSet(l.runUnit)
            if (l.unit.isNotEmpty()) return strSet(l.unit)
            return "pid-${l.pid}"
        }

        private fun addTreeJob(l: Lease, now: Long) {
            val j = Job(l, grantTime(l.granted, now), now, now)
            j.tree = Tree()
            j.treeRoot = l.pid.toInt()
            j.unit = treeUnit(l)
            j.clearBlock(now - floorMod(now, INTERVAL))
            jobs.add(j)
            restore(j)
        }

        /** The lease's pid changed: follow the new tree; the job's totals keep counting. */
        private fun restartTree(j: Job, l: Lease) {
            j.treeRoot = l.pid.toInt()
            j.treeStart = 0
            j.tree!!.members.clear()
            j.unit = treeUnit(l)
        }

        private fun sampleTree(j: Job, now: Long, nowNs: Long) {
            val tr = j.tree!!
            if (j.treeStart == 0L) {
                for (p in table.procs) if (p.pid == j.treeRoot) j.treeStart = p.startUs
                if (j.treeStart == 0L) {
                    j.alive = false
                    return
                }
            }
            val ok = tr.sample(table.procs, j.treeRoot, j.treeStart, reader)
            if (!ok) {
                j.alive = false
                return
            }
            j.lastSeen = now
            val dt = if (j.prevNs > 0) ufloat(nowNs - j.prevNs) / 1e9 else 0.0
            j.cpuDeltaUs = 0.0
            // a root older than the grant (hold --pid of a shell): its earlier CPU time is not the job's
            if (j.cpuBase == null) {
                val rootS = ufloat(j.treeStart) / 1e6
                if (j.lease.granted > 0 && rootS < j.lease.granted - 2) {
                    j.lifeBase[0] = tr.u
                    j.lifeBase[1] = tr.s
                }
            }
            val userUs = (usatSub(tr.u, j.lifeBase[0]).toULong() / 1000UL).toLong()
            val sysUs = (usatSub(tr.s, j.lifeBase[1]).toULong() / 1000UL).toLong()
            recordCpu(j, now, dt, Parse.CpuStat(userUs + sysUs, userUs, sysUs))
            recordMem(j, now, tr.mem)
            recordIo(j, now, dt, longArrayOf(tr.rd, tr.wr))
            if (tr.hasE) {
                val e0 = j.prevE
                if (e0 != null && dt > 0) {
                    val ej = ufloat(usatSub(tr.e, e0)) / 1e9
                    j.eCpuJ += ej
                    record(j, now, S_W, satI64(zround(ej / dt * 10)))
                }
                j.prevE = tr.e
            }
            j.prevNs = nowNs
        }

        private fun readFd(f: VFile?): String? {
            if (f == null) return null
            return try { bs(rbuf, 0, preadFill(f, rbuf)) } catch (e: VErr) { null }
        }

        private fun sampleJob(j: Job, nowNs: Long) {
            val dt = if (j.prevNs > 0) ufloat(nowNs - j.prevNs) / 1e9 else 0.0
            j.cpuDeltaUs = 0.0
            val now = Os.now()
            val cpuText = readFd(j.fds[0])
            if (cpuText == null) {
                j.alive = false
                return
            }
            j.lastSeen = now
            recordCpu(j, now, dt, Parse.parseCpuStat(cpuText))
            readFd(j.fds[1])?.let { m -> Parse.parseU64(m.trimSet(" \n"))?.let { recordMem(j, now, it) } }
            readFd(j.fds[2])?.let { m -> Parse.parseU64(m.trimSet(" \n"))?.let { j.memPeak = umax(j.memPeak, it) } }
            readFd(j.fds[3])?.let { m -> recordIo(j, now, dt, Parse.parseIoStat(m)) }
            for (k in 0 until 3) {
                val text = readFd(j.fds[4 + k]) ?: continue
                val v = Parse.parsePressure(text).someUs ?: continue
                if (j.psiBase[k] == null) j.psiBase[k] = v
                val p = j.prevPsi[k]
                if (p != null && dt > 0) {
                    record(j, now, S_PSI_CPU + k, satI64(zround(minOf(100.0, ufloat(usatSub(v, p)) / (dt * 1e4)))))
                }
                j.prevPsi[k] = v
                j.psiUs[k] = v
            }
            j.prevNs = nowNs
        }

        /** Cumulative CPU of a job: the cpu and cpu.sys series, peaks, sparkline. */
        private fun recordCpu(j: Job, now: Long, dt: Double, cs: Parse.CpuStat) {
            if (j.cpuBase == null) j.cpuBase = cs
            val p = j.prevCpu
            if (p != null && dt > 0) {
                val du = ufloat(usatSub(cs.usageUs, p.usageUs))
                j.cpuDeltaUs = du
                val cores = du / 1e6 / dt
                record(j, now, S_CPU, satI64(zround(cores * 100)))
                record(j, now, S_CPU_SYS, satI64(zround(ufloat(usatSub(cs.systemUs, p.systemUs)) / 1e6 / dt * 100)))
                j.coresMax = maxOf(j.coresMax, cores)
                val b = minOf(255.0, zround(cores * 4)).toInt()
                j.hist[b]++
                j.spark[j.sparkHead] = cores.toFloat()
                j.sparkHead = (j.sparkHead + 1) % j.spark.size
            }
            j.prevCpu = cs
            j.cpu = cs
        }

        /** Memory in use now (bytes): the mem series, average and peak. */
        private fun recordMem(j: Job, now: Long, cur: Long) {
            record(j, now, S_MEM, cur ushr 20)
            j.memSum += ufloat(cur)
            j.memN++
            j.memPeak = umax(j.memPeak, cur)
        }

        /** Cumulative disk bytes read and written: the io.r and io.w series. */
        private fun recordIo(j: Job, now: Long, dt: Double, io: LongArray) {
            if (j.ioBase == null) j.ioBase = io
            val p = j.prevIo
            if (p != null && dt > 0) {
                record(j, now, S_IO_R, satI64(Parse.sig(ufloat(usatSub(io[0], p[0])) / 1024 / dt, 2)))
                record(j, now, S_IO_W, satI64(Parse.sig(ufloat(usatSub(io[1], p[1])) / 1024 / dt, 2)))
            }
            j.prevIo = io
            j.io = io
        }

        /**
         * Map NVML per-process VRAM and SM util to jobs via /proc/PID/cgroup,
         * every 10 s (held in between; skipped when no job is running).
         */
        private fun sampleGpu(col: Collector, now: Long) {
            if (!Os.isLinux) return
            val nv = (col as? LinuxCollector)?.nv ?: return
            var any = false
            for (j in jobs) any = any || j.alive
            if (any && now - lastGpuQuery >= GPU_EVERY) {
                lastGpuQuery = now
                for (j in jobs) {
                    j.vramNow = 0
                    j.smNow = 0.0
                    j.smSeen = false
                }
                for (d in 0 until nv.n) {
                    var lp = Os.threadCpuNs()
                    fun lmark(slot: Int) { val t = Os.threadCpuNs(); profNs[slot] += t - lp; lp = t }
                    val np = nv.processes(d)
                    lmark(6)
                    for (k in 0 until np) {
                        val ji = jobOfPid(nv.procPid[k]) ?: continue
                        val j = jobs[ji]
                        if (ult(nv.procMem[k], 1L shl 50)) j.vramNow += nv.procMem[k]
                    }
                    lmark(6)
                    val nu = nv.processUtil(d)
                    lmark(7)
                    // several samples per pid are possible: average them per pid
                    for (k in 0 until nu) {
                        var dup = false
                        for (e in 0 until k) dup = dup || nv.utilPid[e] == nv.utilPid[k]
                        if (dup) continue
                        var sum = 0.0
                        var cnt = 0.0
                        for (e in k until nu) if (nv.utilPid[e] == nv.utilPid[k]) {
                            sum += nv.utilSm[e].toDouble()
                            cnt += 1
                        }
                        val ji = jobOfPid(nv.utilPid[k]) ?: continue
                        val j = jobs[ji]
                        j.smNow += sum / cnt
                        j.smSeen = true
                    }
                }
                for (j in jobs) j.smNow = minOf(j.smNow, 100.0)
            }
            for (j in jobs) {
                if (!j.alive) continue
                j.vramPeak = umax(j.vramPeak, j.vramNow)
                if (j.smSeen) {
                    j.smSum += j.smNow
                    j.smN++
                    if (j.smNow > 0) j.gpuActiveS += INTERVAL
                }
            }
        }

        private fun jobOfPid(pid: Long): Int? {
            val text = readSmall("/proc/$pid/cgroup", 1024) ?: return null
            val cg = Parse.cgroupV2Path(text) ?: return null
            for ((i, j) in jobs.withIndex()) if (j.alive && cg.contains(j.unit)) return i
            return null
        }

        private fun record(j: Job, now: Long, s: Int, v: Long) {
            if (now >= j.blockStart + BLOCK_SLOTS * INTERVAL) {
                flushBlock(j)
                j.clearBlock(now - floorMod(now, INTERVAL))
            }
            if (now < j.blockStart) return
            val slot = floorDiv(now - j.blockStart, INTERVAL).toInt()
            j.block[s][slot] = v.coerceIn(I32_MIN.toLong() + 1, Int.MAX_VALUE.toLong()).toInt()
            j.blockUsed = true
            j.last[s] = v
        }

        // ------------------------------------------------------------ files

        private fun dayStart(ts: Long): Long = ts - floorMod(ts, 86400)

        /** Append the job's current block to jobs/<day>.vjs (framed, CRC-checked). */
        private fun flushBlock(j: Job) {
            if (!j.blockUsed) return
            val p = Buf()
            try { encodeBlock(p, scratch, j.lease.id, j.unit, j.blockStart, j.block) } catch (e: VErr) { return }
            val frame = Buf(p.len + 8)
            frame.u32(p.len.toLong())
            frame.u32(crc32(p.a, 0, p.len))
            frame.bytes(p.a, 0, p.len)
            val path = "$jobsDir/${dayStart(j.blockStart)}.vjs"
            if (path.length >= 1023) return
            val f = try { Os.open(path, O.WRONLY or O.CREAT or O.APPEND, 0x180) } catch (e: VErr) { return }
            try {
                try { f.writeAll(frame.a, 0, frame.len) } catch (e: VErr) { return }
                f.fsync()
                j.blockUsed = false
            } finally { f.close() }
        }

        private fun finish(j: Job, now: Long) {
            flushBlock(j)
            closeJob(j)
            val b = Buf()
            summaryJson(b, j, now)
            b.byte('\n'.code)
            val path = "$jobsDir/${monthName(now)}.jsonl"
            if (path.length >= 1023) return
            val f = try { Os.open(path, O.WRONLY or O.CREAT or O.APPEND, 0x180) } catch (e: VErr) { return }
            try {
                try { f.writeAll(b.a, 0, b.len) } catch (e: VErr) { return }
                f.fsync()
            } finally { f.close() }
        }

        /** Persist live accumulators so a daemon restart keeps job energy and peaks. */
        private fun persist(@Suppress("UNUSED_PARAMETER") now: Long) {
            val b = Buf()
            for (j in jobs) {
                if (!j.alive) continue
                val line = "${j.unit} ${j.start} ${zfmt(j.eCpuJ, 3)} ${zfmt(j.eGpuJ, 3)} ${zfmt(j.coresMax, 3)} ${ustr(j.memPeak)} ${ustr(j.vramPeak)} ${zfmt(j.smSum, 1)} ${ustr(j.smN)} ${zfmt(j.gpuActiveS, 1)}\n"
                if (line.length > 512) continue
                b.str(line)
            }
            try { writeAtomic(jobsDir, "live.state", b.items()) } catch (e: VErr) {}
        }

        private fun restore(j: Job) {
            val path = "$jobsDir/live.state"
            if (path.length >= 1023) return
            val data = try { bs(Os.readFile(path, 1L shl 20)) } catch (e: VErr) { return }
            for (line in data.split('\n')) {
                val f = line.split(' ').filter { it.isNotEmpty() }.iterator()
                fun nx(): String = if (f.hasNext()) f.next() else "0"
                if (!f.hasNext()) continue
                val unit = f.next()
                if (unit != j.unit) continue
                val st = parseI64(nx()) ?: j.start
                if (saneTime(st)) j.start = st
                j.eCpuJ = parseF64(nx()) ?: 0.0
                j.eGpuJ = parseF64(nx()) ?: 0.0
                j.coresMax = parseF64(nx()) ?: 0.0
                j.memPeak = Parse.parseU64(nx()) ?: 0
                j.vramPeak = Parse.parseU64(nx()) ?: 0
                j.smSum = parseF64(nx()) ?: 0.0
                j.smN = Parse.parseU64(nx()) ?: 0
                j.gpuActiveS = parseF64(nx()) ?: 0.0
                return
            }
        }

        private fun retention(now: Long) {
            val list = Os.listDir(jobsDir) ?: return
            val cutoff = satSub(now, cfg.jobsRetention)
            val names = ArrayList<String>()
            for (name in list) {
                var old = false
                if (name.endsWith(".vjs")) {
                    val s = parseI64(name.substring(0, name.length - 4)) ?: continue
                    old = satAdd(s, 86400) < cutoff
                } else if (name.endsWith(".jsonl") && name.length == 13) {
                    // YYYY-MM.jsonl: drop when the whole month is past the cutoff
                    val y = parseI64(name.substring(0, 4))?.takeIf { it in Int.MIN_VALUE..Int.MAX_VALUE } ?: continue
                    val m = parseI64(name.substring(5, 7)) ?: continue
                    val monthEnd = monthStart(if (m == 12L) y + 1 else y, if (m == 12L) 1 else m + 1)
                    old = monthEnd < cutoff
                }
                if (old && name.length < 64) names.add(name)
            }
            for (n in names) Os.unlink("$jobsDir/$n")
        }

        // ------------------------------------------------------------ API

        /** JSON for the 'j' request: live jobs plus summaries ended since `since`. */
        fun writeJson(out: Buf, since: Long) {
            val now = Os.now()
            out.str("{\"live\":[")
            var first = true
            for (j in jobs) {
                if (!j.alive) continue
                if (!first) out.byte(','.code)
                first = false
                liveJson(out, j, now)
            }
            out.str("],\"done\":[")
            if (since > 0) appendSummaries(jobsDir, since, out)
            // agent-coord is optional: say whether its state file exists
            val p = "${cfg.agentCoordDir}/state.json"
            val found = p.length < 1023 && Os.mtimeNs(p) != null
            out.str(if (found) "],\"agent_coord\":true}" else "],\"agent_coord\":false}")
        }

        /** Series of one job (by lease id or unit) as a query result. */
        fun series(key: String): QResult {
            var live: Job? = null
            for (j in jobs) if (j.lease.id == key || j.unit == key) live = j
            val res = readJobSeries(jobsDir, key, live?.start ?: 0)
            if (live != null && live.blockUsed) {
                val v64 = LongArray(BLOCK_SLOTS)
                for (s in 0 until NS) {
                    for (i in 0 until BLOCK_SLOTS) {
                        val x = live.block[s][i]
                        v64[i] = if (x == I32_MIN) MISSING else x.toLong()
                    }
                    res.addRawSlots(s, live.blockStart, INTERVAL, v64, 0, BLOCK_SLOTS, seriesScales[s])
                }
            }
            return res
        }
    }

    // ------------------------------------------------------------ encoding helpers

    fun encodeBlock(p: Buf, scratch: Codec.Scratch, lease: String, unit: String, start: Long, block: Array<IntArray>) {
        p.lstr(lease)
        p.lstr(unit)
        p.i64(start)
        p.u32(INTERVAL)
        p.u32(BLOCK_SLOTS.toLong())
        p.varint(NS.toLong())
        val v64 = LongArray(BLOCK_SLOTS)
        for (s in 0 until NS) {
            p.lstr(seriesNames[s])
            p.varint(seriesScales[s])
            for (i in 0 until BLOCK_SLOTS) {
                val x = block[s][i]
                v64[i] = if (x == I32_MIN) MISSING else x.toLong()
            }
            Codec.encodeColumn(scratch, p, v64)
        }
    }

    /** Read every block of job `key` from jobs/ *.vjs into a result at 2 s steps. */
    fun readJobSeries(dir: String, key: String, startHint: Long): QResult {
        // find time range first
        var lo = Long.MAX_VALUE
        var hi = Long.MIN_VALUE
        val files = ArrayList<Long>()
        Os.listDir(dir)?.let { list ->
            for (name in list) {
                if (!name.endsWith(".vjs")) continue
                val d = parseI64(name.substring(0, name.length - 4)) ?: continue
                if (!saneTime(d)) continue
                if (startHint > 0 && d + 86400 < startHint) continue
                files.add(d)
            }
        }
        files.sort()
        val blocks = ArrayList<ByteArray>()
        for (d in files) {
            val data = try { Os.readFile("$dir/$d.vjs", 1L shl 30) } catch (e: VErr) { continue }
            val it = FrameIter(data)
            while (true) {
                val (off, len) = it.next() ?: break
                val r = Reader(data, off, off + len)
                val lease = try { r.lstr() } catch (e: VErr) { continue }
                val unit = try { r.lstr() } catch (e: VErr) { continue }
                if (lease != key && unit != key) continue
                val st = try { r.i64() } catch (e: VErr) { continue }
                // a CRC-valid block with an absurd start would overflow below
                if (!saneTime(st)) continue
                lo = minOf(lo, st)
                hi = maxOf(hi, st + BLOCK_SLOTS * INTERVAL)
                blocks.add(data.copyOfRange(off, off + len))
            }
        }
        if (startHint > 0 && saneTime(startHint)) {
            lo = minOf(lo, startHint - floorMod(startHint, INTERVAL))
            hi = maxOf(hi, Os.now() + INTERVAL)
        }
        if (lo > hi) {
            lo = 0
            hi = INTERVAL
        }
        // keep at most ~4000 buckets
        val span = hi - lo
        val step = maxOf(INTERVAL, floorDiv(span + 3999, 4000))
        val alignedStep = step + (INTERVAL - step % INTERVAL) % INTERVAL
        val res = newResult(seriesNames, lo, hi, alignedStep, "job")
        for (i in res.series.indices) res.series[i].scale = seriesScales[i]
        val col = LongArray(BLOCK_SLOTS)
        val sc = Codec.Scratch()
        for (payload in blocks) {
            val r = Reader(payload)
            try {
                r.lstr()
                r.lstr()
            } catch (e: VErr) { continue }
            val st: Long
            val iv: Long
            val n: Long
            val ns: Long
            try {
                st = r.i64()
                iv = r.u32()
                n = r.u32()
                if (n != BLOCK_SLOTS.toLong() || iv != INTERVAL) continue
                ns = r.varint()
            } catch (e: VErr) { continue }
            var k = 0L
            while (ult(k, ns)) {
                val name: String
                val scale: Long
                try {
                    name = r.lstr()
                    scale = r.varint()
                    Codec.decodeColumn(r, col, sc)
                } catch (e: VErr) { break }
                k++
                if (scale == 0L || ult(0xffffffffL, scale)) continue
                for ((si, sn) in seriesNames.withIndex()) if (sn == name) {
                    res.addRawSlots(si, st, iv, col, 0, BLOCK_SLOTS, scale)
                }
            }
        }
        return res
    }

    /** Frames of a .vjs file: (payload offset, length) while lengths and CRCs check out. */
    class FrameIter(val data: ByteArray, var pos: Int = 0) {
        fun next(): Pair<Int, Int>? {
            if (data.size - pos < 8) return null
            val len = rdU32(data, pos)
            val crc = rdU32(data, pos + 4)
            if (len > (data.size - pos - 8).toLong()) return null
            val off = pos + 8
            if (crc32(data, off, len.toInt()) != crc) return null
            pos += 8 + len.toInt()
            return Pair(off, len.toInt())
        }
    }

    /** CRC-32 (IEEE, std.hash.Crc32). */
    fun crc32(b: ByteArray, off: Int, len: Int): Long = Crc.crc32(b, off, len)

    /** The text of the top-level "leases": [...] array of agent-coord's state.json. */
    fun leasesSlice(data: String): String? {
        val key = "\"leases\""
        val at = data.indexOf(key)
        if (at < 0) return null
        var i = at + key.length
        while (i < data.length && data[i] != '[') {
            val c = data[i]
            if (c != ' ' && c != ':' && c != '\n' && c != '\t' && c != '\r') return null
            i++
        }
        val start = i
        var depth = 0
        var inStr = false
        while (i < data.length) {
            val ch = data[i]
            if (inStr) {
                if (ch == '\\') i++ else if (ch == '"') inStr = false
                i++
                continue
            }
            when (ch) {
                '"' -> inStr = true
                '[', '{' -> depth++
                ']', '}' -> {
                    depth--
                    if (depth == 0) return data.substring(start, i + 1)
                    if (depth < 0) return null
                }
            }
            i++
        }
        return null
    }

    private val HEX = "0123456789abcdef"

    fun jsonStr(b: Buf, s: String) {
        b.byte('"'.code)
        for (ch in s) {
            when (val c = ch.code and 0xff) {
                '"'.code -> b.str("\\\"")
                '\\'.code -> b.str("\\\\")
                '\n'.code -> b.str("\\n")
                '\r'.code -> b.str("\\r")
                '\t'.code -> b.str("\\t")
                in 0..8, 11, 12, in 14..31 -> {
                    b.str("\\u00")
                    b.byte(HEX[c shr 4].code)
                    b.byte(HEX[c and 15].code)
                }
                else -> b.byte(c)
            }
        }
        b.byte('"'.code)
    }

    private fun kv(b: Buf, key: String, v: String) {
        b.byte(','.code)
        jsonStr(b, key)
        b.byte(':'.code)
        b.str(v)
    }

    private fun coresP95(j: Job): Double {
        var n = 0L
        for (x in j.hist) n += x
        if (n == 0L) return 0.0
        val target = (n * 95 + 99) / 100
        var acc = 0L
        for (i in j.hist.indices) {
            acc += j.hist[i]
            if (acc >= target) return i.toDouble() / 4
        }
        return j.coresMax
    }

    private fun commonJson(b: Buf, j: Job, now: Long) {
        b.str("{\"v\":1,\"lease\":")
        jsonStr(b, j.lease.id)
        b.str(",\"unit\":")
        jsonStr(b, j.unit)
        b.str(",\"label\":")
        jsonStr(b, j.lease.label)
        b.str(",\"as\":")
        jsonStr(b, j.lease.agent)
        b.str(",\"repo\":")
        jsonStr(b, j.lease.repo)
        b.str(",\"locks\":")
        jsonStr(b, j.lease.locks)
        kv(b, "start", j.start.toString())
        kv(b, "wall", (now - j.start).toString())
        kv(b, "res_cores", zfmt(j.lease.cores, 2))
        kv(b, "res_mem", zfmt(j.lease.mem, 0))
        val base = j.cpuBase ?: j.cpu
        val userS = ufloat(usatSub(j.cpu.userUs, base.userUs)) / 1e6
        val sysS = ufloat(usatSub(j.cpu.systemUs, base.systemUs)) / 1e6
        // CPU time since the cgroup was created when we saw it from the start
        val totalUser = ufloat(j.cpu.userUs) / 1e6
        val totalSys = ufloat(j.cpu.systemUs) / 1e6
        kv(b, "cpu_user_s", zfmt(totalUser, 1))
        kv(b, "cpu_sys_s", zfmt(totalSys, 1))
        kv(b, "cpu_seen_s", zfmt(userS + sysS, 1))
        val wall = maxOf(now - j.start, 1).toDouble()
        // without a grant time the cgroup may predate what we saw: use observed CPU only
        val avg = if (j.lease.granted > 0) (totalUser + totalSys) / wall else (userS + sysS) / maxOf(now - j.seenStart, 1).toDouble()
        kv(b, "cores_avg", zfmt(avg, 2))
        kv(b, "cores_p95", zfmt(coresP95(j), 2))
        kv(b, "cores_max", zfmt(j.coresMax, 2))
        kv(b, "mem_peak", ustr(j.memPeak))
        kv(b, "mem_avg", zfmt(if (j.memN > 0) j.memSum / ufloat(j.memN) else 0.0, 0))
        kv(b, "io_r", ustr(j.io[0]))
        kv(b, "io_w", ustr(j.io[1]))
        if (j.tree != null) {
            // macOS process trees: no pressure, no per-process GPU
            for (k in arrayOf("psi_cpu_s", "psi_mem_s", "psi_io_s", "vram_peak", "sm_avg", "gpu_active_s")) kv(b, k, "null")
        } else {
            kv(b, "psi_cpu_s", zfmt(ufloat(j.psiUs[0]) / 1e6, 1))
            kv(b, "psi_mem_s", zfmt(ufloat(j.psiUs[1]) / 1e6, 1))
            kv(b, "psi_io_s", zfmt(ufloat(j.psiUs[2]) / 1e6, 1))
            kv(b, "vram_peak", ustr(j.vramPeak))
            kv(b, "sm_avg", zfmt(if (j.smN > 0) j.smSum / ufloat(j.smN) else 0.0, 1))
            kv(b, "gpu_active_s", zfmt(j.gpuActiveS, 0))
        }
        kv(b, "e_cpu_wh", zfmt(j.eCpuJ / 3600, 3))
        kv(b, "e_gpu_wh", zfmt(j.eGpuJ / 3600, 3))
        kv(b, "e_wh", zfmt((j.eCpuJ + j.eGpuJ) / 3600, 3))
    }

    fun summaryJson(b: Buf, j: Job, now: Long) {
        commonJson(b, j, now)
        kv(b, "end", now.toString())
        b.byte('}'.code)
    }

    fun liveJson(b: Buf, j: Job, now: Long) {
        commonJson(b, j, now)
        b.str(",\"now\":{")
        var first = true
        for (s in 0 until NS) {
            if (j.last[s] == MISSING) continue
            if (!first) b.byte(','.code)
            first = false
            jsonStr(b, seriesNames[s])
            b.str(":" + zfmt(j.last[s].toDouble() / seriesScales[s].toDouble()))
        }
        b.str("},\"spark\":[")
        for (i in j.spark.indices) {
            if (i > 0) b.byte(','.code)
            val x = j.spark[(j.sparkHead + i) % j.spark.size]
            b.str(if (x.isNaN()) "null" else zfmt(x.toDouble(), 2))
        }
        b.str("]}")
    }

    /** Unix time of a lease's grant (a float from state.json), or `now` when it is missing or implausible. */
    fun grantTime(granted: Double, now: Long): Long {
        if (!(granted > 0)) return now
        val t = satI64(granted)
        return if (saneTime(t)) t else now
    }

    /** Latest time monthName handles: the end of year 9999. */
    private const val MAX_MONTH_TS: Long = 253_402_300_799

    /** "YYYY-MM" (UTC) of a Unix time, clamped to 1970..9999. */
    fun monthName(ts: Long): String {
        val secs = ts.coerceIn(0, MAX_MONTH_TS)
        // civil from days (Howard Hinnant)
        val z = secs / 86400 + 719468
        val era = floorDiv(z, 146097)
        val doe = z - era * 146097
        val yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365
        val doy = doe - (365 * yoe + yoe / 4 - yoe / 100)
        val mp = (5 * doy + 2) / 153
        val m = if (mp < 10) mp + 3 else mp - 9
        val y = yoe + era * 400 + (if (m <= 2) 1 else 0)
        return "${y.toString().padStart(4, '0')}-${m.toString().padStart(2, '0')}"
    }

    fun monthStart(y: Long, m: Long): Long {
        // days from civil (Howard Hinnant)
        val yy = if (m <= 2) y - 1 else y
        val era = floorDiv(yy, 400)
        val yoe = yy - era * 400
        val mp = floorMod(m + 9, 12)
        val doy = floorDiv(153 * mp + 2, 5)
        val doe = yoe * 365 + floorDiv(yoe, 4) - floorDiv(yoe, 100) + doy
        return (era * 146097 + doe - 719468) * 86400
    }

    /** Append summary objects (comma-separated) ended at or after `since`. */
    fun appendSummaries(dir: String, since: Long, out: Buf) {
        val names = ArrayList<String>()
        Os.listDir(dir)?.let { list ->
            for (name in list) if (name.length == 13 && name.endsWith(".jsonl")) names.add(name)
        }
        // directory order depends on the filesystem: sort for stable output
        names.sort()
        val sinceMonth = monthName(since)
        var first = true
        for (name in names) {
            if (name.substring(0, 7) < sinceMonth) continue
            val data = try { bs(Os.readFile("$dir/$name", 256L shl 20)) } catch (e: VErr) { continue }
            for (line in data.split('\n')) {
                if (line.length < 2 || line[0] != '{' || line[line.length - 1] != '}') continue
                val e = line.indexOf("\"end\":")
                if (e < 0) continue
                var k = e + 6
                while (k < line.length && (line[k] in '0'..'9' || line[k] == '-')) k++
                val end = parseI64(line.substring(e + 6, k)) ?: continue
                if (end < since) continue
                if (!first) out.byte(','.code)
                first = false
                out.str(line)
            }
        }
    }
}

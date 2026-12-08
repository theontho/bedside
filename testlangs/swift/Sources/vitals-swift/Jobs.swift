// Per-job tracking for agent-coord leases.
//
// Linux (cgroup v2), every 2 s: discover agent-coord job cgroups under the
// user manager (`agent-coord-<lease>-<pid>.scope` and the leases'
// `run_unit`/`unit` services), map them to lease id, label and requester from
// agent-coord's state.json (read-only), and sample cpu.stat,
// memory.current/peak, io.stat, pressure and NVML per-process VRAM/SM.
//
// macOS (no cgroups), every 2 s: read state.json when it changed, take one
// process table snapshot (sysctl KERN_PROC_ALL) and walk each lease's process
// tree from its pid (JobsTree.swift), summing proc_pid_rusage: CPU time (own
// plus reaped children), phys_footprint, disk bytes and ri_energy_nj.
// Pressure and GPU fields are unavailable there (null in the JSON).
//
// Series go to jobs/<day>.vjs in 5-minute blocks; a summary line goes to
// jobs/<YYYY-MM>.jsonl when the job ends. See docs/FORMAT.md ("Job files").

let JOB_INTERVAL: UInt32 = 2
/// 5 minutes per block
let JOB_BLOCK_SLOTS = 150
private let GPU_EVERY: Int64 = 10
private let MAX_JOBS = 64
private let IV = Int64(JOB_INTERVAL)

let JOB_SERIES_NAMES = ["cpu", "cpu.sys", "mem", "io.r", "io.w", "psi.cpu", "psi.mem", "psi.io", "vram", "sm", "w"]
let JOB_SERIES_SCALES: [UInt32] = [100, 100, 1, 1, 1, 1, 1, 1, 1, 1, 10]
private let NS = JOB_SERIES_NAMES.count
private let S_CPU = 0, S_CPU_SYS = 1, S_MEM = 2, S_IO_R = 3, S_IO_W = 4, S_PSI_CPU = 5, S_VRAM = 8, S_SM = 9, S_W = 10

/// vitals keeps lease strings in 96-byte buffers; truncate the same way (on
/// a UTF-8 boundary: Zig cuts mid-character) so summaries match.
private let STR_MAX = 96
private func short(_ s: String) -> String { utf8Prefix(s, STR_MAX) }

@inline(__always) private func modE(_ a: Int64, _ b: Int64) -> Int64 {
    let r = a % b
    return r < 0 ? r + b : r
}

@inline(__always) private func subSatU(_ a: UInt64, _ b: UInt64) -> UInt64 { a > b ? a - b : 0 }

struct Lease {
    var id = ""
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
    /// macOS: root of the job's process tree (0: none)
    var pid: Int64 = 0
}

private let JOB_FILES = ["cpu.stat", "memory.current", "memory.peak", "io.stat", "cpu.pressure", "memory.pressure", "io.pressure", "cgroup.procs"]

private final class Job {
    var lease: Lease
    var unit: String
    /// cpu.stat memory.current memory.peak io.stat cpu/memory/io.pressure cgroup.procs
    var files = [Int32](repeating: -1, count: 8)
    var start: Int64
    var seenStart: Int64
    var lastSeen: Int64
    // previous counters
    var prevCpu: CpuStat? = nil
    var prevIo: [UInt64]? = nil
    var prevPsi: [UInt64?] = [nil, nil, nil]
    var prevNs: UInt64 = 0
    // last absolute readings (kept after the cgroup disappears)
    var cpu = CpuStat()
    var io: [UInt64] = [0, 0]
    var psiUs: [UInt64] = [0, 0, 0]
    var psiBase: [UInt64?] = [nil, nil, nil]
    var cpuBase: CpuStat? = nil
    var ioBase: [UInt64]? = nil
    var memPeak: UInt64 = 0
    var memSum = 0.0
    var memN: UInt64 = 0
    var coresMax = 0.0
    /// cores in 0.25 steps
    var hist = [UInt32](repeating: 0, count: 256)
    var vramPeak: UInt64 = 0
    var smSum = 0.0
    var smN: UInt64 = 0
    var gpuActiveS = 0.0
    var eCpuJ = 0.0
    var eGpuJ = 0.0
    // GPU readings of the current tick
    var vramNow: UInt64 = 0
    var smNow = 0.0
    var smSeen = false
    var cpuDeltaUs = 0.0
    // current block
    var blockStart: Int64 = 0
    var block = [[Int32]](repeating: [Int32](repeating: Int32.min, count: JOB_BLOCK_SLOTS), count: NS)
    var blockUsed = false
    // last values for the live view
    var last = [Int64](repeating: MISSING, count: NS)
    /// cores, last 2 minutes
    var spark = [Float](repeating: Float.nan, count: 60)
    var sparkHead = 0
    var alive = true
    // macOS: the lease's process tree
    var tree: ProcTree? = nil
    var treeRoot: Int32 = 0
    /// the root's start time (µs), 0 until seen
    var treeStart: UInt64 = 0
    /// tree CPU (ns) from before the grant
    var lifeBase: (UInt64, UInt64) = (0, 0)
    /// energy counter (nJ) at the previous tick
    var prevE: UInt64? = nil

    init(_ lease: Lease, _ unit: String, _ now: Int64) {
        self.lease = lease
        self.unit = short(unit)
        start = lease.granted > 0 && sat64(lease.granted) > -SANE_TIME && sat64(lease.granted) < SANE_TIME ? sat64(lease.granted) : now
        seenStart = now
        lastSeen = now
        clearBlock(now - modE(now, IV))
    }

    deinit { close() }

    func clearBlock(_ start: Int64) {
        blockStart = start
        for i in 0..<NS {
            for k in 0..<JOB_BLOCK_SLOTS { block[i][k] = Int32.min }
        }
        blockUsed = false
    }

    func openFiles(_ cdir: String) {
        close()
        for (i, name) in JOB_FILES.enumerated() { files[i] = open(joinPath(cdir, name), O_RDONLY | O_CLOEXEC) }
    }

    func close() {
        for i in files.indices where files[i] >= 0 {
            closeFd(files[i])
            files[i] = -1
        }
    }
}

/// Job files on disk plus the encoder scratch.
private final class JobFiles {
    let dir: String
    let scratch = Scratch()

    init(_ dir: String) { self.dir = dir }

    func record(_ j: Job, _ now: Int64, _ si: Int, _ v: Int64) {
        if now >= j.blockStart &+ Int64(JOB_BLOCK_SLOTS) * IV {
            flushBlock(j)
            j.clearBlock(now - modE(now, IV))
        }
        if now < j.blockStart { return }
        let slot = Int((now - j.blockStart) / IV)
        if slot >= JOB_BLOCK_SLOTS { return }
        j.block[si][slot] = Int32(clamping: max(v, Int64(Int32.min) + 1))
        j.blockUsed = true
        j.last[si] = v
    }

    /// Append the job's current block to jobs/<day>.vjs (framed, CRC-checked).
    func flushBlock(_ j: Job) {
        if !j.blockUsed { return }
        var p: [UInt8] = []
        do { try encodeJobBlock(&p, scratch, j.lease.id, j.unit, j.blockStart, j.block) } catch { return }
        var frame: [UInt8] = []
        frame.reserveCapacity(p.count + 8)
        frame.u32le(UInt32(p.count))
        frame.u32le(crc32(p))
        frame.append(contentsOf: p)
        guard let fd = try? openAppend(joinPath(dir, "\(dayStart(j.blockStart)).vjs")) else { return }
        defer { closeFd(fd) }
        if !writeAll(fd, frame) { return }
        fsyncFull(fd)
        j.blockUsed = false
    }
}

private func dayStart(_ ts: Int64) -> Int64 { ts - modE(ts, 86400) }

func encodeJobBlock(_ p: inout [UInt8], _ scratch: Scratch, _ lease: String, _ unit: String, _ start: Int64, _ block: [[Int32]]) throws {
    p.vstr(lease)
    p.vstr(unit)
    p.i64le(start)
    p.u32le(JOB_INTERVAL)
    p.u32le(UInt32(JOB_BLOCK_SLOTS))
    p.varint(UInt64(NS))
    for si in 0..<NS {
        p.vstr(JOB_SERIES_NAMES[si])
        p.varint(UInt64(JOB_SERIES_SCALES[si]))
        try encodeColumn(scratch, &p, block[si].lazy.map { $0 == Int32.min ? MISSING : Int64($0) })
    }
}

/// pread an open cgroup file from offset 0 into `buf` (grown as needed).
private func readCg(_ fd: Int32, _ buf: inout [UInt8]) -> Bytes? {
    if fd < 0 { return nil }
    while true {
        var n = 0
        var failed = false
        buf.withUnsafeMutableBytes { p in
            while n < p.count {
                let k = pread(fd, p.baseAddress! + n, p.count - n, off_t(n))
                if k == 0 { break }
                if k < 0 {
                    if errno == EINTR { continue }
                    failed = true
                    break
                }
                n += k
            }
        }
        if failed { return nil }
        if n < buf.count || buf.count >= 1 << 20 { return buf[0..<n] }
        buf = [UInt8](repeating: 0, count: buf.count * 2)
    }
}

private let PROF_NAMES = ["leases", "discover", "cgroups", "nvml", "files", "other", "nv.procs", "nv.util"]

private func fileMtime(_ path: String) -> (Int64, Int64)? {
    var st = stat()
    if stat(path, &st) != 0 { return nil }
    #if os(Linux)
    return (Int64(st.st_mtim.tv_sec), Int64(st.st_mtim.tv_nsec))
    #else
    return (Int64(st.st_mtimespec.tv_sec), Int64(st.st_mtimespec.tv_nsec))
    #endif
}

final class JobTracker {
    private let agentCoordDir: String
    private let cgroupRoot: String
    private let retentionS: Int64
    private var jobs: [Job] = []
    private(set) var leases: [Lease] = []
    private var stateMtime: (Int64, Int64)? = nil
    private var stateCheckedNs: UInt64? = nil
    // accumulated machine energy since the last job tick
    private var accBusyUs = 0.0
    private var accPkgJ = 0.0
    private var accPkgKnown = false
    private var accGpuJ = [Double](repeating: 0, count: MAX_GPUS)
    private var lastGpuQuery: Int64 = 0
    private var lastPersist: Int64 = 0
    private var lastRetention: Int64 = 0
    private let files: JobFiles
    private var buf = [UInt8](repeating: 0, count: 4096)
    private var profNs = [UInt64](repeating: 0, count: 8)
    private var shut = false
    #if os(macOS)
    // the process table snapshot (sorted by ppid) and the rusage reader
    private var raw: [UInt8] = []
    private var procs: [ProcEntry] = []
    private var tbNum: UInt64 = 1, tbDen: UInt64 = 1
    private var v6Ok = false
    private typealias RusageFn = @convention(c) (Int32, Int32, UnsafeMutableRawPointer?) -> Int32
    private let rusageFn = symbol(RTLD_DEFAULT_, "proc_pid_rusage", RusageFn.self)
    private var ri = [UInt64](repeating: 0, count: 2 + 80)
    #endif

    init(_ cfg: Config) throws {
        let dir = joinPath(cfg.dataDir, "jobs")
        try mkdirp(dir)
        agentCoordDir = cfg.agentCoordDir
        cgroupRoot = cfg.cgroupRoot
        retentionS = cfg.jobsRetention
        files = JobFiles(dir)
        #if os(macOS)
        var tb = mach_timebase_info_data_t()
        if mach_timebase_info(&tb) == 0 && tb.denom > 0 {
            tbNum = UInt64(tb.numer)
            tbDen = UInt64(tb.denom)
        }
        #endif
    }

    deinit { shutdown() }

    @inline(__always) private func mark(_ slot: Int, _ t: inout UInt64) {
        let n = threadCpuNs()
        profNs[slot] &+= subSatU(n, t)
        t = n
    }

    // ------------------------------------------------------------ agent-coord state

    /// Re-read the leases from state.json if it changed (rate-limited).
    private func refreshLeases(_ force: Bool) {
        let nowNs = monoNs()
        if !force, let t = stateCheckedNs, nowNs &- t < 60_000_000_000 { return }
        stateCheckedNs = nowNs
        let path = joinPath(agentCoordDir, "state.json")
        guard let mt = fileMtime(path) else { return }
        if let o = stateMtime, o == mt { return }
        guard let data = try? readFile(path, max: 64 << 20), let sl = leasesSlice(data),
              let v = try? JSON.parse(Array(data[sl])), let items = v.array else { return }
        leases = items.compactMap(parseLease)
        stateMtime = mt
    }

    private func findLease(_ id: String) -> Lease? { leases.first { $0.id == id } }

    private func findLeaseByUnit(_ unit: String) -> Lease? {
        leases.first { (!$0.runUnit.isEmpty && $0.runUnit == unit) || (!$0.unit.isEmpty && $0.unit == unit) }
    }

    // ------------------------------------------------------------ discovery

    private func discover(_ now: Int64) {
        for sliceName in listDir(cgroupRoot) where sliceName.hasSuffix(".slice") {
            let sdir = joinPath(cgroupRoot, sliceName)
            for unit in listDir(sdir) {
                let isScope = unit.hasPrefix("agent-coord-L") && unit.hasSuffix(".scope")
                let isService = unit.hasSuffix(".service") && unit != "agent-coord.service"
                if !isScope && !isService { continue }
                if let j = jobs.first(where: { $0.unit == unit }) {
                    j.lastSeen = now
                    continue
                }
                var lease: Lease
                if isScope {
                    let rest = unit.utf8.dropFirst("agent-coord-".utf8.count)
                    let id = String(decoding: rest.prefix { $0 != UInt8(ascii: "-") }, as: UTF8.self)
                    if let l = findLease(id) {
                        lease = l
                    } else {
                        refreshLeases(true)
                        lease = findLease(id) ?? Lease(id: short(id))
                    }
                } else {
                    guard let l = findLeaseByUnit(unit) else { continue }
                    lease = l
                }
                if jobs.count >= MAX_JOBS { return }
                addJob(lease, unit, joinPath(sdir, unit), now)
            }
        }
    }

    private func addJob(_ lease: Lease, _ unit: String, _ cdir: String, _ now: Int64) {
        // a restarted managed unit keeps its lease: reuse the finished entry
        if !lease.id.isEmpty, let j = jobs.first(where: { $0.lease.id == lease.id }) {
            j.close()
            j.unit = short(unit)
            j.alive = true
            j.prevCpu = nil
            j.prevIo = nil
            j.prevPsi = [nil, nil, nil]
            j.cpuBase = nil
            j.ioBase = nil
            j.psiBase = [nil, nil, nil]
            j.openFiles(cdir)
            return
        }
        let j = Job(lease, unit, now)
        j.openFiles(cdir)
        restore(j)
        jobs.append(j)
    }

    // ------------------------------------------------------------ sampling

    /// Called every daemon tick; samples jobs every 2 s.
    func tick(_ now: Int64, _ col: Collector) {
        #if os(macOS)
        if modE(now, IV) != 0 { return }
        var pt = threadCpuNs()
        tickTrees(now, &pt)
        endTick(now, &pt)
        #else
        tickCgroups(now, col)
        #endif
    }

    private func tickCgroups(_ now: Int64, _ col: Collector) {
        let sh = col.shared
        accBusyUs += sh.busyUs
        if let w = sh.pkgW {
            accPkgJ += w * sh.dtS
            accPkgKnown = true
        }
        for (i, w) in sh.gpuW.enumerated() where i < accGpuJ.count {
            if let w = w { accGpuJ[i] += w * sh.dtS }
        }
        if modE(now, IV) != 0 { return }
        var pt = threadCpuNs()
        refreshLeases(false)
        mark(0, &pt)
        discover(now)
        mark(1, &pt)
        let nowNs = monoNs()
        // per-job cgroup counters
        var totalJobCpu = 0.0
        for j in jobs where j.alive {
            sampleJob(j, nowNs)
            totalJobCpu += j.cpuDeltaUs
        }
        mark(2, &pt)
        sampleGpu(col, now)
        mark(3, &pt)

        // energy apportioning
        let busy = max(accBusyUs, totalJobCpu)
        var smTotal = 0.0
        var lockHolders = 0
        for j in jobs where j.alive {
            if j.smSeen { smTotal += j.smNow }
            if j.lease.gpuLock { lockHolders += 1 }
        }
        let gpuJ = accGpuJ.reduce(0, +)
        for j in jobs where j.alive {
            var ej = 0.0
            if accPkgKnown && busy > 0 { ej = accPkgJ * (j.cpuDeltaUs / busy) }
            var eg = 0.0
            if smTotal > 0 {
                eg = gpuJ * (j.smNow / smTotal)
            } else if lockHolders > 0 && j.lease.gpuLock {
                eg = gpuJ / Double(lockHolders)
            }
            j.eCpuJ += ej
            j.eGpuJ += eg
            let w = (ej + eg) / Double(JOB_INTERVAL)
            files.record(j, now, S_W, sat64((w * 10).rounded()))
            if j.vramNow > 0 || j.smSeen {
                files.record(j, now, S_VRAM, Int64(j.vramNow >> 20))
                files.record(j, now, S_SM, sat64(j.smNow.rounded()))
            }
        }
        accBusyUs = 0
        accPkgJ = 0
        accPkgKnown = false
        for i in accGpuJ.indices { accGpuJ[i] = 0 }
        endTick(now, &pt)
    }

    /// Drop finished jobs (summary line), persist and apply retention.
    private func endTick(_ now: Int64, _ pt: inout UInt64) {
        // finished jobs: cgroup (or process tree) gone
        var i = 0
        while i < jobs.count {
            if !jobs[i].alive && now &- jobs[i].lastSeen > 10 {
                let j = jobs[i]
                jobs.swapAt(i, jobs.count - 1)
                jobs.removeLast()
                finish(j, now)
            } else {
                i += 1
            }
        }
        mark(5, &pt)
        if now &- lastPersist >= 60 {
            persist()
            lastPersist = now
        }
        if now &- lastRetention >= 86400 {
            retention(now)
            lastRetention = now
        }
        mark(4, &pt)
    }

    private func sampleJob(_ j: Job, _ nowNs: UInt64) {
        let dt = j.prevNs > 0 ? Double(subSatU(nowNs, j.prevNs)) / 1e9 : 0
        j.cpuDeltaUs = 0
        let now = vitalsNow()
        guard let cpuText = readCg(j.files[0], &buf) else {
            j.alive = false
            return
        }
        j.lastSeen = now
        recordCpu(j, now, dt, parseCpuStat(cpuText))
        if let t = readCg(j.files[1], &buf), let cur = parseU64(trimB(t)) { recordMem(j, now, cur) }
        if let t = readCg(j.files[2], &buf), let pk = parseU64(trimB(t)) { j.memPeak = max(j.memPeak, pk) }
        if let m = readCg(j.files[3], &buf) { recordIo(j, now, dt, parseIoStat(m)) }
        for k in 0..<3 {
            guard let text = readCg(j.files[4 + k], &buf), let v = parsePressure(text).someUs else { continue }
            if j.psiBase[k] == nil { j.psiBase[k] = v }
            if let p = j.prevPsi[k], dt > 0 {
                let pct = min(Double(subSatU(v, p)) / (dt * 1e4), 100)
                files.record(j, now, S_PSI_CPU + k, sat64(pct.rounded()))
            }
            j.prevPsi[k] = v
            j.psiUs[k] = v
        }
        j.prevNs = nowNs
    }

    /// Cumulative CPU of a job: the cpu and cpu.sys series, peaks, sparkline.
    private func recordCpu(_ j: Job, _ now: Int64, _ dt: Double, _ cs: CpuStat) {
        if j.cpuBase == nil { j.cpuBase = cs }
        if let p = j.prevCpu, dt > 0 {
            let d = Double(subSatU(cs.usageUs, p.usageUs))
            j.cpuDeltaUs = d
            let cores = d / 1e6 / dt
            files.record(j, now, S_CPU, sat64((cores * 100).rounded()))
            let sysCores = Double(subSatU(cs.systemUs, p.systemUs)) / 1e6 / dt
            files.record(j, now, S_CPU_SYS, sat64((sysCores * 100).rounded()))
            j.coresMax = max(j.coresMax, cores)
            let b = satInt(min((cores * 4).rounded(), 255))
            j.hist[max(b, 0)] &+= 1
            j.spark[j.sparkHead] = Float(cores)
            j.sparkHead = (j.sparkHead + 1) % j.spark.count
        }
        j.prevCpu = cs
        j.cpu = cs
    }

    /// Memory in use now (bytes): the mem series, average and peak.
    private func recordMem(_ j: Job, _ now: Int64, _ cur: UInt64) {
        files.record(j, now, S_MEM, Int64(cur >> 20))
        j.memSum += Double(cur)
        j.memN += 1
        j.memPeak = max(j.memPeak, cur)
    }

    /// Cumulative disk bytes read and written: the io.r and io.w series.
    private func recordIo(_ j: Job, _ now: Int64, _ dt: Double, _ io: [UInt64]) {
        if j.ioBase == nil { j.ioBase = io }
        if let p = j.prevIo, dt > 0 {
            files.record(j, now, S_IO_R, sat64(sig(Double(subSatU(io[0], p[0])) / 1024 / dt, 2)))
            files.record(j, now, S_IO_W, sat64(sig(Double(subSatU(io[1], p[1])) / 1024 / dt, 2)))
        }
        j.prevIo = io
        j.io = io
    }

    #if os(macOS)
    // ------------------------------------------------------------ macOS trees

    /// The process table: one KERN_PROC_ALL snapshot, sorted by ppid. struct
    /// kinfo_proc (LP64, arm64 and x86_64) is 648 bytes; kp_proc.p_starttime
    /// (timeval) at 0, p_pid at 40, kp_eproc.e_ppid at 560.
    private func tableLoad() -> Bool {
        let kp = 648
        procs.removeAll(keepingCapacity: true)
        var mib: [Int32] = [CTL_KERN, KERN_PROC, KERN_PROC_ALL]
        for _ in 0..<4 {
            var need = 0
            if raw.count < 64 * kp {
                if sysctl(&mib, 3, nil, &need, nil, 0) != 0 { return false }
                raw = [UInt8](repeating: 0, count: need + need / 4 + 16 * kp)
            }
            var n = raw.count
            let rc = raw.withUnsafeMutableBytes { sysctl(&mib, 3, $0.baseAddress, &n, nil, 0) }
            if rc != 0 {
                // ENOMEM: the table grew past the buffer
                need = 0
                if sysctl(&mib, 3, nil, &need, nil, 0) != 0 { return false }
                raw = [UInt8](repeating: 0, count: max(need + need / 4, raw.count * 2))
                continue
            }
            raw.withUnsafeBytes { b in
                for i in 0..<(n / kp) {
                    let o = i * kp
                    let sec = b.loadUnaligned(fromByteOffset: o, as: Int64.self)
                    let usec = b.loadUnaligned(fromByteOffset: o + 8, as: Int32.self)
                    procs.append(ProcEntry(pid: b.loadUnaligned(fromByteOffset: o + 40, as: Int32.self),
                                           ppid: b.loadUnaligned(fromByteOffset: o + 560, as: Int32.self),
                                           startUs: UInt64(max(sec, 0)) &* 1_000_000 &+ UInt64(max(usec, 0))))
                }
            }
            sortProcEntries(&procs)
            return true
        }
        return false
    }

    /// proc_pid_rusage: v6 for energy, v4 before macOS 14.
    private func readUsage(_ pid: Int32) -> ProcUsage? {
        guard let fn = rusageFn else { return nil }
        var v6 = true
        if ri.withUnsafeMutableBytes({ fn(pid, 6, $0.baseAddress) }) != 0 {
            v6 = false
            if v6Ok || ri.withUnsafeMutableBytes({ fn(pid, 4, $0.baseAddress) }) != 0 { return nil }
        }
        if v6 { v6Ok = true }
        let num = tbNum, den = tbDen
        func ns(_ x: UInt64) -> UInt64 { (x > UInt64.max / num ? UInt64.max : x * num) / den }
        let f = 2  // after the 16-byte UUID
        return ProcUsage(u: ns(ri[f + 0]), s: ns(ri[f + 1]), cu: ns(ri[f + 10]), cs: ns(ri[f + 11]),
                         rd: ri[f + 16], wr: ri[f + 17], e: v6 ? ri[f + 40] : 0, mem: ri[f + 7], hasE: v6)
    }

    private static func treeUnit(_ l: Lease) -> String {
        if !l.runUnit.isEmpty { return l.runUnit }
        if !l.unit.isEmpty { return l.unit }
        return "pid-\(l.pid)"
    }

    private func sampleTree(_ j: Job, _ now: Int64, _ nowNs: UInt64) {
        guard let tr = j.tree else { return }
        if j.treeStart == 0 {
            for p in procs where p.pid == j.treeRoot { j.treeStart = p.startUs }
            if j.treeStart == 0 {
                j.alive = false
                return
            }
        }
        if !tr.sample(procs, j.treeRoot, j.treeStart, { readUsage($0) }) {
            j.alive = false
            return
        }
        j.lastSeen = now
        let dt = j.prevNs > 0 ? Double(subSatU(nowNs, j.prevNs)) / 1e9 : 0
        j.cpuDeltaUs = 0
        // a root older than the grant (hold --pid of a shell): its earlier CPU
        // time is not the job's
        if j.cpuBase == nil {
            let rootS = Double(j.treeStart) / 1e6
            if j.lease.granted > 0 && rootS < j.lease.granted - 2 { j.lifeBase = (tr.u, tr.s) }
        }
        var cs = CpuStat()
        cs.userUs = subSatU(tr.u, j.lifeBase.0) / 1000
        cs.systemUs = subSatU(tr.s, j.lifeBase.1) / 1000
        cs.usageUs = cs.userUs &+ cs.systemUs
        recordCpu(j, now, dt, cs)
        recordMem(j, now, tr.mem)
        recordIo(j, now, dt, [tr.rd, tr.wr])
        if tr.hasE {
            if let pe = j.prevE, dt > 0 {
                let ej = Double(subSatU(tr.e, pe)) / 1e9
                j.eCpuJ += ej
                files.record(j, now, S_W, sat64((ej / dt * 10).rounded()))
            }
            j.prevE = tr.e
        }
        j.prevNs = nowNs
    }

    /// Leases with a pid become jobs; each job's process tree is walked in one
    /// process table snapshot.
    private func tickTrees(_ now: Int64, _ pt: inout UInt64) {
        refreshLeases(true)
        mark(0, &pt)
        for j in jobs { j.alive = false }
        var wantNew = false
        for l in leases where l.pid > 0 {
            guard let j = jobs.first(where: { $0.lease.id == l.id }) else {
                wantNew = true
                continue
            }
            if Int64(j.treeRoot) != l.pid {
                // the lease's pid changed (a restarted unit or pidfile): follow
                // the new tree; the job's totals keep counting
                j.treeRoot = Int32(l.pid)
                j.treeStart = 0
                j.tree?.clear()
                j.unit = short(Self.treeUnit(l))
            }
            j.alive = true
        }
        if !wantNew && !jobs.contains(where: { $0.alive }) { return }
        if !tableLoad() { return }
        mark(1, &pt)
        // a lease becomes a job once its process is seen (a lease whose
        // process has ended is not tracked again)
        if wantNew {
            for l in leases where l.pid > 0 && !jobs.contains(where: { $0.lease.id == l.id }) {
                if jobs.count >= MAX_JOBS { break }
                if !procs.contains(where: { Int64($0.pid) == l.pid }) { continue }
                let j = Job(l, Self.treeUnit(l), now)
                j.tree = ProcTree()
                j.treeRoot = Int32(l.pid)
                restore(j)
                jobs.append(j)
            }
        }
        let nowNs = monoNs()
        for j in jobs where j.alive { sampleTree(j, now, nowNs) }
        mark(2, &pt)
    }
    #endif

    /// Map NVML per-process VRAM and SM util to jobs via /proc/PID/cgroup.
    /// NVML per-process queries cost ~1.5 ms each, so they run every 10 s and
    /// the values are held in between (also skipped when no job is running).
    private func sampleGpu(_ col: Collector, _ now: Int64) {
        #if os(Linux)
        guard let nv = col.nv else { return }
        let any = jobs.contains { $0.alive }
        if any && now &- lastGpuQuery >= GPU_EVERY {
            lastGpuQuery = now
            for j in jobs {
                j.vramNow = 0
                j.smNow = 0
                j.smSeen = false
            }
            for d in 0..<nv.n {
                var pt = threadCpuNs()
                let procs = nv.processes(d)
                mark(6, &pt)
                for p in procs {
                    guard let j = jobOfPid(p.pid) else { continue }
                    if p.usedGpuMemory < 1 << 50 { j.vramNow &+= p.usedGpuMemory }
                }
                mark(6, &pt)
                let ps = nv.processUtil(d)
                mark(7, &pt)
                // several samples per pid are possible: average them per pid
                for (k, u) in ps.enumerated() {
                    if ps[0..<k].contains(where: { $0.pid == u.pid }) { continue }
                    var sum = 0.0, cnt = 0.0
                    for e in ps[k...] where e.pid == u.pid {
                        sum += Double(e.smUtil)
                        cnt += 1
                    }
                    guard let j = jobOfPid(u.pid) else { continue }
                    j.smNow += sum / cnt
                    j.smSeen = true
                }
            }
            for j in jobs { j.smNow = min(j.smNow, 100) }
        }
        for j in jobs where j.alive {
            j.vramPeak = max(j.vramPeak, j.vramNow)
            if j.smSeen {
                j.smSum += j.smNow
                j.smN += 1
                if j.smNow > 0 { j.gpuActiveS += Double(JOB_INTERVAL) }
            }
        }
        #endif
    }

    private func jobOfPid(_ pid: UInt32) -> Job? {
        guard let text = try? readFile("/proc/\(pid)/cgroup", max: 64 << 10), let cg = cgroupV2Path(text[...]) else { return nil }
        let cgs = String(decoding: cg, as: UTF8.self)
        return jobs.first { $0.alive && cgs.contains($0.unit) }
    }

    // ------------------------------------------------------------ files

    private func finish(_ j: Job, _ now: Int64) {
        files.flushBlock(j)
        j.close()
        var b = ""
        summaryJson(&b, j, now)
        b += "\n"
        guard let fd = try? openAppend(joinPath(files.dir, "\(monthName(now)).jsonl")) else { return }
        defer { closeFd(fd) }
        if writeAll(fd, b) { fsyncFull(fd) }
    }

    /// Persist live accumulators so a daemon restart keeps job energy and peaks.
    private func persist() {
        var b = ""
        for j in jobs where j.alive {
            b += "\(j.unit) \(j.start) \(zf(j.eCpuJ, 3)) \(zf(j.eGpuJ, 3)) \(zf(j.coresMax, 3)) \(j.memPeak) \(j.vramPeak) \(zf(j.smSum, 1)) \(j.smN) \(zf(j.gpuActiveS, 1))\n"
        }
        try? writeAtomic(files.dir, "live.state", Array(b.utf8))
    }

    private func restore(_ j: Job) {
        guard let data = try? readFile(joinPath(files.dir, "live.state"), max: 1 << 20) else { return }
        let text = String(decoding: data, as: UTF8.self)
        for line in text.split(separator: "\n") {
            var f = line.split(separator: " ").makeIterator()
            guard let u = f.next(), u == j.unit else { continue }
            func next() -> String { f.next().map(String.init) ?? "0" }
            j.start = Int64(next()) ?? j.start
            j.eCpuJ = finiteOr0(Double(next()))
            j.eGpuJ = finiteOr0(Double(next()))
            j.coresMax = finiteOr0(Double(next()))
            j.memPeak = UInt64(next()) ?? 0
            j.vramPeak = UInt64(next()) ?? 0
            j.smSum = finiteOr0(Double(next()))
            j.smN = UInt64(next()) ?? 0
            j.gpuActiveS = finiteOr0(Double(next()))
            return
        }
    }

    private func retention(_ now: Int64) {
        let (cw, co) = now.subtractingReportingOverflow(retentionS)
        let cutoff = co ? Int64.min : cw
        for name in listDir(files.dir) {
            var old = false
            if name.hasSuffix(".vjs") {
                guard let d = Int64(name.dropLast(4)) else { continue }
                old = d.addingReportingOverflow(86400).overflow ? false : d + 86400 < cutoff
            } else if name.utf8.count == 13 && name.hasSuffix(".jsonl") {
                // YYYY-MM.jsonl: drop when the whole month is past the cutoff
                let b = Array(name.utf8)
                guard let y = Int(String(decoding: b[0..<4], as: UTF8.self)), let m = Int(String(decoding: b[5..<7], as: UTF8.self)) else { continue }
                let monthEnd = m == 12 ? monthStart(y + 1, 1) : monthStart(y, m + 1)
                old = monthEnd < cutoff
            }
            if old { _ = removeFile(joinPath(files.dir, name)) }
        }
    }

    // ------------------------------------------------------------ API

    /// JSON for the 'j' request: `{"live":[...],"done":[...]}`, with summaries
    /// of jobs that ended at or after `since` (none when `since` is 0).
    func writeJSON(_ out: inout String, _ since: Int64) {
        let now = vitalsNow()
        out += "{\"live\":["
        var first = true
        for j in jobs where j.alive {
            if !first { out += "," }
            first = false
            liveJson(&out, j, now)
        }
        out += "],\"done\":["
        if since > 0 { appendSummaries(files.dir, since, &out) }
        // agent-coord is optional: say whether its state file exists
        out += fileExists(agentCoordDir + "/state.json") ? "],\"agent_coord\":true}" : "],\"agent_coord\":false}"
    }

    /// Series of one job (lease id or unit) as a query result (tier "job").
    func series(_ key: String) -> QueryResult {
        let live = jobs.last { $0.lease.id == key || $0.unit == key }
        var res = readJobSeries(files.dir, key, live?.start ?? 0)
        if let j = live, j.blockUsed {
            for si in 0..<NS { res.addRawSlots(si, j.blockStart, JOB_INTERVAL, j.block[si], JOB_SERIES_SCALES[si]) }
        }
        return res
    }

    /// Flush blocks and persist live accumulators (also done on deinit).
    func shutdown() {
        if shut { return }
        shut = true
        persist()
        for j in jobs {
            files.flushBlock(j)
            j.close()
        }
    }

    /// Tracked jobs (live and recently ended), for bench-jobs.
    var jobCount: Int { jobs.count }

    /// Thread CPU ns per phase since the last reset, for bench-jobs.
    func profile() -> [(String, UInt64)] { Array(zip(PROF_NAMES, profNs)) }

    func resetProfile() { profNs = [UInt64](repeating: 0, count: 8) }
}

@inline(__always) private func vitalsNow() -> Int64 { now() }

@inline(__always) private func finiteOr0(_ v: Double?) -> Double {
    guard let v = v, v.isFinite else { return 0 }
    return v
}

private func parseLease(_ x: JSON) -> Lease? {
    guard case .obj = x else { return nil }
    var l = Lease()
    l.id = short(x.str("id"))
    l.agent = short(x.str("agent"))
    l.label = short(x.str("label"))
    l.repo = short(x.str("repo"))
    l.runUnit = short(x.str("run_unit"))
    l.unit = short(x.str("unit"))
    l.cores = x.num("cores") ?? 0
    l.mem = x.num("mem") ?? 0
    l.granted = x.num("granted") ?? 0
    if let pid = x.num("pid"), pid >= 1, pid <= Double(Int32.max) { l.pid = Int64(pid) }
    if let items = x["locks"]?.array {
        for it in items {
            guard let s = it.string else { continue }
            if s == "gpu" { l.gpuLock = true }
            let sep = l.locks.isEmpty ? 0 : 1
            if l.locks.utf8.count + sep + s.utf8.count > STR_MAX { break }
            if sep == 1 { l.locks += "," }
            l.locks += s
        }
    }
    return l.id.isEmpty ? nil : l
}

/// The byte range of the top-level "leases": [...] array of agent-coord's state.json.
func leasesSlice(_ b: [UInt8]) -> Range<Int>? {
    let key = Array("\"leases\"".utf8)
    guard b.count >= key.count else { return nil }
    var at: Int? = nil
    for i in 0...(b.count - key.count) where b[i] == 34 && b[i..<(i + key.count)].elementsEqual(key) {
        at = i
        break
    }
    guard var i = at.map({ $0 + key.count }) else { return nil }
    while i < b.count && b[i] != UInt8(ascii: "[") {
        if ![32, 58, 10, 9, 13].contains(b[i]) { return nil }
        i += 1
    }
    let start = i
    var depth = 0
    var inStr = false
    while i < b.count {
        let ch = b[i]
        if inStr {
            if ch == UInt8(ascii: "\\") { i += 1 } else if ch == 34 { inStr = false }
        } else {
            switch ch {
            case 34: inStr = true
            case UInt8(ascii: "["), UInt8(ascii: "{"): depth += 1
            case UInt8(ascii: "]"), UInt8(ascii: "}"):
                if depth == 0 { return nil }
                depth -= 1
                if depth == 0 { return start..<(i + 1) }
            default: break
            }
        }
        i += 1
    }
    return nil
}

func leasesSlice(_ s: String) -> String? {
    let b = Array(s.utf8)
    return leasesSlice(b).map { String(decoding: b[$0], as: UTF8.self) }
}

// ---------------------------------------------------------------- JSON

private func kv(_ b: inout String, _ key: String, _ v: String) {
    b += ","
    jsonWrite(&b, key)
    b += ":"
    b += v
}

private func coresP95(_ j: Job) -> Double {
    let n = j.hist.reduce(UInt64(0)) { $0 + UInt64($1) }
    if n == 0 { return 0 }
    let target = (n * 95 + 99) / 100
    var acc: UInt64 = 0
    for (i, x) in j.hist.enumerated() {
        acc += UInt64(x)
        if acc >= target { return Double(i) / 4 }
    }
    return j.coresMax
}

private func commonJson(_ b: inout String, _ j: Job, _ now: Int64) {
    b += "{\"v\":1,\"lease\":"
    jsonWrite(&b, j.lease.id)
    b += ",\"unit\":"
    jsonWrite(&b, j.unit)
    b += ",\"label\":"
    jsonWrite(&b, j.lease.label)
    b += ",\"as\":"
    jsonWrite(&b, j.lease.agent)
    b += ",\"repo\":"
    jsonWrite(&b, j.lease.repo)
    b += ",\"locks\":"
    jsonWrite(&b, j.lease.locks)
    kv(&b, "start", "\(j.start)")
    kv(&b, "wall", "\(now &- j.start)")
    kv(&b, "res_cores", zf(j.lease.cores, 2))
    kv(&b, "res_mem", zf(j.lease.mem, 0))
    let base = j.cpuBase ?? j.cpu
    let userS = Double(subSatU(j.cpu.userUs, base.userUs)) / 1e6
    let sysS = Double(subSatU(j.cpu.systemUs, base.systemUs)) / 1e6
    // CPU time since the cgroup was created when we saw it from the start
    let totalUser = Double(j.cpu.userUs) / 1e6
    let totalSys = Double(j.cpu.systemUs) / 1e6
    kv(&b, "cpu_user_s", zf(totalUser, 1))
    kv(&b, "cpu_sys_s", zf(totalSys, 1))
    kv(&b, "cpu_seen_s", zf(userS + sysS, 1))
    let wall = Double(max(now &- j.start, 1))
    // without a grant time the cgroup may predate what we saw: use observed CPU only
    let avg = j.lease.granted > 0 ? (totalUser + totalSys) / wall : (userS + sysS) / Double(max(now &- j.seenStart, 1))
    kv(&b, "cores_avg", zf(avg, 2))
    kv(&b, "cores_p95", zf(coresP95(j), 2))
    kv(&b, "cores_max", zf(j.coresMax, 2))
    kv(&b, "mem_peak", "\(j.memPeak)")
    kv(&b, "mem_avg", zf(j.memN > 0 ? j.memSum / Double(j.memN) : 0, 0))
    kv(&b, "io_r", "\(j.io[0])")
    kv(&b, "io_w", "\(j.io[1])")
    if j.tree != nil {
        // macOS process trees: no pressure, no per-process GPU
        b += ",\"psi_cpu_s\":null,\"psi_mem_s\":null,\"psi_io_s\":null,\"vram_peak\":null,\"sm_avg\":null,\"gpu_active_s\":null"
    } else {
        kv(&b, "psi_cpu_s", zf(Double(j.psiUs[0]) / 1e6, 1))
        kv(&b, "psi_mem_s", zf(Double(j.psiUs[1]) / 1e6, 1))
        kv(&b, "psi_io_s", zf(Double(j.psiUs[2]) / 1e6, 1))
        kv(&b, "vram_peak", "\(j.vramPeak)")
        kv(&b, "sm_avg", zf(j.smN > 0 ? j.smSum / Double(j.smN) : 0, 1))
        kv(&b, "gpu_active_s", zf(j.gpuActiveS, 0))
    }
    kv(&b, "e_cpu_wh", zf(j.eCpuJ / 3600, 3))
    kv(&b, "e_gpu_wh", zf(j.eGpuJ / 3600, 3))
    kv(&b, "e_wh", zf((j.eCpuJ + j.eGpuJ) / 3600, 3))
}

private func summaryJson(_ b: inout String, _ j: Job, _ now: Int64) {
    commonJson(&b, j, now)
    kv(&b, "end", "\(now)")
    b += "}"
}

private func liveJson(_ b: inout String, _ j: Job, _ now: Int64) {
    commonJson(&b, j, now)
    b += ",\"now\":{"
    var first = true
    for si in 0..<NS where j.last[si] != MISSING {
        if !first { b += "," }
        first = false
        jsonWrite(&b, JOB_SERIES_NAMES[si])
        b += ":" + zf(Double(j.last[si]) / Double(JOB_SERIES_SCALES[si]))
    }
    b += "},\"spark\":["
    for i in 0..<j.spark.count {
        if i > 0 { b += "," }
        let x = j.spark[(j.sparkHead + i) % j.spark.count]
        b += x.isNaN ? "null" : zf32(x, 2)
    }
    b += "]}"
}

// ---------------------------------------------------------------- reading

/// The CRC-checked frames of a .vjs file (payload ranges); stops at a torn or bad frame.
func jobFrames(_ data: [UInt8]) -> [Range<Int>] {
    var out: [Range<Int>] = []
    var pos = 0
    while data.count - pos >= 8 {
        let len = Int(le32(data, pos))
        let crc = le32(data, pos + 4)
        if len > data.count - pos - 8 { break }
        let r = (pos + 8)..<(pos + 8 + len)
        if crc32(data[r]) != crc { break }
        out.append(r)
        pos += 8 + len
    }
    return out
}

/// Every block of job `key` (lease id or unit) from jobs/*.vjs, as a query
/// result at 2 s steps (coarser when the span exceeds ~4000 buckets).
func readJobSeries(_ dir: String, _ key: String, _ startHint: Int64) -> QueryResult {
    var days = listDir(dir).compactMap { n -> Int64? in
        guard n.hasSuffix(".vjs"), let d = Int64(n.dropLast(4)) else { return nil }
        return d
    }.filter { !(startHint > 0 && $0 &+ 86400 < startHint) }
    days.sort()
    let keyB = Array(key.utf8)
    var lo = Int64.max, hi = Int64.min
    var blocks: [Reader] = []
    for d in days {
        guard let data = try? readFile(joinPath(dir, "\(d).vjs"), max: 1 << 30) else { continue }
        for fr in jobFrames(data) {
            var r = Reader(data, from: fr.lowerBound, to: fr.upperBound)
            guard let lr = try? r.vstr(), let ur = try? r.vstr() else { continue }
            if !data[lr].elementsEqual(keyB) && !data[ur].elementsEqual(keyB) { continue }
            // a CRC-valid block with an absurd start would overflow time math (Zig panics near i64 max)
            guard let st = try? r.i64le(), st <= SANE_TIME, st >= -SANE_TIME else { continue }
            lo = min(lo, st)
            hi = max(hi, st + Int64(JOB_BLOCK_SLOTS) * IV)
            blocks.append(Reader(data, from: fr.lowerBound, to: fr.upperBound))
        }
    }
    if startHint > 0 {
        lo = min(lo, startHint - modE(startHint, IV))
        hi = max(hi, now() &+ IV)
    }
    if lo > hi {
        lo = 0
        hi = IV
    }
    // keep at most ~4000 buckets
    let span = hi.subtractingReportingOverflow(lo).overflow ? Int64.max : hi - lo
    let raw = min(max(IV, (span > Int64.max - 3999 ? Int64.max : span + 3999) / 4000), Int64(UInt32.max / 2))
    var step = UInt32(raw)
    step += (JOB_INTERVAL - step % JOB_INTERVAL) % JOB_INTERVAL
    var res = QueryResult(JOB_SERIES_NAMES, lo, hi, step, "job")
    for i in res.series.indices { res.series[i].scale = JOB_SERIES_SCALES[i] }
    var u: [UInt64] = []
    var col = [Int64](repeating: 0, count: JOB_BLOCK_SLOTS)
    var col32 = [Int32](repeating: 0, count: JOB_BLOCK_SLOTS)
    for var r in blocks {
        guard (try? r.vstr()) != nil, (try? r.vstr()) != nil, let st = try? r.i64le(), let iv = try? r.u32le(),
              let n = try? r.u32le(), let ns = try? r.varint() else { continue }
        if Int(n) != JOB_BLOCK_SLOTS || iv != JOB_INTERVAL { continue }
        for _ in 0..<min(ns, 1024) {
            guard let nr = try? r.vstr(), let scale = try? r.varint() else { break }
            do { try decodeColumn(&r, &col, at: 0, n: JOB_BLOCK_SLOTS, &u) } catch { break }
            let name = String(decoding: r.data[nr], as: UTF8.self)
            guard let si = JOB_SERIES_NAMES.firstIndex(of: name) else { continue }
            for k in 0..<JOB_BLOCK_SLOTS {
                let v = col[k]
                col32[k] = v == MISSING ? Int32.min : Int32(clamping: max(v, Int64(Int32.min) + 1))
            }
            res.addRawSlots(si, st, iv, col32, UInt32(clamping: scale))
        }
    }
    return res
}

/// "YYYY-MM" (UTC) of a timestamp.
func monthName(_ ts: Int64) -> String {
    // civil from days (Howard Hinnant)
    // clamped to the end of year 9999, as Zig main
    let z = min(max(ts, 0), 253_402_300_799) / 86400 + 719468
    let era = z / 146097
    let doe = z - era * 146097
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100)
    let mp = (5 * doy + 2) / 153
    let m = mp < 10 ? mp + 3 : mp - 9
    let y = yoe + era * 400 + (m <= 2 ? 1 : 0)
    return pad0(Int(y), 4) + "-" + pad0(Int(m), 2)
}

/// Unix time of the first second of month `m` (1-12) of year `y`, UTC.
func monthStart(_ y: Int, _ m: Int) -> Int64 {
    // days from civil (Howard Hinnant)
    let yy = Int64(m <= 2 ? y - 1 : y)
    let era = yy >= 0 ? yy / 400 : (yy - 399) / 400
    let yoe = yy - era * 400
    let mp = Int64((m + 9) % 12)
    let doy = (153 * mp + 2) / 5
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy
    return (era * 146097 + doe - 719468) * 86400
}

/// Append summary objects (comma-separated) of jobs that ended at or after `since`.
func appendSummaries(_ dir: String, _ since: Int64, _ out: inout String) {
    var names = listDir(dir).filter { $0.utf8.count == 13 && $0.hasSuffix(".jsonl") }
    names.sort()
    let sinceMonth = Array(monthName(since).utf8)
    var first = true
    for name in names {
        if Array(name.utf8.prefix(7)).lexicographicallyPrecedes(sinceMonth) { continue }
        guard let data = try? readFile(joinPath(dir, name), max: 256 << 20) else { continue }
        forEachLine(data[...]) { line in
            if line.count < 2 || line.first != UInt8(ascii: "{") || line.last != UInt8(ascii: "}") { return }
            let key = Array("\"end\":".utf8)
            var at: Int? = nil
            var i = line.startIndex
            while i + key.count <= line.endIndex {
                if line[i] == 34 && line[i..<(i + key.count)].elementsEqual(key) {
                    at = i + key.count
                    break
                }
                i += 1
            }
            guard let a = at else { return }
            var e = a
            while e < line.endIndex && ((line[e] >= 48 && line[e] <= 57) || line[e] == UInt8(ascii: "-")) { e += 1 }
            guard let end = parseI64(line[a..<e]), end >= since else { return }
            if !first { out += "," }
            first = false
            out += String(decoding: line, as: UTF8.self)
        }
    }
}

// ---------------------------------------------------------------- bench

/// bench-jobs: per-phase thread CPU of the job tracker over -n ticks (2 s apart).
func benchJobs(_ cfg: Config, _ args: Args) -> Int32 {
    let n = UInt64(max(Int(args.opt("-n") ?? "20") ?? 20, 1))
    let reg = Registry()
    let col: Collector
    let tr: JobTracker
    do {
        col = try Collector(reg)
        tr = try JobTracker(cfg)
    } catch {
        fail(error)
    }
    let s = Sample()
    var t = now()
    t -= modE(t, 2)
    for _ in 0..<2 {
        s.reset(reg.count, now())
        col.sample(reg, s)
        tr.tick(t, col)
        t += 2
        sleepMs(1000)
    }
    tr.resetProfile()
    for _ in 0..<n {
        sleepMs(2000)
        s.reset(reg.count, now())
        col.sample(reg, s)
        tr.tick(t, col)
        t += 2
    }
    var o = ""
    var total: UInt64 = 0
    for (name, ns) in tr.profile() {
        o += "\(name): \(ns / n / 1000) us/tick\n"
        total &+= ns
    }
    o += "total: \(total / n / 1000) us/tick (\(tr.jobCount) jobs)\n"
    say(o)
    return 0
}

/// Job tracking is off in the daemon's config.
let jobsMsgOff = "job tracking is off on this host (jobs = false in its vitals config)"
/// The daemon predates job tracking on this OS (no `jobs` info key).
let jobsMsgOld = "this host's vitals daemon does not track agent-coord jobs (an older version)"
/// No agent-coord state on the host: agent-coord is optional.
let jobsMsgNoAgentCoord = "agent-coord not found on this host (no state.json): no jobs to track"

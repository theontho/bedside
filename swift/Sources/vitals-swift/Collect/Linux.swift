// Linux sampler: /proc and /sys through files kept open and re-read with
// pread, NVML through dlopen, RAPL directly or through the vitals-rapl
// helper. No process is spawned per sample.
#if os(Linux)

let LX_MAX_CORES = 256
private let MAX_ITEMS = 32
private let RESCAN_NS: UInt64 = 60_000_000_000
private let SLOW_NS: UInt64 = 30_000_000_000
private let SLOW_DEV_NS: UInt64 = 10_000_000_000
private let USER_HZ = 100.0
private let MEDIUM_NS: UInt64 = 5_000_000_000
private let MAX_CORETEMPS = 128
private let PHASES = ["temps", "rapl", "nvml", "amd", "procs", "stat", "psi", "mem", "disk+net"]

@inline(__always) func openRO(_ path: String) -> Int32 { open(path, O_RDONLY | O_CLOEXEC) }

/// pread from offset 0 until EOF. The buffer grows (to 64 MiB) when the
/// file does not fit, so nothing is silently truncated (Zig's fixed
/// /proc/stat and mounts buffers cut big hosts short).
func preadAll(_ fd: Int32, _ buf: inout [UInt8]) -> Bytes? {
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
        if n < buf.count || buf.count >= 64 << 20 { return buf[0..<n] }
        buf = [UInt8](repeating: 0, count: buf.count * 2)
    }
}

private struct DiskState {
    var name: [UInt8]
    var ids: [Int] // r w u
    var prev: [UInt64]? = nil
    var seen = true
}

private struct NetState {
    var name: String
    var nameB: [UInt8]
    var kind: String
    var ids: [Int] // rx tx rxtot txtot
    var prev: [UInt64]? = nil
    var seen = true
}

private struct TempState {
    var name: String
    var fd: Int32
    var id: Int
    var last: Int64? = nil
}

private struct AmdState {
    var apu: Bool
    var busy: Int32 = -1, vram: Int32 = -1, gtt: Int32 = -1, power: Int32 = -1, metrics: Int32 = -1, temp: Int32 = -1
    var vramTotal: UInt64
    var gttTotal: UInt64
    /// u vram vramt gtt gttt pw cpu soc gfx t (-1 = none)
    var ids = [Int](repeating: -1, count: 10)
}

/// (v + 500) div_euclid 1000, overflow-free.
@inline(__always) private func milliToUnit(_ v: Int64) -> Int64 {
    let (s, o) = v.addingReportingOverflow(500)
    let x = o ? Int64.max : s
    return x >= 0 ? x / 1000 : -((-(x + 1)) / 1000) - 1
}

@inline(__always) private func subSat(_ a: UInt64, _ b: UInt64) -> UInt64 { a > b ? a - b : 0 }

final class LinuxCollector: Collecting {
    var shared = Shared()
    var nv: Nvml?
    private var buf = [UInt8](repeating: 0, count: 256 * 1024)
    private var smallBuf = [UInt8](repeating: 0, count: 4096)
    private var coresPrev = [UInt64](repeating: 0, count: LX_MAX_CORES * TICKS)
    private var coresCur = [UInt64](repeating: 0, count: LX_MAX_CORES * TICKS)
    private var ncores = 0
    private var totalPrev: [UInt64]? = nil
    private var forksPrev: UInt64? = nil
    private var prevNs: UInt64 = 0
    private let fStat = openRO("/proc/stat")
    private let fLoad = openRO("/proc/loadavg")
    private let fMem = openRO("/proc/meminfo")
    private let fVm = openRO("/proc/vmstat")
    private let fDisk = openRO("/proc/diskstats")
    private let fNet = openRO("/proc/net/dev")
    private let fPsi = [openRO("/proc/pressure/cpu"), openRO("/proc/pressure/memory"), openRO("/proc/pressure/io")]
    private var psiPrev: [[UInt64?]] = [[nil, nil], [nil, nil], [nil, nil]]
    private var vmPrev: VmStat? = nil
    private let fArc = openRO("/proc/spl/kstat/zfs/arcstats")
    private var arcPrev: ArcStats? = nil
    private var zram: [Int32] = []
    private var disks: [DiskState] = []
    private var nets: [NetState] = []
    private var temps: [TempState] = []
    private var amd: [AmdState] = []
    private var nvIds: [[Int]] = []
    private var nvSlow: [(Double?, UInt32?, Int32?)] = []
    private var lastSlowDev: UInt64? = nil
    private var nvPaged = 0
    private var rapl = Rapl(inactive: true)
    private var lastScan: UInt64 = 0
    private var lastSlow: UInt64? = nil
    private var cpuName = "CPU"
    private let fs = FsCollector()
    private var bootTime: Int64? = nil
    /// CPU frequency: scaling_cur_freq per CPU (kHz), else /proc/cpuinfo
    private var freq: [Int32] = []
    private var fCpuinfo: Int32 = -1
    private var mhzLast: Double? = nil
    private var lastMedium: UInt64? = nil
    /// Intel coretemp "Core K" inputs and their last values
    private var ctFiles: [Int32] = []
    private var ctLast: [Int64?] = []
    /// per logical CPU: (coretemp slot, t.c.N series id); slot -1 = none
    private var ctOfCpu = [(Int, Int)](repeating: (-1, 0), count: LX_MAX_CORES)
    private var ctScanned = false
    private var coreIds = [Int](repeating: 0, count: LX_MAX_CORES)
    private var profileOn = false
    private var profNs = [UInt64](repeating: 0, count: 9)
    /// every hwmon reading: the sensors panel (on demand), t.board and fan.N
    private let hw = Hwmon()
    private var boardId: Int? = nil
    private var fanIds: [Int] = []
    private var fanItems: [Int] = []
    private var battId: Int? = nil

    // series ids (-1: not registered)
    private var idCpu = 0, idUsr = 0, idSys = 0, idIow = 0, idNice = 0, idLoad = [0, 0, 0], idMhz = -1
    private var idRun = 0, idBlk = 0, idForks = 0, idPsi = [Int](repeating: 0, count: 6)
    private var idMtotal = 0, idMavail = 0, idMused = 0, idMcache = 0, idMfree = 0, idMwired = 0, idMapp = 0
    private var idSwused = 0, idSwtotal = 0, idSwin = 0, idSwout = 0, idMajflt = 0
    private var idZorig = -1, idZmem = -1, idArc = -1, idArchit = -1, idPkg = -1, idCore = -1, idProcs = 0, idAg = [0, 0, 0]

    init(_ reg: Registry) throws {
        registerFixed(reg)
        readCpuName()
        openFreq(reg)
        nv = Nvml.load()
        if let nv = nv {
            _ = nv.read(0, slow: true)
            nvPaged = Nvml.pageOutInitMemory()
            let names = ["u", "mu", "mem", "memt", "pw", "pl", "t", "sm", "mclk", "thr", "fan", "ps"]
            for i in 0..<nv.n {
                nvIds.append(names.enumerated().map { k, n in reg.add("g\(i).\(n)", k == 4 ? 10 : 1) })
                nvSlow.append((nil, nil, nil))
            }
        }
        rapl = Rapl()
        if rapl.mode != .none {
            idPkg = reg.add("p.pkg", 10)
            idCore = reg.add("p.core", 10)
        }
        rescan(reg)
        lastScan = monoNs()
    }

    deinit {
        var all = [fStat, fLoad, fMem, fVm, fDisk, fNet, fArc, fCpuinfo] + fPsi + zram + freq + ctFiles + temps.map { $0.fd }
        for a in amd { all += [a.busy, a.vram, a.gtt, a.power, a.metrics, a.temp] }
        for fd in all where fd >= 0 { closeFd(fd) }
    }

    private func registerFixed(_ r: Registry) {
        idCpu = r.add("cpu", 10)
        idUsr = r.add("cpu.usr", 1)
        idSys = r.add("cpu.sys", 1)
        idIow = r.add("cpu.iow", 1)
        idNice = r.add("cpu.nice", 1)
        idLoad = [r.add("load1", 100), r.add("load5", 100), r.add("load15", 100)]
        idRun = r.add("procs.run", 1)
        idBlk = r.add("procs.blk", 1)
        idForks = r.add("forks", 1)
        idPsi = ["psi.cpu", "psi.cpu.f", "psi.mem", "psi.mem.f", "psi.io", "psi.io.f"].map { r.add($0, 1) }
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
        idAg = [r.add("ag.claude", 1), r.add("ag.codex", 1), r.add("ag.node", 1)]
        if fArc >= 0 {
            idArc = r.add("arc.size", 1)
            idArchit = r.add("arc.hit", 1)
        }
    }

    private func openFreq(_ reg: Registry) {
        for i in 0..<LX_MAX_CORES {
            let fd = openRO("/sys/devices/system/cpu/cpu\(i)/cpufreq/scaling_cur_freq")
            if fd < 0 { break }
            freq.append(fd)
        }
        if freq.isEmpty {
            fCpuinfo = openRO("/proc/cpuinfo")
            if fCpuinfo < 0 { return }
        }
        idMhz = reg.add("cpu.mhz", 1)
    }

    private func readMhz() -> Double? {
        if !freq.isEmpty {
            var sum = 0.0
            var n = 0
            for fd in freq {
                guard let v = preadU64(fd) else { continue }
                sum += Double(v)
                n += 1
            }
            return n > 0 ? sum / Double(n) / 1000 : nil
        }
        return preadAll(fCpuinfo, &buf).flatMap(parseCpuinfoMhz)
    }

    /// Map coretemp "Core K" inputs of package P to the logical CPUs whose
    /// topology says (package P, core K). core_id and physical_package_id
    /// are read into separate strings (Zig reuses one buffer for both).
    private func scanCoreTemps(_ reg: Registry, _ hw: String) {
        var pkg: UInt64 = 0
        if let t = readLink("/sys/class/hwmon/\(hw)/device") {
            let base = basename(t)
            if let dot = base.lastIndex(of: ".") { pkg = parseU64(String(base[base.index(after: dot)...])) ?? 0 }
        }
        for k in 1..<256 {
            guard let label = readSmall("/sys/class/hwmon/\(hw)/temp\(k)_label") else {
                if k > 2 { break }
                continue
            }
            guard let core = coreLabel(label) else { continue }
            if ctFiles.count == MAX_CORETEMPS { return }
            let fd = openRO("/sys/class/hwmon/\(hw)/temp\(k)_input")
            if fd < 0 { continue }
            let slot = ctFiles.count
            ctFiles.append(fd)
            ctLast.append(nil)
            for cpu in 0..<LX_MAX_CORES {
                let topo = "/sys/devices/system/cpu/cpu\(cpu)/topology"
                guard let cid = readSmall("\(topo)/core_id") else { break }
                let pid = readSmall("\(topo)/physical_package_id") ?? "0"
                if (parseU64(cid) ?? 999999) != UInt64(core) { continue }
                if (parseU64(pid) ?? 0) != pkg { continue }
                ctOfCpu[cpu] = (slot, reg.add("t.c.\(cpu)", 1))
            }
        }
    }

    private func readCpuName() {
        if let st = try? readFile("/proc/stat", max: 64 << 20) { bootTime = parseBtime(st[...]) }
        guard let info = try? readFile("/proc/cpuinfo", max: 64 << 20) else { return }
        var found: String? = nil
        forEachLine(info[...]) { line in
            if found != nil || !startsWith(line, "model name") { return }
            guard let c = indexOf(line, UInt8(ascii: ":")) else { return }
            var v = line[(c + 1)...]
            while v.first == 32 { v = v.dropFirst() }
            while v.last == 32 { v = v.dropLast() }
            found = cleanCpuName(String(decoding: v, as: UTF8.self))
        }
        if let f = found { cpuName = f }
    }

    // ------------------------------------------------------------ discovery

    private func rescan(_ reg: Registry) {
        scanDisks(reg)
        scanNets(reg)
        scanTemps(reg)
        ctScanned = true // coretemp inputs are fixed; map them once
        scanZram(reg)
        scanAmd(reg)
        scanSensors(reg)
    }

    /// Board temperatures and chassis fans become series (t.board, fan.N);
    /// a battery gives batt.w. The rest of hwmon is read only for the panel.
    private func scanSensors(_ reg: Registry) {
        hw.scan()
        hw.scanNs = monoNs()
        fanIds.removeAll()
        fanItems.removeAll()
        for (i, it) in hw.items.enumerated() {
            if it.board && boardId == nil { boardId = reg.add("t.board", 1) }
            if it.kind == .fan && it.group == "fans" && fanIds.count < 16 {
                fanIds.append(reg.add("fan.\(fanIds.count)", 1))
                fanItems.append(i)
            }
        }
        if battId == nil && linuxBattery() != nil { battId = reg.add("batt.w", 10) }
    }

    /// A sample value in real units, or nil.
    private func sval(_ reg: Registry, _ s: Sample, _ id: Int) -> Double? {
        if id < 0 || id >= reg.count || id >= s.vals.count { return nil }
        let v = s.vals[id]
        if v == MISSING { return nil }
        return Double(v) / Double(reg.list[id].scale)
    }

    var hasSensors: Bool { true }

    /// Sensor list for the sensors panel (see docs/PROTOCOL.md, `N`).
    func sensorList(_ reg: Registry, _ s: Sample, _ out: inout [UInt8]) {
        hw.refreshAll(monoNs())
        hw.write(&out)
        if rapl.mode != .none {
            sensorRow(&out, "cpu", "CPU package", "W", sval(reg, s, idPkg), nil)
            sensorRow(&out, "cpu", "CPU cores", "W", sval(reg, s, idCore), nil)
        }
        if let nv = nv {
            for i in 0..<nv.n {
                let ids = nvIds[i]
                let name = nv.names[i]
                sensorRow(&out, "gpu", "\(name) temperature", "C", sval(reg, s, ids[6]), nil)
                sensorRow(&out, "gpu", "\(name) fan", "%", sval(reg, s, ids[10]), 100)
                sensorRow(&out, "gpu", "\(name) power", "W", sval(reg, s, ids[4]), sval(reg, s, ids[5]))
            }
        }
        for a in amd where a.apu {
            sensorRow(&out, "power", "APU package", "W", sval(reg, s, a.ids[5]), nil)
            sensorRow(&out, "power", "APU CPU", "W", sval(reg, s, a.ids[6]), nil)
            sensorRow(&out, "power", "APU SoC", "W", sval(reg, s, a.ids[7]), nil)
            sensorRow(&out, "power", "APU GFX", "W", sval(reg, s, a.ids[8]), nil)
        }
        if let b = linuxBattery() { b.write(&out) }
    }

    private func scanDisks(_ reg: Registry) {
        if !isDir("/sys/block") { return }
        for i in disks.indices { disks[i].seen = false }
        let skip = ["loop", "ram", "zram", "dm-", "md", "sr", "fd", "nbd"]
        for name in listDir("/sys/block") {
            if skip.contains(where: { name.hasPrefix($0) }) || !fileExists("/sys/block/\(name)/device") { continue }
            let nb = Array(name.utf8)
            if let i = disks.firstIndex(where: { $0.name == nb }) {
                disks[i].seen = true
                continue
            }
            if disks.count == MAX_ITEMS { continue }
            disks.append(DiskState(name: nb, ids: [reg.add("d.\(name).r", 1), reg.add("d.\(name).w", 1), reg.add("d.\(name).u", 1)]))
        }
    }

    private func scanNets(_ reg: Registry) {
        if !isDir("/sys/class/net") { return }
        for i in nets.indices { nets[i].seen = false }
        for name in listDir("/sys/class/net") {
            let kind: String
            if name.hasPrefix("tailscale") {
                kind = "tailscale"
            } else if name.hasPrefix("wg") {
                kind = "vpn"
            } else if fileExists("/sys/class/net/\(name)/device") {
                let wireless = fileExists("/sys/class/net/\(name)/wireless") || fileExists("/sys/class/net/\(name)/phy80211")
                kind = wireless ? "wifi" : "ether"
            } else {
                continue
            }
            if let i = nets.firstIndex(where: { $0.name == name }) {
                nets[i].seen = true
                continue
            }
            if nets.count == MAX_ITEMS { continue }
            let ids = [reg.add("n.\(name).rx", 1), reg.add("n.\(name).tx", 1), reg.add("n.\(name).rxtot", 1), reg.add("n.\(name).txtot", 1)]
            nets.append(NetState(name: name, nameB: Array(name.utf8), kind: kind, ids: ids))
        }
    }

    private func addTemp(_ reg: Registry, _ name: String, _ path: String) {
        if temps.contains(where: { $0.name == name }) || temps.count == MAX_ITEMS { return }
        let fd = openRO(path)
        if fd < 0 { return }
        temps.append(TempState(name: name, fd: fd, id: reg.add("t.\(name)", 1)))
    }

    private func scanTemps(_ reg: Registry) {
        var nvmeN = 0
        for hw in listDir("/sys/class/hwmon") {
            let base = "/sys/class/hwmon/\(hw)"
            guard let name = readSmall("\(base)/name") else { continue }
            let input = "\(base)/temp1_input"
            switch name {
            case "k10temp", "zenpower":
                addTemp(reg, "cpu", input)
            case "coretemp":
                addTemp(reg, "cpu", input)
                if !ctScanned { scanCoreTemps(reg, hw) }
            case "nvme":
                let dev = readLink("\(base)/device").map(basename) ?? ""
                let key = dev.hasPrefix("nvme") ? dev : "nvme\(nvmeN)"
                nvmeN += 1
                addTemp(reg, key, input)
            case "drivetemp":
                guard let disk = listDir("\(base)/device/block").first else { continue }
                addTemp(reg, disk, input)
            default:
                break
            }
        }
    }

    private func scanZram(_ reg: Registry) {
        if !zram.isEmpty { return }
        for name in listDir("/sys/block") {
            if !name.hasPrefix("zram") || zram.count == 8 { continue }
            let fd = openRO("/sys/block/\(name)/mm_stat")
            if fd >= 0 { zram.append(fd) }
        }
        if !zram.isEmpty {
            idZorig = reg.add("zram.orig", 1)
            idZmem = reg.add("zram.mem", 1)
        }
    }

    private func scanAmd(_ reg: Registry) {
        if !amd.isEmpty { return }
        for card in listDir("/sys/class/drm") {
            if !card.hasPrefix("card") || card.contains("-") { continue }
            if amd.count == 4 { break }
            let dev = "/sys/class/drm/\(card)/device"
            if readSmall("\(dev)/vendor") != "0x1002" { continue }
            func num(_ f: String) -> UInt64 { readSmall("\(dev)/\(f)").flatMap { parseU64($0) } ?? 0 }
            let vramTotal = num("mem_info_vram_total")
            var a = AmdState(apu: vramTotal <= 2 << 30, vramTotal: vramTotal, gttTotal: num("mem_info_gtt_total"))
            a.busy = openRO("\(dev)/gpu_busy_percent")
            a.vram = openRO("\(dev)/mem_info_vram_used")
            a.gtt = openRO("\(dev)/mem_info_gtt_used")
            a.metrics = openRO("\(dev)/gpu_metrics")
            // hwmon power + temp
            let hdir = "\(dev)/hwmon"
            if let h = listDir(hdir).first {
                a.power = openRO("\(hdir)/\(h)/power1_average")
                if a.power < 0 { a.power = openRO("\(hdir)/\(h)/power1_input") }
                a.temp = openRO("\(hdir)/\(h)/temp1_input")
            }
            let i = amd.count
            let names = ["u", "vram", "vramt", "gtt", "gttt", "pw", "", "", "", "t"]
            for (k, n) in names.enumerated() where !n.isEmpty {
                a.ids[k] = reg.add("a\(i).\(n)", k == 5 ? 10 : 1)
            }
            if a.apu {
                a.ids[5] = reg.add("p.apu", 10)
                a.ids[6] = reg.add("p.apu.cpu", 10)
                a.ids[7] = reg.add("p.apu.soc", 10)
                a.ids[8] = reg.add("p.apu.gfx", 10)
            }
            amd.append(a)
        }
    }

    // ------------------------------------------------------------ sampling

    @inline(__always) private func mark(_ slot: Int, _ t0: inout UInt64) {
        if !profileOn { return }
        let t = monoNs()
        profNs[slot] &+= t &- t0
        t0 = t
    }

    func sample(_ reg: Registry, _ s: Sample) {
        let nowNs = monoNs()
        var pt = nowNs
        if nowNs &- lastScan >= RESCAN_NS {
            rescan(reg)
            lastScan = nowNs
        }
        let dt = prevNs != 0 ? Double(nowNs &- prevNs) / 1e9 : 0
        shared.dtS = dt
        // a failed read must not leave the previous interval's figures behind
        shared.busyUs = 0
        shared.pkgW = nil
        for i in shared.gpuW.indices { shared.gpuW[i] = nil }
        sampleCpu(reg, s, dt)
        mark(5, &pt)
        samplePsi(s, dt)
        mark(6, &pt)
        sampleMem(s, dt)
        mark(7, &pt)
        sampleDiskNet(s, dt)
        mark(8, &pt)

        // temperatures (millidegrees). Only the CPU sensor every sample: NVMe
        // and drive sensors issue device commands (milliseconds of blocking),
        // so they refresh every 10 s.
        let slowTick = lastSlowDev.map { nowNs &- $0 >= SLOW_DEV_NS } ?? true
        for i in temps.indices {
            if slowTick || temps[i].last == nil || temps[i].name == "cpu" {
                if let v = preadI64(temps[i].fd) { temps[i].last = milliToUnit(v) }
            }
            if let v = temps[i].last { s.set(temps[i].id, v) }
        }
        // CPU frequency and per-core temperatures change slowly and some of
        // their reads cost an IPI per CPU, so they are read every 5 s and held.
        if lastMedium.map({ nowNs &- $0 >= MEDIUM_NS }) ?? true {
            lastMedium = nowNs
            for (k, fd) in ctFiles.enumerated() { ctLast[k] = preadI64(fd).map(milliToUnit) }
            if !freq.isEmpty || fCpuinfo >= 0 { mhzLast = readMhz() }
        }
        if !ctFiles.isEmpty {
            for c in 0..<min(ncores, LX_MAX_CORES) {
                let (slot, id) = ctOfCpu[c]
                if slot >= 0, slot < ctLast.count, let v = ctLast[slot] { s.set(id, v) }
            }
        }
        if let v = mhzLast, idMhz >= 0 { s.setF(idMhz, 1, v) }
        if slowTick { hw.refreshStored() }
        if let bid = boardId, let v = hw.boardMax() { s.set(bid, sat64(v.rounded())) }
        for (k, item) in fanItems.enumerated() {
            if let v = hw.valueAt(item) { s.set(fanIds[k], sat64(v.rounded())) }
        }
        if let bid = battId, let b = linuxBattery(), let w = b.watts { s.setF(bid, 10, w) }
        mark(0, &pt)

        if rapl.mode != .none {
            let w = rapl.watts(nowNs)
            if let v = w[0] { s.setF(idPkg, 10, v) }
            if let v = w[1] { s.setF(idCore, 10, v) }
            shared.pkgW = w[0]
        }
        mark(1, &pt)

        sampleNvml(s, slowTick)
        mark(2, &pt)
        sampleAmd(s)
        mark(3, &pt)

        if slowTick { lastSlowDev = nowNs }
        fs.sample(reg, s, nowNs)
        // sparse: process and agent counts
        if lastSlow.map({ nowNs &- $0 >= SLOW_NS }) ?? true {
            lastSlow = nowNs
            scanProcs(s)
        }
        mark(4, &pt)
        prevNs = nowNs
    }

    private func sampleCpu(_ reg: Registry, _ s: Sample, _ dt: Double) {
        if let text = preadAll(fStat, &buf) {
            let st = parseStat(text, &coresCur)
            if st.ncores > ncores {
                for i in ncores..<st.ncores { coreIds[i] = reg.add("c.\(i)", 1) }
            }
            if let p = totalPrev, let sp = cpuSplit(p, 0, st.total, 0) {
                s.setF(idCpu, 10, sp.busy)
                s.setF(idUsr, 1, sp.usr)
                s.setF(idSys, 1, sp.sys)
                s.setF(idIow, 1, sp.iow)
                s.setF(idNice, 1, sp.nice)
                var busyTicks = 0.0
                for k in 0..<TICKS where k != 3 && k != 4 { busyTicks += Double(subSat(st.total[k], p[k])) }
                shared.busyUs = busyTicks * (1e6 / USER_HZ)
            }
            if st.ncores == ncores {
                for i in 0..<st.ncores {
                    if let sp = cpuSplit(coresPrev, i * TICKS, coresCur, i * TICKS) { s.setF(coreIds[i], 1, sp.busy) }
                }
            }
            totalPrev = st.total
            ncores = st.ncores
            swap(&coresPrev, &coresCur)
            s.set(idRun, Int64(clamping: st.procsRunning))
            s.set(idBlk, Int64(clamping: st.procsBlocked))
            if let fp = forksPrev, dt > 0 { s.setF(idForks, 1, sig(Double(subSat(st.forks, fp)) / dt, 2)) }
            forksPrev = st.forks
        }
        if let v = preadAll(fLoad, &smallBuf).flatMap(parseLoad) {
            s.setF(idLoad[0], 100, v[0])
            s.setF(idLoad[1], 100, v[1])
            s.setF(idLoad[2], 100, v[2])
        }
    }

    /// PSI: % of the interval stalled (exact, from the total= counters).
    private func samplePsi(_ s: Sample, _ dt: Double) {
        for k in 0..<3 {
            guard let text = preadAll(fPsi[k], &smallBuf) else { continue }
            let p = parsePressure(text)
            for (j, cur) in [p.someUs, p.fullUs].enumerated() {
                if let v = cur, let pv = psiPrev[k][j], dt > 0 {
                    s.setF(idPsi[k * 2 + j], 1, min(Double(subSat(v, pv)) / (dt * 1e4), 100))
                }
                psiPrev[k][j] = cur
            }
        }
    }

    private func sampleMem(_ s: Sample, _ dt: Double) {
        var meminfo: MemInfo? = nil
        func mib(_ kb: UInt64) -> Int64 { Int64((kb / 1024) + (kb % 1024 >= 512 ? 1 : 0)) }
        if let text = preadAll(fMem, &buf) {
            let m = parseMeminfo(text)
            meminfo = m
            s.set(idMtotal, mib(m.total))
            s.set(idMavail, mib(m.available))
            s.set(idMused, mib(subSat(m.total, m.available)))
            s.set(idMcache, mib(m.buffers &+ m.cached &+ m.sreclaimable))
            s.set(idSwtotal, mib(m.swapTotal))
            s.set(idSwused, mib(subSat(m.swapTotal, m.swapFree)))
            s.set(idMfree, mib(m.free))
            s.set(idMwired, mib(m.wired))
        }
        if let text = preadAll(fVm, &buf) {
            let v = parseVmstat(text)
            if let p = vmPrev, dt > 0 {
                func rate(_ c: UInt64, _ pr: UInt64) -> Double { sig(Double(subSat(c, pr)) / dt, 2) }
                s.setF(idSwin, 1, rate(v.pswpin, p.pswpin))
                s.setF(idSwout, 1, rate(v.pswpout, p.pswpout))
                s.setF(idMajflt, 1, rate(v.pgmajfault, p.pgmajfault))
            }
            vmPrev = v
        }
        var zramKb: UInt64 = 0
        if !zram.isEmpty {
            var orig: UInt64 = 0, used: UInt64 = 0
            for fd in zram {
                guard let text = preadAll(fd, &smallBuf), let mm = parseMmStat(text) else { continue }
                orig &+= mm[0]
                used &+= mm[2]
            }
            s.set(idZorig, Int64(orig >> 20))
            s.set(idZmem, Int64(used >> 20))
            zramKb = used >> 10
        }
        // app = used - wired - compressed (zram), as macOS splits it
        if let m = meminfo {
            let app = subSat(subSat(subSat(m.total, m.available), m.wired), zramKb)
            s.set(idMapp, mib(app))
        }
        if idArc >= 0, let text = preadAll(fArc, &buf) {
            let a = parseArcstats(text)
            s.set(idArc, Int64(a.size >> 20))
            if let p = arcPrev {
                let h = subSat(a.hits, p.hits), m = subSat(a.misses, p.misses)
                if h > 0 || m > 0 { s.setF(idArchit, 1, 100 * Double(h) / (Double(h) + Double(m))) }
            }
            arcPrev = a
        }
    }

    private func sampleDiskNet(_ s: Sample, _ dt: Double) {
        if let text = preadAll(fDisk, &buf) {
            forEachDisk(text) { d in
                guard let i = disks.firstIndex(where: { $0.name.elementsEqual(d.name) }), disks[i].seen else { return }
                let cur = [d.rdSectors, d.wrSectors, d.ioMs]
                if let p = disks[i].prev, dt > 0 {
                    let ids = disks[i].ids
                    s.setF(ids[0], 1, sig(Double(subSat(cur[0], p[0])) * 0.5 / dt, 2))
                    s.setF(ids[1], 1, sig(Double(subSat(cur[1], p[1])) * 0.5 / dt, 2))
                    s.setF(ids[2], 1, min(Double(subSat(cur[2], p[2])) / 10 / dt, 100))
                }
                disks[i].prev = cur
            }
        }
        if let text = preadAll(fNet, &buf) {
            forEachNet(text) { n in
                guard let i = nets.firstIndex(where: { $0.nameB.elementsEqual(n.name) }), nets[i].seen else { return }
                let ids = nets[i].ids
                if let p = nets[i].prev, dt > 0, n.rx >= p[0], n.tx >= p[1] {
                    s.setF(ids[0], 1, sig(Double(n.rx - p[0]) / 1024 / dt, 2))
                    s.setF(ids[1], 1, sig(Double(n.tx - p[1]) / 1024 / dt, 2))
                }
                nets[i].prev = [n.rx, n.tx]
                s.set(ids[2], Int64(n.rx >> 20))
                s.set(ids[3], Int64(n.tx >> 20))
            }
        }
    }

    private func sampleNvml(_ s: Sample, _ slowTick: Bool) {
        guard let nv = nv else { return }
        for i in 0..<nv.n {
            var g = nv.read(i, slow: slowTick)
            let ids = nvIds[i]
            // hold the slow fields between refreshes
            if slowTick {
                nvSlow[i] = (g.limitW, g.fan, g.pstate)
            } else {
                g.limitW = nvSlow[i].0
                if let f = nvSlow[i].1 { g.fan = f }
                if let p = nvSlow[i].2 { g.pstate = p }
            }
            if let v = g.util { s.set(ids[0], Int64(v)) }
            if let v = g.memUtil { s.set(ids[1], Int64(v)) }
            if let v = g.memUsed { s.set(ids[2], Int64(v >> 20)) }
            if let v = g.memTotal { s.set(ids[3], Int64(v >> 20)) }
            if let v = g.powerW { s.setF(ids[4], 10, v) }
            if i < shared.gpuW.count { shared.gpuW[i] = g.powerW }
            if let v = g.limitW { s.setF(ids[5], 1, v) }
            if let v = g.temp { s.set(ids[6], Int64(v)) }
            if let v = g.smMhz { s.set(ids[7], Int64(v)) }
            if let v = g.memMhz { s.set(ids[8], Int64(v)) }
            if let v = g.reasons { s.set(ids[9], Int64(v & 0x7fff_ffff)) }
            if let v = g.fan { s.set(ids[10], Int64(v)) }
            if let v = g.pstate { s.set(ids[11], Int64(v)) }
        }
    }

    private func sampleAmd(_ s: Sample) {
        for a in amd {
            if let v = preadU64(a.busy) { s.set(a.ids[0], Int64(clamping: v)) }
            if let v = preadU64(a.vram) { s.set(a.ids[1], Int64(v >> 20)) }
            s.set(a.ids[2], Int64(a.vramTotal >> 20))
            if let v = preadU64(a.gtt) { s.set(a.ids[3], Int64(v >> 20)) }
            s.set(a.ids[4], Int64(a.gttTotal >> 20))
            if let v = preadI64(a.temp) { s.set(a.ids[9], milliToUnit(v)) }
            var pw = preadU64(a.power).map { Double($0) / 1e6 }
            if a.apu && a.metrics >= 0 {
                var mb = [UInt8](repeating: 0, count: 512)
                let n = mb.withUnsafeMutableBytes { pread(a.metrics, $0.baseAddress!, 512, 0) }
                if n > 0, let sp = parseGpuMetricsV2(mb[0..<n]) {
                    if let sock = sp.socket { pw = sock }
                    s.setF(a.ids[6], 10, sp.cpu)
                    if let gfx = sp.gfx {
                        s.setF(a.ids[8], 10, gfx)
                        s.setF(a.ids[7], 10, max(sp.soc - gfx, 0))
                    } else {
                        s.setF(a.ids[7], 10, sp.soc)
                    }
                }
            }
            if let v = pw { s.setF(a.ids[5], 10, v) }
        }
    }

    private func scanProcs(_ s: Sample) {
        guard let d = opendir("/proc") else { return }
        defer { closedir(d) }
        var total: Int64 = 0
        var ag: [Int64] = [0, 0, 0]
        var path = [UInt8](repeating: 0, count: 64)
        var cb = [UInt8](repeating: 0, count: 64)
        while let ent = readdir(d) {
            let ok: Bool = withUnsafeBytes(of: &ent.pointee.d_name) { raw in
                let p = raw.bindMemory(to: UInt8.self)
                guard p[0] >= 48 && p[0] <= 57 else { return false }
                // "/proc/<pid>/comm" built in a byte buffer: no String per process
                let pre: [UInt8] = Array("/proc/".utf8)
                var n = 0
                for c in pre { path[n] = c; n += 1 }
                var i = 0
                while i < p.count && p[i] != 0 && n < 40 { path[n] = p[i]; n += 1; i += 1 }
                for c in "/comm".utf8 { path[n] = c; n += 1 }
                path[n] = 0
                return true
            }
            if !ok { continue }
            total += 1
            let fd = path.withUnsafeBufferPointer { open(UnsafeRawPointer($0.baseAddress!).assumingMemoryBound(to: CChar.self), O_RDONLY | O_CLOEXEC) }
            if fd < 0 { continue }
            let k = cb.withUnsafeMutableBytes { read(fd, $0.baseAddress!, 64) }
            closeFd(fd)
            if k <= 0 { continue }
            var e = k
            while e > 0 && (cb[e - 1] == 10 || cb[e - 1] == 32) { e -= 1 }
            if let kind = agentKind(String(decoding: cb[0..<e], as: UTF8.self)) { ag[kind] += 1 }
        }
        s.set(idProcs, total)
        for k in 0..<3 { s.set(idAg[k], ag[k]) }
    }

    /// Host description for clients (key=value lines; see docs/PROTOCOL.md).
    func info(_ out: inout String) {
        out += "os=linux\n"
        fs.info(&out)
        out += "cpu=\(cpuName)\ncores=\(ncores)\n"
        if let b = bootTime { out += "boot=\(b)\n" }
        if let nv = nv {
            for i in 0..<nv.n { out += "gpu.g\(i)=\(nv.names[i])\n" }
        }
        for (i, a) in amd.enumerated() { out += "gpu.a\(i)=\(a.apu ? "Radeon (integrated)" : "Radeon")\n" }
        for n in nets {
            out += "if.\(n.name)=\(n.kind)\n"
            if let a = ipv4Of(n.name) { out += "addr.\(n.name)=\(a)\n" }
        }
        if !rapl.problem.isEmpty && rapl.mode == .none { out += "note.rapl=\(rapl.problem)\n" }
        switch rapl.mode {
        case .helper: out += rapl.legacy ? "rapl=helper-legacy\n" : "rapl=helper\n"
        case .direct: out += "rapl=direct\n"
        case .none: break
        }
        for (k, item) in fanItems.enumerated() {
            let it = hw.items[item]
            out += "fan.\(k)=\(it.label)\n"
            if let x = it.max { out += "fan.\(k).max=\(zf(x, 0))\n" }
        }
        out += "sensors=1\n"
        if nvPaged > 0 { out += "nvml_paged_kib=\(nvPaged / 1024)\n" }
    }

    func setProfile(_ on: Bool) {
        profileOn = on
        profNs = [UInt64](repeating: 0, count: 9)
    }

    /// Wall ns per phase, summed over samples since `setProfile(true)`.
    func profile() -> [(String, UInt64)] { Array(zip(PHASES, profNs)) }
}
#endif

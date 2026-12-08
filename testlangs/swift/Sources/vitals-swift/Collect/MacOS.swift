// macOS sampler (Apple Silicon and Intel), no sudo, no subprocesses.
//
// - CPU: host_processor_info ticks per core; E/P cluster averages.
// - Memory: host_statistics64 (Activity Monitor's "used" = app + wired +
//   compressed), vm.swapusage, swap in/out and page-in rates.
// - Network: sysctl NET_RT_IFLIST2 64-bit counters; Wi-Fi vs Ethernet from
//   SystemConfiguration, Tailscale = utun with a 100.64/10 address.
// - Disk: IOBlockStorageDriver "Statistics" (bytes and busy time).
// - Power and GPU: IOReport "Energy Model" (CPU/GPU/ANE/DRAM energy) and
//   "GPU Stats" residency, as macmon does; whole-machine power from the SMC
//   (PSTR) or AppleSmartBattery PowerTelemetryData (SystemLoad).
// - Temperatures: IOHIDEventSystem sensors (no SMC, no sudo), every 10 s.
// - Thermal pressure via notify(3); battery percent and AC state.
#if os(macOS)
import CoreFoundation
import IOKit

private let MAX_CORES = 64
private let MAX_NETS = 8
private let MAX_DISKS = 4
private let MAX_TEMPS = 16
private let IOR_EVERY_NS: UInt64 = 3_900_000_000
private let NS: UInt64 = 1_000_000_000

/// Round to `digits` significant figures (rates rarely need more; it compresses).
/// Same as parse.sig in Zig.
private func sig2(_ v: Double) -> Double {
    if !(v > 0) { return 0 }
    let mag = floor(log10(v)) + 1
    let p = pow(10.0, mag - 2)
    if p <= 1 { return v.rounded() }
    return (v / p).rounded() * p
}

private enum TempKind: Int { case cpu = 0, gpu, ssd, batt }

/// Sensor product name -> kind, for Apple Silicon generations seen so far:
/// M1/M1 Pro "PMU tdie*" (CPU die) and "PMU TP*g" (GPU); M2+ "pACC/eACC MTR
/// Temp Sensor*" and "GPU MTR Temp Sensor*"; "NAND CH0 temp"; "gas gauge battery".
/// A HID temperature worth keeping: NaN fails every comparison, so it is
/// tested the positive way.
func macPlausibleTemp(_ v: Double) -> Bool { v > 0 && v <= 150 }

private func classifyTemp(_ name: String) -> TempKind? {
    if name.hasPrefix("PMU tdie") || name.contains("ACC MTR Temp") { return .cpu }
    if name.hasPrefix("GPU MTR Temp") { return .gpu }
    if name.hasPrefix("PMU TP") && name.utf8.count > 6 && name.hasSuffix("g") { return .gpu }
    if name.hasPrefix("NAND") { return .ssd }
    if name == "gas gauge battery" { return .batt }
    return nil
}

private func wantChannel(_ name: String) -> Bool {
    if name.contains("DTL") { return false }
    return name == "CPU Energy" || name == "GPU Energy" || name == "GPUPH" || name.hasPrefix("ANE")
        || name.hasPrefix("DRAM") || name == "GPU0"
}

private func energyJ(_ v: Double, _ unit: String) -> Double {
    switch unit {
    case "mJ": return v / 1e3
    case "uJ": return v / 1e6
    case "nJ": return v / 1e9
    default: return v / 1e3
    }
}

private struct Net {
    var name: String
    var kind: String
    var index: UInt32
    var rx = 0, tx = 0, rxt = 0, txt = 0
    var prev: (UInt64, UInt64)? = nil
    var seen = true
}

private struct Disk {
    var obj: io_object_t
    var name: String
    var r = 0, w = 0, u = 0
    var prev: (UInt64, UInt64, UInt64)? = nil
}

private struct Keys {
    let stats = cfstr("Statistics")
    let bytesR = cfstr("Bytes (Read)")
    let bytesW = cfstr("Bytes (Write)")
    let timeR = cfstr("Total Time (Read)")
    let timeW = cfstr("Total Time (Write)")
    let bsd = cfstr("BSD Name")
    let telemetry = cfstr("PowerTelemetryData")
    let sysLoad = cfstr("SystemLoad")
    let curCap = cfstr("CurrentCapacity")
    let maxCap = cfstr("MaxCapacity")
    let ext = cfstr("ExternalConnected")
    let channels = cfstr("IOReportChannels")
    let product = cfstr("Product")
    let protoChars = cfstr("Protocol Characteristics")
    let physIc = cfstr("Physical Interconnect")
    let perf = cfstr("PerformanceStatistics")
    let gin = cfstr("In use system memory")
    let galloc = cfstr("Alloc system memory")
}

/// Thread CPU time for the per-phase profile (bench-sample).
private let MAX_FANS = 4

/// An SMC key in the sensors panel (enumerated on the first request).
private struct SmcKey {
    var key: UInt32
    var info: (UInt32, UInt32)
    var group: String
    var what: String
    var value: Double?
    var rail: Bool // P/V/I (8 per refresh) or a temperature (40 per refresh)
}

private struct BattKeys {
    let voltage = cfstr("Voltage")
    let amperage = cfstr("Amperage")
    let cycles = cfstr("CycleCount")
    let designCycles = cfstr("DesignCycleCount9C")
    let toEmpty = cfstr("AvgTimeToEmpty")
    let toFull = cfstr("AvgTimeToFull")
    let charging = cfstr("IsCharging")
    let full = cfstr("FullyCharged")
    let data = cfstr("BatteryData")
    let designCap = cfstr("DesignCapacity")
    let rawMax = cfstr("AppleRawMaxCapacity")
    let nominal = cfstr("NominalChargeCapacity")
    let adapter = cfstr("AdapterDetails")
    let watts = cfstr("Watts")
    let temp = cfstr("Temperature")
}

private let profNames = ["scan", "cpu", "mem", "net", "disk", "ioreport", "battery", "temps", "thermal", "procs"]

final class MacCollector: Collecting {
    var shared = Shared()
    private let host = mach_host_self()
    private var page: UInt64 = 16384
    private var ncores = 0
    private var nE = 0
    private var cpuName = "Mac"
    private let fs = FsCollector()
    private var smc: Smc? = nil
    private var smcSys: (UInt32, UInt32)? = nil // PSTR key info
    private var smcDispKey: UInt32 = 0
    private var smcDisp: (UInt32, UInt32)? = nil // PDBR / PBwo key info
    private var agx: io_object_t = 0
    private var prev: [[UInt64]] = []
    private var havePrev = false
    private var prevVm: vm_statistics64? = nil
    private var prevNs: UInt64 = 0
    private var memTotal: UInt64 = 0
    private var nets: [Net] = []
    private var disks: [Disk] = []
    private var rtbuf = [UInt8](repeating: 0, count: 64 * 1024)
    private var lastScan: UInt64 = 0
    private var sysFromSmc = false
    private var lastSlow: UInt64 = 0
    private var lastProcs: UInt64 = 0
    // IOReport
    private var ior: IOReport? = nil
    private var iorSub: CFTypeRef? = nil
    private var iorChans: CFMutableDictionary? = nil
    private var iorPrev: CFDictionary? = nil
    private var iorPrevNs: UInt64 = 0
    private var powerLast: [Double?] = [nil, nil, nil, nil, nil] // cpu gpu ane dram W, gpu util %
    private var powerIds: [Int] = []
    // temperatures
    private var hid: Hid? = nil
    private var hidClient: CFTypeRef? = nil
    private var hidServices: CFArray? = nil
    private var temps: [(CFTypeRef, TempKind)] = []
    private var tempLast: [Double?] = [nil, nil, nil, nil]
    // battery, thermal, processes
    private var batt: io_object_t = 0
    private var notify: Notify? = nil
    private var thermalToken: Int32? = nil
    private let libproc = LibProc.load()
    private var pids: [Int32] = []
    private let k = Keys()
    private var coreIds: [Int] = []
    private var profNs = [UInt64](repeating: 0, count: profNames.count)
    // fans (SMC F<n>Ac) and battery power, every 10 s
    private var fanInfo: [(UInt32, UInt32)] = []
    private var fanIds: [Int] = []
    private var fanMax: [Double?] = []
    private var fanMin: [Double?] = []
    private var fanLast: [Double?] = []
    private var battWId: Int? = nil
    private var battWLast: Double? = nil
    private let bk = BattKeys()
    // sensors panel: every SMC temperature, power, voltage and current key
    private var smcList: [SmcKey] = []
    private var smcEnumerated = false
    private var smcTempsNs: UInt64 = 0
    private var smcTcur = 0
    private var smcRcur = 0
    /// SystemConfiguration, loaded on the first interface scan and kept
    private var sc: SC? = nil
    private var scTried = false

    // series ids
    private let idCpu, idUsr, idSys, idNice, idCpuE, idCpuP, idLoad1, idLoad5, idLoad15: Int
    private let idMtotal, idMavail, idMused, idMcache, idMapp, idMwired, idMcomp, idMfree: Int
    private let idSwtotal, idSwused, idSwin, idSwout, idMajflt, idProcs: Int
    private let idAg: [Int]
    private let idPCpu, idPGpu, idPAne, idPDram, idPSys, idPDisp, idGmem, idGmemt, idGpuU: Int
    private let idT: [Int]
    private let idBatt, idAc, idThermal: Int

    init(_ reg: Registry) throws {
        page = sysctlValue("hw.pagesize", UInt64.self) ?? 16384
        memTotal = sysctlValue("hw.memsize", UInt64.self) ?? 0
        ncores = min(Int(sysctlValue("hw.ncpu", UInt32.self) ?? 1), MAX_CORES)
        // On Apple Silicon the efficiency cores come first.
        if (sysctlValue("hw.nperflevels", UInt32.self) ?? 1) > 1 {
            nE = min(Int(sysctlValue("hw.perflevel1.logicalcpu", UInt32.self) ?? 0), ncores)
        }
        cpuName = utf8Prefix(sysctlString("machdep.cpu.brand_string") ?? "Mac", 32)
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
        idAg = [reg.add("ag.claude", 1), reg.add("ag.codex", 1), reg.add("ag.node", 1)]
        idPCpu = reg.add("p.cpu", 10)
        idPGpu = reg.add("p.gpu", 10)
        idPAne = reg.add("p.ane", 10)
        idPDram = reg.add("p.dram", 10)
        idPSys = reg.add("p.sys", 10)
        idPDisp = reg.add("p.display", 10)
        idGmem = reg.add("m0.mem", 1)
        idGmemt = reg.add("m0.memt", 1)
        idGpuU = reg.add("m0.u", 1)
        idT = [reg.add("t.cpu", 1), reg.add("m0.t", 1), reg.add("t.ssd", 1), reg.add("t.batt", 1)]
        idBatt = reg.add("batt", 1)
        idAc = reg.add("ac", 1)
        idThermal = reg.add("thermal", 1)
        for i in 0..<ncores { coreIds.append(reg.add("c.\(i)", 1)) }
        prev = Array(repeating: [0, 0, 0, 0], count: ncores)
        powerIds = [idPCpu, idPGpu, idPAne, idPDram, idGpuU]
        initIOReport()
        initTemps()
        batt = IOServiceGetMatchingService(0, IOServiceMatching("AppleSmartBattery"))
        initSmc()
        if batt != 0 { battWId = reg.add("batt.w", 10) }
        initFans(reg)
        agx = IOServiceGetMatchingService(0, IOServiceMatching("AGXAccelerator"))
        notify = Notify.load()
        if let n = notify {
            var tok: Int32 = 0
            if n.registerCheck("com.apple.system.thermalpressurelevel", &tok) == 0 { thermalToken = tok }
        }
        scan(reg)
        // init just scanned: the first sample need not scan again
        lastScan = monoNs()
    }

    deinit {
        // mach_host_self() returned a send right
        mach_port_deallocate(mach_task_self_, host)
        for dk in disks { IOObjectRelease(dk.obj) }
        if batt != 0 { IOObjectRelease(batt) }
        if agx != 0 { IOObjectRelease(agx) }
    }

    // ------------------------------------------------------------ setup

    private func initIOReport() {
        guard let r = IOReport.load() else { return }
        var chans: CFMutableDictionary? = nil
        for (g, sub) in [("Energy Model", nil), ("GPU Stats", "GPU Performance States")] as [(String, String?)] {
            guard let ch = r.copyChannelsInGroup(cfstr(g), sub.map(cfstr), 0, 0, 0)?.takeRetainedValue() else { continue }
            if let c = chans {
                r.mergeChannels(c, ch, nil)
            } else {
                chans = CFDictionaryCreateMutableCopy(nil, CFDictionaryGetCount(ch), ch)
            }
        }
        guard let all = chans, let ch = CFDictionaryCreateMutableCopy(nil, 0, all) else { return }
        // Subscribe only to the channels we read: sampling cost scales with
        // the channel count (~180 on an M1 Pro, mostly per-state "DTL" ones).
        if let arr = cfGet(all, k.channels), CFGetTypeID(arr) == CFArrayGetTypeID() {
            var cb = kCFTypeArrayCallBacks
            guard let keep = CFArrayCreateMutable(nil, 0, &cb) else { return }
            for it in cfArrayItems(unsafeDowncast(arr, to: CFArray.self)) {
                let name = cfString(r.channelGetChannelName(unsafeDowncast(it, to: CFDictionary.self)))
                if wantChannel(name) { CFArrayAppendValue(keep, Unmanaged.passUnretained(it).toOpaque()) }
            }
            CFDictionarySetValue(ch, Unmanaged.passUnretained(k.channels).toOpaque(), Unmanaged.passUnretained(keep).toOpaque())
        }
        var subbed: Unmanaged<CFMutableDictionary>? = nil
        guard let sub = r.createSubscription(nil, ch, &subbed, 0, nil)?.takeRetainedValue() else {
            subbed?.release()
            return
        }
        subbed?.release() // Zig leaks this one
        ior = r
        iorSub = sub
        iorChans = ch
    }

    private func initTemps() {
        guard let h = Hid.load(), let cl = h.clientCreate(nil)?.takeRetainedValue() else { return }
        var kcb = kCFTypeDictionaryKeyCallBacks
        var vcb = kCFTypeDictionaryValueCallBacks
        guard let match = CFDictionaryCreateMutable(nil, 0, &kcb, &vcb) else { return }
        var page: Int32 = 0xff00
        var usage: Int32 = 5
        guard let np = CFNumberCreate(nil, .sInt32Type, &page), let nu = CFNumberCreate(nil, .sInt32Type, &usage) else { return }
        let kp = cfstr("PrimaryUsagePage"), ku = cfstr("PrimaryUsage")
        CFDictionarySetValue(match, Unmanaged.passUnretained(kp).toOpaque(), Unmanaged.passUnretained(np).toOpaque())
        CFDictionarySetValue(match, Unmanaged.passUnretained(ku).toOpaque(), Unmanaged.passUnretained(nu).toOpaque())
        _ = h.setMatching(cl, match)
        guard let svcs = h.copyServices(cl)?.takeRetainedValue() else { return }
        hid = h
        hidClient = cl
        hidServices = svcs
        // Keep a handful of sensors per kind: reading each one is an IPC.
        var per = [0, 0, 0, 0]
        for s in cfArrayItems(svcs) {
            guard let p = h.serviceCopyProperty(s, k.product)?.takeRetainedValue() else { continue }
            guard let kind = classifyTemp(cfString(p)) else { continue }
            let cap = kind == .cpu ? 6 : kind == .gpu ? 4 : 1
            if per[kind.rawValue] >= cap || temps.count == MAX_TEMPS { continue }
            per[kind.rawValue] += 1
            temps.append((s, kind))
        }
    }

    /// SMC power keys (as macmon reads them): PSTR = whole-system power,
    /// PDBR (M1-M4) or PBwo (M5) = built-in display backlight.
    private func initSmc() {
        guard let sm = Smc.open() else { return }
        smcSys = sm.keyInfo(fourcc("PSTR"))
        for key in ["PDBR", "PBwo"] {
            if let inf = sm.keyInfo(fourcc(key)) {
                smcDispKey = fourcc(key)
                smcDisp = inf
                break
            }
        }
        // kept open even without power keys: fans and the sensors panel use it
        smc = sm
    }

    /// Discover interfaces and disks (startup and every 60 s).
    private func scan(_ reg: Registry) {
        scanNets(reg)
        if disks.isEmpty { scanDisks(reg) }
    }

    private func scanNets(_ reg: Registry) {
        // interface kinds from SystemConfiguration: "IEEE80211" or "Ethernet"
        var wifi: [String] = []
        var ether: [String] = []
        if !scTried {
            scTried = true
            sc = SC.load()
        }
        if let sc = sc, let all = sc.copyAll()?.takeRetainedValue() {
            for ifc in cfArrayItems(all) {
                let bsd = cfString(sc.getBSDName(ifc))
                let ty = cfString(sc.getType(ifc))
                if bsd.isEmpty { continue }
                if ty == "IEEE80211" { wifi.append(bsd) } else if ty == "Ethernet" { ether.append(bsd) }
            }
        }
        // Tailscale: utun with an IPv4 address in 100.64.0.0/10
        var tsName = ""
        for (nm, a) in ipv4Addrs() where nm.hasPrefix("utun") {
            let o = a.split(separator: ".").compactMap { Int($0) }
            if o.count == 4 && o[0] == 100 && (o[1] & 0xc0) == 64 { tsName = nm }
        }
        for i in nets.indices { nets[i].seen = false }
        for e in rtEntries(&rtbuf) {
            var nb = [CChar](repeating: 0, count: Int(IF_NAMESIZE) + 1)
            guard if_indextoname(e.index, &nb) != nil else { continue }
            let name = cString(nb)
            let kind: String
            if !tsName.isEmpty && name == tsName {
                kind = "tailscale"
            } else if wifi.contains(name) {
                kind = "wifi"
            } else if ether.contains(name) {
                kind = "ether"
            } else {
                continue
            }
            // only interfaces that are up and have carried traffic
            if e.flags & 1 == 0 || (e.ibytes == 0 && e.obytes == 0) { continue }
            if let i = nets.firstIndex(where: { $0.name == name }) {
                nets[i].seen = true
                nets[i].index = e.index
                continue
            }
            if nets.count == MAX_NETS { continue }
            var n = Net(name: name, kind: kind, index: e.index)
            n.rx = reg.add("n.\(name).rx", 1)
            n.tx = reg.add("n.\(name).tx", 1)
            n.rxt = reg.add("n.\(name).rxtot", 1)
            n.txt = reg.add("n.\(name).txtot", 1)
            nets.append(n)
        }
    }

    private func scanDisks(_ reg: Registry) {
        var iter: io_iterator_t = 0
        if IOServiceGetMatchingServices(0, IOServiceMatching("IOBlockStorageDriver"), &iter) != KERN_SUCCESS { return }
        defer { IOObjectRelease(iter) }
        while true {
            let obj = IOIteratorNext(iter)
            if obj == 0 { break }
            var child: io_object_t = 0
            var nm = ""
            if IORegistryEntryGetChildEntry(obj, kIOServicePlane, &child) == KERN_SUCCESS {
                nm = cfString(ioProperty(child, k.bsd))
                IOObjectRelease(child)
            }
            // physical disks only: skip disk images ("Virtual Interface") and idle readers
            if nm.isEmpty || disks.count == MAX_DISKS || isVirtual(obj) || !diskHasIo(obj) {
                IOObjectRelease(obj)
                continue
            }
            var dk = Disk(obj: obj, name: nm)
            dk.r = reg.add("d.\(nm).r", 1)
            dk.w = reg.add("d.\(nm).w", 1)
            dk.u = reg.add("d.\(nm).u", 1)
            disks.append(dk)
        }
    }

    private func isVirtual(_ obj: io_object_t) -> Bool {
        let opts = IOOptionBits(kIORegistryIterateRecursively | kIORegistryIterateParents)
        guard let pc = IORegistryEntrySearchCFProperty(obj, kIOServicePlane, k.protoChars, kCFAllocatorDefault, opts),
              cfIsDict(pc) else { return false }
        return cfString(cfGet(unsafeDowncast(pc, to: CFDictionary.self), k.physIc)) == "Virtual Interface"
    }

    private func diskHasIo(_ obj: io_object_t) -> Bool {
        guard let st = diskStats(obj) else { return false }
        return st.0 &+ st.1 > 0
    }

    private func diskStats(_ obj: io_object_t) -> (UInt64, UInt64, UInt64)? {
        guard let p = ioProperty(obj, k.stats), cfIsDict(p) else { return nil }
        let d = unsafeDowncast(p, to: CFDictionary.self)
        func get(_ key: CFString) -> UInt64 { UInt64(max(cfDictInt(d, key) ?? 0, 0)) }
        return (get(k.bytesR), get(k.bytesW), get(k.timeR) &+ get(k.timeW))
    }

    // ------------------------------------------------------------ sampling

    private func mark(_ slot: Int, _ t: inout UInt64) {
        let n = threadCpuNs()
        profNs[slot] &+= n &- t
        t = n
    }

    func sample(_ reg: Registry, _ s: Sample) {
        let nowNs = monoNs()
        let dt = prevNs > 0 ? Double(nowNs &- prevNs) / 1e9 : 0
        prevNs = nowNs
        shared = Shared()
        shared.dtS = dt
        var pt = threadCpuNs()
        if nowNs &- lastScan > 60 * NS {
            lastScan = nowNs
            scan(reg)
        }
        mark(0, &pt)
        sampleCpu(s)
        var la = [Double](repeating: 0, count: 3)
        if getloadavg(&la, 3) == 3 {
            s.setF(idLoad1, 100, la[0])
            s.setF(idLoad5, 100, la[1])
            s.setF(idLoad15, 100, la[2])
        }
        mark(1, &pt)
        sampleMem(s, dt)
        mark(2, &pt)
        sampleNet(s, dt)
        mark(3, &pt)
        sampleDisk(s, dt)
        fs.sample(reg, s, nowNs)
        mark(4, &pt)
        // IOReport sampling costs ~4.5 ms of CPU (mostly inside the Energy
        // Model driver), so it runs every 4 s; counters are cumulative, so
        // energy stays exact and the held power is the 4 s average.
        if iorPrevNs == 0 || nowNs &- iorPrevNs >= IOR_EVERY_NS { samplePower(nowNs) }
        for (i, v) in powerLast.enumerated() {
            if let w = v { s.setF(powerIds[i], i == 4 ? 1 : 10, w) }
        }
        shared.pkgW = powerLast[0]
        shared.gpuW[0] = powerLast[1]
        mark(5, &pt)
        // SMC first: the battery's SystemLoad is the fallback when PSTR
        // is missing or fails to read this sample
        sampleSmc(s)
        sampleBattery(s)
        sampleGpuMem(s)
        mark(6, &pt)
        if nowNs &- lastSlow >= 10 * NS || lastSlow == 0 {
            lastSlow = nowNs
            readTemps()
            readFans()
            battWLast = batteryWatts()
        }
        for (k, v) in fanLast.enumerated() {
            if let x = v { s.setF(fanIds[k], 1, x) }
        }
        if let bid = battWId, let w = battWLast { s.setF(bid, 10, w) }
        for (i, t) in tempLast.enumerated() {
            if let v = t { s.setF(idT[i], 1, v) }
        }
        mark(7, &pt)
        if let tok = thermalToken, let n = notify {
            var st: UInt64 = 0
            if n.getState(tok, &st) == 0 { s.set(idThermal, Int64(min(st, 100))) }
        }
        mark(8, &pt)
        if nowNs &- lastProcs >= 30 * NS || lastProcs == 0 {
            lastProcs = nowNs
            scanProcs(s)
        }
        mark(9, &pt)
    }

    private func sampleCpu(_ s: Sample) {
        var ncpu: natural_t = 0
        var pinfo: processor_info_array_t? = nil
        var cnt: mach_msg_type_number_t = 0
        if host_processor_info(host, PROCESSOR_CPU_LOAD_INFO, &ncpu, &pinfo, &cnt) != KERN_SUCCESS { return }
        guard let arr = pinfo else { return }
        defer {
            vm_deallocate(mach_task_self_, vm_address_t(UInt(bitPattern: arr)), vm_size_t(Int(cnt) * MemoryLayout<integer_t>.size))
        }
        let n = min(Int(ncpu), ncores, Int(cnt) / 4)
        var cur = [[UInt64]](repeating: [0, 0, 0, 0], count: n)
        // CPU_STATE_USER, SYSTEM, IDLE, NICE
        for i in 0..<n {
            for kk in 0..<4 { cur[i][kk] = UInt64(UInt32(bitPattern: arr[i * 4 + kk])) }
        }
        if havePrev {
            var tot: [UInt64] = [0, 0, 0, 0]
            var grp: [[Double]] = [[0, 0], [0, 0]] // [e/p][busy,total]
            for i in 0..<n {
                var dl: [UInt64] = [0, 0, 0, 0]
                var all: UInt64 = 0
                for kk in 0..<4 {
                    // u32 counters wrap
                    dl[kk] = (cur[i][kk] &- prev[i][kk]) & 0xffff_ffff
                    tot[kk] += dl[kk]
                    all += dl[kk]
                }
                if all == 0 { continue }
                let busy = all - dl[2]
                s.setF(coreIds[i], 1, 100 * Double(busy) / Double(all))
                let g = i < nE ? 0 : 1
                grp[g][0] += Double(busy)
                grp[g][1] += Double(all)
            }
            let all = tot[0] + tot[1] + tot[2] + tot[3]
            if all > 0 {
                let f = 100 / Double(all)
                s.setF(idCpu, 10, Double(all - tot[2]) * f)
                s.setF(idUsr, 1, Double(tot[0]) * f)
                s.setF(idSys, 1, Double(tot[1]) * f)
                s.setF(idNice, 1, Double(tot[3]) * f)
                // ticks are 1/100 s
                shared.busyUs = Double(all - tot[2]) * 10000
            }
            if nE > 0 && grp[0][1] > 0 { s.setF(idCpuE, 1, 100 * grp[0][0] / grp[0][1]) }
            if nE > 0 && grp[1][1] > 0 { s.setF(idCpuP, 1, 100 * grp[1][0] / grp[1][1]) }
        }
        for i in 0..<n { prev[i] = cur[i] }
        havePrev = true
    }

    private func sampleMem(_ s: Sample, _ dt: Double) {
        var vm = vm_statistics64()
        var cnt = mach_msg_type_number_t(MemoryLayout<vm_statistics64>.size / MemoryLayout<integer_t>.size)
        let r = withUnsafeMutablePointer(to: &vm) {
            $0.withMemoryRebound(to: integer_t.self, capacity: Int(cnt)) { host_statistics64(host, HOST_VM_INFO64, $0, &cnt) }
        }
        func subSat(_ a: UInt64, _ b: UInt64) -> UInt64 { a > b ? a - b : 0 }
        if r == KERN_SUCCESS {
            let pg = page
            let app = subSat(UInt64(vm.internal_page_count), UInt64(vm.purgeable_count)) &* pg
            let wired = UInt64(vm.wire_count) &* pg
            let compressed = UInt64(vm.compressor_page_count) &* pg
            let used = app &+ wired &+ compressed
            let cache = (UInt64(vm.external_page_count) + UInt64(vm.purgeable_count)) &* pg
            s.set(idMtotal, Int64(memTotal >> 20))
            s.set(idMused, Int64(used >> 20))
            s.set(idMavail, Int64(subSat(memTotal, used) >> 20))
            s.set(idMcache, Int64(cache >> 20))
            s.set(idMapp, Int64(app >> 20))
            s.set(idMwired, Int64(wired >> 20))
            s.set(idMcomp, Int64(compressed >> 20))
            s.set(idMfree, Int64(((UInt64(vm.free_count) + UInt64(vm.speculative_count)) &* pg) >> 20))
            if let p = prevVm, dt > 0 {
                s.setF(idSwin, 1, sig2(Double(subSat(vm.swapins, p.swapins)) / dt))
                s.setF(idSwout, 1, sig2(Double(subSat(vm.swapouts, p.swapouts)) / dt))
                s.setF(idMajflt, 1, sig2(Double(subSat(vm.pageins, p.pageins)) / dt))
            }
            prevVm = vm
        }
        var xs = xsw_usage()
        var len = MemoryLayout<xsw_usage>.size
        if sysctlbyname("vm.swapusage", &xs, &len, nil, 0) == 0 {
            s.set(idSwtotal, Int64(xs.xsu_total >> 20))
            s.set(idSwused, Int64(xs.xsu_used >> 20))
        }
    }

    private func sampleNet(_ s: Sample, _ dt: Double) {
        if nets.isEmpty { return }
        for e in rtEntries(&rtbuf) {
            for i in nets.indices where nets[i].index == e.index && nets[i].seen {
                if let p = nets[i].prev, dt > 0, e.ibytes >= p.0, e.obytes >= p.1 {
                    s.setF(nets[i].rx, 1, sig2(Double(e.ibytes - p.0) / 1024 / dt))
                    s.setF(nets[i].tx, 1, sig2(Double(e.obytes - p.1) / 1024 / dt))
                }
                nets[i].prev = (e.ibytes, e.obytes)
                s.set(nets[i].rxt, Int64(e.ibytes >> 20))
                s.set(nets[i].txt, Int64(e.obytes >> 20))
            }
        }
    }

    private func sampleDisk(_ s: Sample, _ dt: Double) {
        func subSat(_ a: UInt64, _ b: UInt64) -> UInt64 { a > b ? a - b : 0 }
        for i in disks.indices {
            guard let cur = diskStats(disks[i].obj) else { continue }
            if let p = disks[i].prev, dt > 0 {
                s.setF(disks[i].r, 1, sig2(Double(subSat(cur.0, p.0)) / 1024 / dt))
                s.setF(disks[i].w, 1, sig2(Double(subSat(cur.1, p.1)) / 1024 / dt))
                s.setF(disks[i].u, 1, min(100, Double(subSat(cur.2, p.2)) / 1e7 / dt))
            }
            disks[i].prev = cur
        }
    }

    private func samplePower(_ nowNs: UInt64) {
        guard let r = ior, let sub = iorSub, let chans = iorChans,
              let cur = r.createSamples(sub, chans, nil)?.takeRetainedValue() else { return }
        let prevS = iorPrev
        let prevNs = iorPrevNs
        iorPrev = cur
        iorPrevNs = nowNs
        guard let p = prevS else { return }
        let dt = Double(nowNs &- prevNs) / 1e9
        if dt <= 0 { return }
        guard let delta = r.createSamplesDelta(p, cur, nil)?.takeRetainedValue(),
              let arr = cfGet(delta, k.channels), CFGetTypeID(arr) == CFArrayGetTypeID() else { return }
        var cpuJ = 0.0, gpuJ = 0.0, aneJ = 0.0, dramJ = 0.0, gpu0J = 0.0
        var gpuBusy = 0.0, gpuAll = 0.0
        var haveGpuEnergy = false
        for item in cfArrayItems(unsafeDowncast(arr, to: CFArray.self)) {
            let it = unsafeDowncast(item, to: CFDictionary.self)
            let grp = cfString(r.channelGetGroup(it))
            let name = cfString(r.channelGetChannelName(it))
            if grp == "Energy Model" {
                // skip the per-state "DTL" breakdowns quickly
                if name.contains("DTL") { continue }
                let j = energyJ(Double(r.simpleGetIntegerValue(it, 0)), cfString(r.channelGetUnitLabel(it)))
                if name == "CPU Energy" {
                    cpuJ += j
                } else if name == "GPU Energy" {
                    gpuJ += j
                    haveGpuEnergy = true
                } else if name.hasPrefix("GPU") && !name.hasPrefix("GPU SRAM") {
                    gpu0J += j
                } else if name.hasPrefix("ANE") {
                    aneJ += j
                } else if name.hasPrefix("DRAM") {
                    dramJ += j
                }
            } else if grp == "GPU Stats" && name == "GPUPH" {
                let sc = r.stateGetCount(it)
                var kk: Int32 = 0
                while kk < sc {
                    let res = Double(r.stateGetResidency(it, kk))
                    let st = cfString(r.stateGetNameForIndex(it, kk))
                    gpuAll += res
                    if st != "OFF" && st != "IDLE" && st != "DOWN" { gpuBusy += res }
                    kk += 1
                }
            }
        }
        if !haveGpuEnergy { gpuJ = gpu0J }
        powerLast = [cpuJ / dt, gpuJ / dt, aneJ / dt, dramJ / dt, gpuAll > 0 ? 100 * gpuBusy / gpuAll : nil]
    }

    private func sampleSmc(_ s: Sample) {
        sysFromSmc = false
        guard let sm = smc else { return }
        if let inf = smcSys, let w = sm.readFloat(fourcc("PSTR"), inf), w > 0 {
            s.setF(idPSys, 10, Double(w))
            sysFromSmc = true
        }
        if let inf = smcDisp, let w = sm.readFloat(smcDispKey, inf), w >= 0 {
            s.setF(idPDisp, 10, Double(w))
        }
    }

    /// Unified memory the GPU has in use / has allocated (bytes -> MiB).
    private func sampleGpuMem(_ s: Sample) {
        if agx == 0 { return }
        guard let ps = ioProperty(agx, k.perf), cfIsDict(ps) else { return }
        let d = unsafeDowncast(ps, to: CFDictionary.self)
        guard let used = cfDictInt(d, k.gin), let alloc = cfDictInt(d, k.galloc), used >= 0, alloc > 0 else { return }
        s.set(idGmem, used >> 20)
        s.set(idGmemt, alloc >> 20)
    }

    private func sampleBattery(_ s: Sample) {
        if batt == 0 { return }
        if let t = ioProperty(batt, k.telemetry), cfIsDict(t), !sysFromSmc,
           let mw = cfDictInt(unsafeDowncast(t, to: CFDictionary.self), k.sysLoad), mw > 0 {
            s.setF(idPSys, 10, Double(mw) / 1000)
        }
        let cur = cfInt(ioProperty(batt, k.curCap))
        let mx = cfInt(ioProperty(batt, k.maxCap))
        if let c = cur, let m = mx, m > 0 { s.setF(idBatt, 1, 100 * Double(c) / Double(m)) }
        if let e = cfInt(ioProperty(batt, k.ext)) { s.set(idAc, e) }
    }

    private func readTemps() {
        guard let h = hid else { return }
        var sum = [0.0, 0, 0, 0], mx = [-1000.0, -1000, -1000, -1000], cnt = [0.0, 0, 0, 0]
        for (svc, kind) in temps {
            guard let ev = h.serviceCopyEvent(svc, 15, 0, 0)?.takeRetainedValue() else { continue }
            let v = h.eventGetFloatValue(ev, 15 << 16)
            if !macPlausibleTemp(v) { continue }
            let kk = kind.rawValue
            sum[kk] += v
            cnt[kk] += 1
            mx[kk] = max(mx[kk], v)
        }
        for kk in 0..<4 {
            // CPU: hottest die sensor (matches what throttling reacts to); others: average
            tempLast[kk] = cnt[kk] == 0 ? nil : kk == 0 ? mx[kk] : sum[kk] / cnt[kk]
        }
    }

    private func scanProcs(_ s: Sample) {
        guard let lp = libproc else { return }
        // size the buffer from the current count (no fixed 8192-pid cap)
        let want = Int(lp.listAllPids(nil, 0))
        if want <= 0 { return }
        if pids.count < want + 64 { pids = [Int32](repeating: 0, count: want + 256) }
        let n = Int(pids.withUnsafeMutableBytes { lp.listAllPids($0.baseAddress, Int32($0.count)) })
        if n <= 0 { return }
        var ag: [Int64] = [0, 0, 0]
        var nb = [UInt8](repeating: 0, count: 64)
        for pid in pids.prefix(min(n, pids.count)) {
            let kk = Int(nb.withUnsafeMutableBytes { lp.name(pid, $0.baseAddress, 64) })
            if kk <= 0 { continue }
            if let a = agentKind(String(decoding: nb[0..<min(kk, 64)], as: UTF8.self)) { ag[a] += 1 }
        }
        s.set(idProcs, Int64(n))
        for kk in 0..<3 { s.set(idAg[kk], ag[kk]) }
    }

    /// Host description for clients (key=value lines; see docs/PROTOCOL.md).
    func info(_ out: inout String) {
        out += "os=macos\n"
        fs.info(&out)
        out += "cpu=\(cpuName)\ncores=\(ncores)\n"
        if nE > 0 { out += "cores.e=\(nE)\n" }
        var bt = timeval()
        var bl = MemoryLayout<timeval>.size
        if sysctlbyname("kern.boottime", &bt, &bl, nil, 0) == 0 && bt.tv_sec > 0 { out += "boot=\(bt.tv_sec)\n" }
        if ior != nil { out += "gpu.m0=\(cpuName) GPU\n" }
        for n in nets {
            out += "if.\(n.name)=\(n.kind)\n"
            if let a = ipv4Of(n.name) { out += "addr.\(n.name)=\(a)\n" }
        }
        if ior == nil { out += "note.power=IOReport unavailable\n" }
        for k in fanIds.indices {
            out += "fan.\(k)=Fan \(k + 1)\n"
            if let x = fanMax[k] { out += "fan.\(k).max=\(zf(x, 0))\n" }
        }
        if smc != nil || batt != 0 { out += "sensors=1\n" }
    }

    var hasSensors: Bool { smc != nil || batt != 0 }

    // ------------------------------------------------------------ fans, battery, sensors

    /// Fans from the SMC: F<n>Ac (actual rpm), F<n>Mn / F<n>Mx (limits).
    private func initFans(_ reg: Registry) {
        guard let sm = smc else { return }
        var n = 0
        if let inf = sm.keyInfo(fourcc("FNum")), let v = sm.readValue(fourcc("FNum"), inf) {
            n = v.isFinite && v > 0 ? Int(min(v, Double(MAX_FANS))) : 0
        }
        for i in 0..<min(n, MAX_FANS) {
            let key = fourcc("F\(i)Ac")
            guard let inf = sm.keyInfo(key), Smc.numericType(inf) else { continue }
            let k = fanIds.count
            fanInfo.append(inf)
            fanIds.append(reg.add("fan.\(k)", 1))
            var mx: Double? = nil, mn: Double? = nil
            for (j, ch) in ["x", "n"].enumerated() {
                let lk = fourcc("F\(i)M\(ch)")
                guard let li = sm.keyInfo(lk) else { continue }
                let v = sm.readValue(lk, li)
                if j == 0 { mx = v } else { mn = v }
            }
            fanMax.append(mx)
            fanMin.append(mn)
            fanLast.append(nil)
        }
    }

    private func readFans() {
        guard let sm = smc else { return }
        for k in fanIds.indices {
            let v = sm.readValue(fourcc("F\(k)Ac"), fanInfo[k])
            fanLast[k] = v.flatMap { $0 >= 0 && $0 < 30000 ? $0 : nil }
        }
    }

    private func prop(_ key: CFString) -> Int64? { cfInt(ioProperty(batt, key)) }

    /// Battery power: + charging, - discharging (Voltage mV x Amperage mA).
    private func batteryWatts() -> Double? {
        if batt == 0 { return nil }
        guard let v = prop(bk.voltage), let a = prop(bk.amperage) else { return nil }
        return Double(v) * Double(a) / 1e6
    }

    private func battery(_ s: Sample) -> BatteryInfo? {
        if batt == 0 { return nil }
        var b = BatteryInfo()
        if let cur = prop(k.curCap), let mx = prop(k.maxCap), mx > 0 { b.pct = 100 * Double(cur) / Double(mx) }
        b.cycles = prop(bk.cycles).map { Double($0) }
        b.designCycles = prop(bk.designCycles).map { Double($0) }
        if let v = prop(bk.voltage) { b.volts = Double(v) / 1000 }
        if let a = prop(bk.amperage) { b.amps = Double(a) / 1000 }
        if let v = b.volts, let a = b.amps { b.watts = v * a }
        let ext = (prop(k.ext) ?? 0) != 0
        let charging = (prop(bk.charging) ?? 0) != 0
        let full = (prop(bk.full) ?? 0) != 0
        b.state = charging ? "charging" : full ? "full" : ext ? "on AC, not charging" : "discharging"
        let mins = charging ? prop(bk.toFull) : !ext ? prop(bk.toEmpty) : nil
        if let t = mins, t > 0 && t < 65535 { b.minutes = Double(t) }
        if let dd = ioProperty(batt, bk.data), cfIsDict(dd) {
            let d = unsafeDowncast(dd, to: CFDictionary.self)
            let design = cfDictInt(d, bk.designCap)
            let raw = cfDictInt(d, bk.rawMax) ?? cfDictInt(d, bk.nominal)
            b.designMah = design.map { Double($0) }
            b.fullMah = raw.map { Double($0) }
            if let de = design, let r = raw, de > 0 { b.health = 100 * Double(r) / Double(de) }
        }
        if let ad = ioProperty(batt, bk.adapter), ext && cfIsDict(ad) {
            b.adapterW = cfDictInt(unsafeDowncast(ad, to: CFDictionary.self), bk.watts).map { Double($0) }
        }
        // Intel Macs report Temperature in 0.01 C; Apple Silicon has the gas gauge sensor
        if let t = prop(bk.temp) {
            b.temp = Double(t) / 100
        } else if s.get(idT[3]) != MISSING {
            b.temp = Double(s.get(idT[3]))
        }
        return b
    }

    /// Every SMC temperature, power, voltage and current key, once (about
    /// 0.4 s on an M1 Pro: 2000+ keys, one call each).
    private func enumerateSmc() {
        smcEnumerated = true
        guard let sm = smc else { return }
        let n = sm.keyCount()
        var i: UInt32 = 0
        while i < n && i < 8192 {
            defer { i += 1 }
            guard let key = sm.keyAt(i) else { continue }
            let kb: [UInt8] = [UInt8(key >> 24), UInt8((key >> 16) & 0xff), UInt8((key >> 8) & 0xff), UInt8(key & 0xff)]
            guard let grp = smcGroup(kb), let inf = sm.keyInfo(key), Smc.numericType(inf),
                  let v = sm.readValue(key, inf) else { continue }
            if !smcPlausible(kb[0], v) { continue }
            smcList.append(SmcKey(key: key, info: inf, group: grp.group, what: grp.what, value: v, rail: kb[0] != UInt8(ascii: "T")))
        }
        smcTempsNs = monoNs()
    }

    /// Sensor list for the sensors panel (see docs/PROTOCOL.md, `N`). SMC
    /// reads cost about 90 us each and there are hundreds of keys, so each
    /// refresh (at most every 4 s, however many clients ask) re-reads a
    /// slice of them in turn: 40 temperatures and 8 rails, about 4 ms.
    func sensorList(_ reg: Registry, _ s: Sample, _ out: inout [UInt8]) {
        if !smcEnumerated { enumerateSmc() }
        let nowV = monoNs()
        if nowV &- smcTempsNs >= 4 * NS && nowV >= smcTempsNs, let sm = smc {
            smcTempsNs = nowV
            let n = smcList.count
            var temps = 0, rails = 0, i = 0
            // temperatures from one cursor, rails from the other
            while i < n && temps < 40 {
                i += 1
                smcTcur = (smcTcur + 1) % n
                if smcList[smcTcur].rail { continue }
                smcList[smcTcur].value = sm.readValue(smcList[smcTcur].key, smcList[smcTcur].info)
                temps += 1
            }
            i = 0
            while i < n && rails < 8 {
                i += 1
                smcRcur = (smcRcur + 1) % n
                if !smcList[smcRcur].rail { continue }
                smcList[smcRcur].value = sm.readValue(smcList[smcRcur].key, smcList[smcRcur].info)
                rails += 1
            }
        }
        for kk in smcList {
            let kb: [UInt8] = [UInt8(kk.key >> 24), UInt8((kk.key >> 16) & 0xff), UInt8((kk.key >> 8) & 0xff), UInt8(kk.key & 0xff)]
            let ks = String(decoding: kb, as: UTF8.self)
            let label = kk.what.isEmpty ? ks : "\(kk.what) \(ks)"
            let unit: String
            switch kb[0] {
            case UInt8(ascii: "T"): unit = "C"
            case UInt8(ascii: "P"): unit = "W"
            case UInt8(ascii: "V"): unit = "V"
            default: unit = "A"
            }
            let v = kk.value.flatMap { smcPlausible(kb[0], $0) ? $0 : nil }
            sensorRow(&out, kk.group, label, unit, v, nil)
        }
        for kf in fanIds.indices {
            sensorRow(&out, "fans", "Fan \(kf + 1)", "rpm", fanLast[kf], fanMax[kf])
        }
        if let b = battery(s) { b.write(&out) }
    }

    func setProfile(_ on: Bool) {}

    /// Thread CPU ns per phase, summed over every sample since init (as Zig).
    func profile() -> [(String, UInt64)] { Array(zip(profNames, profNs)) }
}
#endif

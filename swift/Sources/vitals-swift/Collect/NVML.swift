// NVIDIA Management Library through dlopen("libnvidia-ml.so.1"). No process
// is ever spawned. Every symbol is optional except init/count/handle.
// Needs a glibc build: the fully static musl SDK has no working dlopen.
#if os(Linux)

typealias NvDev = OpaquePointer?
private typealias FnCount = @convention(c) (UnsafeMutablePointer<UInt32>) -> Int32
private typealias FnHandle = @convention(c) (UInt32, UnsafeMutablePointer<NvDev>) -> Int32
private typealias FnName = @convention(c) (NvDev, UnsafeMutablePointer<CChar>, UInt32) -> Int32
private typealias FnRaw = @convention(c) (NvDev, UnsafeMutableRawPointer) -> Int32
private typealias FnU = @convention(c) (NvDev, UnsafeMutablePointer<UInt32>) -> Int32
private typealias FnSensor = @convention(c) (NvDev, Int32, UnsafeMutablePointer<UInt32>) -> Int32
private typealias FnU64 = @convention(c) (NvDev, UnsafeMutablePointer<UInt64>) -> Int32
private typealias FnI32 = @convention(c) (NvDev, UnsafeMutablePointer<Int32>) -> Int32
private typealias FnProcs = @convention(c) (NvDev, UnsafeMutablePointer<UInt32>, UnsafeMutableRawPointer) -> Int32
private typealias FnPutil = @convention(c) (NvDev, UnsafeMutableRawPointer, UnsafeMutablePointer<UInt32>, UInt64) -> Int32
private typealias FnInit = @convention(c) () -> Int32

struct NvStats {
    var util: UInt32? = nil
    var memUtil: UInt32? = nil
    var memUsed: UInt64? = nil
    var memTotal: UInt64? = nil
    var powerW: Double? = nil
    var limitW: Double? = nil
    var temp: UInt32? = nil
    var smMhz: UInt32? = nil
    var memMhz: UInt32? = nil
    var reasons: UInt64? = nil
    var fan: UInt32? = nil
    var pstate: Int32? = nil
}

/// nvmlProcessInfo_t (v2/v3 layout): pid u32 @0, usedGpuMemory u64 @8, 24 bytes.
struct NvProc {
    var pid: UInt32
    var usedGpuMemory: UInt64
}

/// nvmlProcessUtilizationSample_t: pid u32 @0, timeStamp u64 @8, smUtil u32 @16, 32 bytes.
struct NvProcUtil {
    var pid: UInt32
    var timestamp: UInt64
    var smUtil: UInt32
}

let NV_MAX_DEVS = 8

private func sym<T>(_ lib: UnsafeMutableRawPointer, _ name: String, _ t: T.Type) -> T? {
    guard let p = dlsym(lib, name) else { return nil }
    return unsafeBitCast(p, to: t)
}

final class Nvml {
    private let count: FnCount
    private let handle: FnHandle
    private let fName: FnName?
    private let fUtil: FnRaw?
    private let fMem: FnRaw?
    private let fPower: FnU?
    private let fLimit: FnU?
    private let fTemp: FnSensor?
    private let fClock: FnSensor?
    private let fReasons: FnU64?
    private let fFan: FnU?
    private let fPstate: FnI32?
    private let fCompute: FnProcs?
    private let fGraphics: FnProcs?
    private let fPutil: FnPutil?
    private(set) var devs: [NvDev] = []
    private(set) var names: [String] = []
    private var lastPutilTs: [UInt64] = []
    /// raw buffers for the per-process queries (256 entries each)
    private let procBuf = UnsafeMutableRawPointer.allocate(byteCount: 256 * 24, alignment: 8)
    private let putilBuf = UnsafeMutableRawPointer.allocate(byteCount: 256 * 32, alignment: 8)

    private init?(_ lib: UnsafeMutableRawPointer) {
        guard let initF = sym(lib, "nvmlInit_v2", FnInit.self),
              let c = sym(lib, "nvmlDeviceGetCount_v2", FnCount.self),
              let h = sym(lib, "nvmlDeviceGetHandleByIndex_v2", FnHandle.self) else { return nil }
        count = c
        handle = h
        fName = sym(lib, "nvmlDeviceGetName", FnName.self)
        fUtil = sym(lib, "nvmlDeviceGetUtilizationRates", FnRaw.self)
        fMem = sym(lib, "nvmlDeviceGetMemoryInfo", FnRaw.self)
        fPower = sym(lib, "nvmlDeviceGetPowerUsage", FnU.self)
        fLimit = sym(lib, "nvmlDeviceGetEnforcedPowerLimit", FnU.self)
        fTemp = sym(lib, "nvmlDeviceGetTemperature", FnSensor.self)
        fClock = sym(lib, "nvmlDeviceGetClockInfo", FnSensor.self)
        fReasons = sym(lib, "nvmlDeviceGetCurrentClocksEventReasons", FnU64.self)
            ?? sym(lib, "nvmlDeviceGetCurrentClocksThrottleReasons", FnU64.self)
        fFan = sym(lib, "nvmlDeviceGetFanSpeed", FnU.self)
        fPstate = sym(lib, "nvmlDeviceGetPerformanceState", FnI32.self)
        fCompute = sym(lib, "nvmlDeviceGetComputeRunningProcesses_v3", FnProcs.self)
            ?? sym(lib, "nvmlDeviceGetComputeRunningProcesses_v2", FnProcs.self)
        fGraphics = sym(lib, "nvmlDeviceGetGraphicsRunningProcesses_v3", FnProcs.self)
            ?? sym(lib, "nvmlDeviceGetGraphicsRunningProcesses_v2", FnProcs.self)
        fPutil = sym(lib, "nvmlDeviceGetProcessUtilization", FnPutil.self)
        if initF() != 0 { return nil }
        var n: UInt32 = 0
        if count(&n) != 0 { return nil }
        for i in 0..<n {
            if devs.count == NV_MAX_DEVS { break }
            var d: NvDev = nil
            if handle(i, &d) != 0 { continue }
            var name = "NVIDIA GPU"
            if let f = fName {
                var buf = [CChar](repeating: 0, count: 96)
                if f(d, &buf, 96) == 0 { name = cString(buf) }
            }
            if name.hasPrefix("NVIDIA ") { name = String(name.dropFirst(7)) }
            if name.hasPrefix("GeForce ") { name = String(name.dropFirst(8)) }
            devs.append(d)
            names.append(utf8Prefix(name, 63))
            lastPutilTs.append(0)
        }
        if devs.isEmpty { return nil }
    }

    deinit {
        procBuf.deallocate()
        putilBuf.deallocate()
    }

    /// A library that found a GPU is never closed, so the function pointers
    /// stay valid. As in Zig, one that finds none is shut down and unloaded:
    /// on a host with NVIDIA's userspace but no NVIDIA GPU, nvmlInit's
    /// ~18 MiB would otherwise stay resident in the daemon.
    static func load() -> Nvml? {
        // no NVIDIA kernel driver: nvmlInit would fail, and it loads libcuda
        // first, which stays mapped after dlclose (as Zig)
        if access("/proc/driver/nvidia/version", F_OK) != 0 { return nil }
        guard let lib = dlopen("libnvidia-ml.so.1", RTLD_LAZY) else { return nil }
        if let nv = Nvml(lib) { return nv }
        typealias FnShutdown = @convention(c) () -> Int32
        // NOT_INITIALIZED when nvmlInit failed
        if let shutdown = sym(lib, "nvmlShutdown", FnShutdown.self) { _ = shutdown() }
        dlclose(lib)
        return nil
    }

    var n: Int { devs.count }

    /// nvmlInit touches ~18 MiB of libnvidia-ml's .bss and never reads it
    /// again. Ask the kernel to page those anonymous mappings out
    /// (MADV_PAGEOUT, Linux 5.4+). Returns bytes.
    static func pageOutInitMemory() -> Int {
        guard let maps = try? readFile("/proc/self/maps", max: 64 << 20) else { return 0 }
        var prevNv = false
        var total = 0
        forEachLine(maps[...]) { line in
            var f = Fields(line)
            guard let range = f.next() else { return }
            let path = mapsPath(line)
            defer {
                let ps = String(decoding: path, as: UTF8.self)
                prevNv = ps.contains("libnvidia-ml") || ps.contains("libcuda")
            }
            guard let dash = indexOf(range, UInt8(ascii: "-")),
                  let lo = UInt(String(decoding: range[range.startIndex..<dash], as: UTF8.self), radix: 16),
                  let hi = UInt(String(decoding: range[(dash + 1)...], as: UTF8.self), radix: 16), hi > lo else { return }
            if path.isEmpty && prevNv && hi - lo >= 1 << 20 {
                if madvise(UnsafeMutableRawPointer(bitPattern: lo), Int(hi - lo), 21) == 0 { total += Int(hi - lo) }
            }
        }
        return total
    }

    /// Read device i. `slow` also reads the rarely changing, expensive fields
    /// (fan, limit, pstate). The energy counter is never read per sample.
    func read(_ i: Int, slow: Bool) -> NvStats {
        let h = devs[i]
        var s = NvStats()
        var x: UInt32 = 0
        if let g = fUtil {
            var u: (UInt32, UInt32) = (0, 0)
            if withUnsafeMutableBytes(of: &u, { g(h, $0.baseAddress!) }) == 0 {
                s.util = u.0
                s.memUtil = u.1
            }
        }
        if let g = fMem {
            var m: (UInt64, UInt64, UInt64) = (0, 0, 0)
            if withUnsafeMutableBytes(of: &m, { g(h, $0.baseAddress!) }) == 0 {
                s.memUsed = m.2
                s.memTotal = m.0
            }
        }
        if let g = fPower, g(h, &x) == 0 { s.powerW = Double(x) / 1000 }
        if slow, let g = fLimit, g(h, &x) == 0 { s.limitW = Double(x) / 1000 }
        if let g = fTemp, g(h, 0, &x) == 0 { s.temp = x }
        if let g = fClock {
            if g(h, 1, &x) == 0 { s.smMhz = x } // NVML_CLOCK_SM
            if g(h, 2, &x) == 0 { s.memMhz = x } // NVML_CLOCK_MEM
        }
        if let g = fReasons {
            var r: UInt64 = 0
            if g(h, &r) == 0 { s.reasons = r }
        }
        if slow {
            if let g = fFan, g(h, &x) == 0 { s.fan = x }
            if let g = fPstate {
                var p: Int32 = 0
                if g(h, &p) == 0 { s.pstate = p }
            }
        }
        return s
    }

    /// Processes using device i (compute and graphics), VRAM in bytes. The
    /// count NVML reports is never trusted beyond the buffer (Zig does).
    func processes(_ i: Int) -> [NvProc] {
        var out: [NvProc] = []
        for g in [fCompute, fGraphics] {
            guard let g = g else { continue }
            var cnt: UInt32 = 256
            if g(devs[i], &cnt, procBuf) != 0 { continue }
            for k in 0..<min(Int(cnt), 256) {
                out.append(NvProc(pid: procBuf.load(fromByteOffset: k * 24, as: UInt32.self),
                                  usedGpuMemory: procBuf.load(fromByteOffset: k * 24 + 8, as: UInt64.self)))
            }
        }
        return out
    }

    /// Per-process SM utilization samples since the previous call.
    func processUtil(_ i: Int) -> [NvProcUtil] {
        guard let g = fPutil else { return [] }
        var cnt: UInt32 = 256
        if g(devs[i], putilBuf, &cnt, lastPutilTs[i]) != 0 { return [] }
        var out: [NvProcUtil] = []
        for k in 0..<min(Int(cnt), 256) {
            let u = NvProcUtil(pid: putilBuf.load(fromByteOffset: k * 32, as: UInt32.self),
                               timestamp: putilBuf.load(fromByteOffset: k * 32 + 8, as: UInt64.self),
                               smUtil: putilBuf.load(fromByteOffset: k * 32 + 16, as: UInt32.self))
            lastPutilTs[i] = max(lastPutilTs[i], u.timestamp)
            out.append(u)
        }
        return out
    }
}
#endif

/// The path of a /proc/self/maps line: everything after the five fields
/// (address, perms, offset, dev, inode), spaces included.
func mapsPath<C: Collection>(_ line: C) -> C.SubSequence where C.Element == UInt8 {
    var i = line.startIndex
    for _ in 0..<5 {
        while i < line.endIndex && line[i] == 32 { i = line.index(after: i) }
        while i < line.endIndex && line[i] != 32 { i = line.index(after: i) }
    }
    while i < line.endIndex && line[i] == 32 { i = line.index(after: i) }
    return line[i...]
}

// Platform collectors. Each implements `Collecting` (see below); the
// platform's one is the `Collector` typealias.

let MAX_GPUS = 8

/// Latest whole-machine readings for the job tracker.
struct Shared {
    var dtS: Double = 0
    /// all-CPU busy time during the last interval, microseconds
    var busyUs: Double = 0
    var pkgW: Double? = nil
    var gpuW: [Double?] = Array(repeating: nil, count: MAX_GPUS)
}

protocol Collecting: AnyObject {
    /// Register the initial series (more may appear while sampling).
    init(_ reg: Registry) throws
    /// Sample every source into `s` (values indexed by registry id; new
    /// series may be registered on the way).
    func sample(_ reg: Registry, _ s: Sample)
    /// Host description, `key=value\n` lines (docs/PROTOCOL.md, "Info keys").
    func info(_ out: inout String)
    /// Latest readings for the job tracker.
    var shared: Shared { get }
    /// The daemon answers sensor requests (`n`).
    var hasSensors: Bool { get }
    /// Sensor rows for the sensors panel (docs/PROTOCOL.md, `N`).
    func sensorList(_ reg: Registry, _ s: Sample, _ out: inout [UInt8])
    /// bench-sample: per-phase timing on/off, and the ns per phase.
    func setProfile(_ on: Bool)
    func profile() -> [(String, UInt64)]
}

#if os(Linux)
typealias Collector = LinuxCollector
#elseif os(macOS)
typealias Collector = MacCollector
#endif

/// Agent process classification from comm: 0 claude, 1 codex, 2 node.
func agentKind(_ comm: String) -> Int? {
    if comm == "claude" { return 0 }
    // Claude Code's native binary is named after its version (e.g. 2.1.3)
    let u = Array(comm.utf8)
    if !u.isEmpty && u.allSatisfy({ $0 == UInt8(ascii: ".") || ($0 >= 48 && $0 <= 57) })
        && u.filter({ $0 == UInt8(ascii: ".") }).count == 2 {
        return 0
    }
    if comm == "codex" { return 1 }
    if comm == "node" || comm.hasPrefix("node-") { return 2 }
    return nil
}

/// "AMD Ryzen 5 5600X 6-Core Processor" -> "Ryzen 5 5600X 6-Core" (first four
/// words, at most 48 bytes, cut on a UTF-8 boundary).
func cleanCpuName(_ raw: String) -> String {
    let junk = ["AMD ", "Intel(R) ", "Core(TM) ", "(R)", "(TM)", " Processor", " CPU", " with Radeon Graphics"].map { Array($0.utf8) }
    let b = Array(raw.utf8)
    var tmp: [UInt8] = []
    var i = 0
    outer: while i < b.count {
        for j in junk where i + j.count <= b.count && Array(b[i..<(i + j.count)]) == j {
            i += j.count
            continue outer
        }
        tmp.append(b[i])
        i += 1
    }
    let words = tmp.split(separator: UInt8(ascii: " ")).prefix(4)
    var out: [UInt8] = []
    for w in words {
        if !out.isEmpty { out.append(UInt8(ascii: " ")) }
        out.append(contentsOf: w)
    }
    return utf8Prefix(out, 48)
}

/// The longest prefix of `b` of at most `max` bytes that ends on a UTF-8
/// character boundary (Zig cuts mid-character; see COMPARISON.md).
func utf8Prefix(_ b: [UInt8], _ max: Int) -> String {
    if b.count <= max { return String(decoding: b, as: UTF8.self) }
    var n = max
    while n > 0 && (b[n] & 0xC0) == 0x80 { n -= 1 }
    return String(decoding: b[0..<n], as: UTF8.self)
}

func utf8Prefix(_ s: String, _ max: Int) -> String { utf8Prefix(Array(s.utf8), max) }

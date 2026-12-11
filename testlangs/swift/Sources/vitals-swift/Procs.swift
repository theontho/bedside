// Per-process statistics for the process panel (live only, never stored).
//
// The daemon scans processes only while a client asks for them (a `p`
// request in the last 10 s); otherwise this costs nothing. A scan reads, per
// process, CPU time, memory, disk bytes and (macOS) energy; rates are deltas
// against the previous scan. Names, users and command lines are looked up
// only for the rows sent. See docs/PROTOCOL.md (`p` / `P`) for the text format.
//
// What each OS gives without root:
// - Linux: /proc/<pid>/stat for every process (CPU, RSS); /proc/<pid>/io
//   (disk) only for processes of the daemon's user; no per-process network;
//   energy is an estimate: CPU package power split by CPU time share ("est").
// - macOS: proc_pid_rusage for processes of the daemon's user only (others
//   are counted as unreadable): CPU time, phys_footprint, disk bytes and
//   ri_energy_nj (measured energy). Network per process comes from
//   /usr/bin/nettop, run once per refresh while a client sorts by network.

enum ProcKey: UInt8 {
    case cpu = 0, mem, disk, net, energy
}

let PROC_KEY_NAMES = ["cpu", "mem", "disk", "net", "energy"]

func procKeyName(_ k: ProcKey) -> String { PROC_KEY_NAMES[Int(k.rawValue)] }

func procKeyFromName<S: StringProtocol>(_ s: S) -> ProcKey? {
    for (i, n) in PROC_KEY_NAMES.enumerated() where n == s { return ProcKey(rawValue: UInt8(i)) }
    return nil
}

/// One process in a scan. Rates are nil when unknown (first scan, or not
/// readable for this process).
struct Proc {
    var pid: Int32
    var cpu: Float? = nil // % of one core
    var mem: UInt64? = nil // bytes (Linux RSS, macOS phys_footprint)
    var rd: Double? = nil // disk bytes/s
    var wr: Double? = nil
    var rx: Double? = nil // network bytes/s
    var tx: Double? = nil
    var watts: Float? = nil
    var name: [UInt8] = []

    init(pid: Int32) { self.pid = pid }

    /// The name, cut to 32 bytes on a UTF-8 boundary: one copy, made from
    /// the source slice in place.
    mutating func setName(_ s: ArraySlice<UInt8>) {
        var e = s.endIndex
        if s.count > 32 {
            e = s.startIndex + 32
            while e > s.startIndex && (s[e] & 0xC0) == 0x80 { e -= 1 }
        }
        name = Array(s[s.startIndex..<e])
    }

    /// The value a sort key ranks by (higher first); -1 when unknown.
    func rank(_ k: ProcKey) -> Double {
        switch k {
        case .mem: return mem.map { Double($0) } ?? -1
        case .disk: return rd == nil && wr == nil ? -1 : (rd ?? 0) + (wr ?? 0)
        case .net: return rx == nil && tx == nil ? -1 : (rx ?? 0) + (tx ?? 0)
        case .energy: return watts.map { Double($0) } ?? -1
        case .cpu: return cpu.map { Double($0) } ?? -1
        }
    }
}

/// The longest prefix of `b` of at most `max` bytes ending on a UTF-8 boundary.
func utf8PrefixBytes(_ b: [UInt8], _ max: Int) -> ArraySlice<UInt8> {
    if b.count <= max { return b[...] }
    var n = max
    while n > 0 && (b[n] & 0xC0) == 0x80 { n -= 1 }
    return b[0..<n]
}

/// Indices of the `n` highest-ranked processes for `k` (ties: lower pid).
func procTopN(_ list: [Proc], _ k: ProcKey, _ n: Int) -> [Int] {
    let ranks = list.map { $0.rank(k) }
    var idx = Array(list.indices)
    idx.sort { a, b in
        if ranks[a] != ranks[b] { return ranks[a] > ranks[b] }
        return list[a].pid < list[b].pid
    }
    return Array(idx.prefix(n))
}

// ---------------------------------------------------------------- Linux parsers

struct ProcStatFields {
    var comm: ArraySlice<UInt8>
    var state: UInt8
    var ppid: Int32
    var ticks: UInt64 // utime + stime
    var threads: UInt32
    var start: UInt64 // starttime, clock ticks after boot
    var rssPages: UInt64
}

private func pU64<C: Collection>(_ s: C) -> UInt64 where C.Element == UInt8 {
    var v: UInt64 = 0
    if s.isEmpty { return 0 }
    for c in s {
        guard c >= 48 && c <= 57 else { return 0 }
        let (m, o1) = v.multipliedReportingOverflow(by: 10)
        let (a, o2) = m.addingReportingOverflow(UInt64(c - 48))
        if o1 || o2 { return 0 }
        v = a
    }
    return v
}

/// Parse /proc/<pid>/stat. The command name may hold spaces and parentheses,
/// so the fields start after the last ')'.
func parseProcStat(_ text: ArraySlice<UInt8>) -> ProcStatFields? {
    guard let open = text.firstIndex(of: UInt8(ascii: "(")),
          let close = text.lastIndex(of: UInt8(ascii: ")")) else { return nil }
    if close < open || close + 2 > text.endIndex { return nil }
    // the first 22 fields after the name, split on spaces and newlines (runs
    // count as one), parsed in place: only the fields used are kept, as
    // index ranges (no per-process array)
    var n = 0
    var state = UInt8(ascii: "?")
    var ppid: Int32 = 0
    var utime: UInt64 = 0, stime: UInt64 = 0, threads: UInt64 = 0, start: UInt64 = 0, rss: UInt64 = 0
    var i = close + 1
    let e = text.endIndex
    while n < 22 {
        while i < e && (text[i] == 32 || text[i] == 10) { i += 1 }
        if i >= e { break }
        let s = i
        while i < e && text[i] != 32 && text[i] != 10 { i += 1 }
        let f = text[s..<i]
        switch n {
        case 0: state = text[s]
        case 1: ppid = pI32(f)
        case 11: utime = pU64(f)
        case 12: stime = pU64(f)
        case 17: threads = pU64(f)
        case 19: start = pU64(f)
        case 21: rss = pU64(f)
        default: break
        }
        n += 1
    }
    if n < 22 { return nil }
    let (t, o) = utime.addingReportingOverflow(stime)
    return ProcStatFields(comm: text[(open + 1)..<close], state: state, ppid: ppid,
                          ticks: o ? UInt64.max : t, threads: UInt32(min(threads, UInt64(UInt32.max))),
                          start: start, rssPages: rss)
}

/// Int32(String(decoding: s)) ?? 0 without the String: an optional sign,
/// then decimal digits only; 0 when empty, malformed or out of range.
private func pI32(_ s: ArraySlice<UInt8>) -> Int32 {
    var i = s.startIndex
    var neg = false
    if i < s.endIndex && (s[i] == 43 || s[i] == 45) {
        neg = s[i] == 45
        i += 1
    }
    if i == s.endIndex { return 0 }
    var v: Int64 = 0
    while i < s.endIndex {
        let c = s[i]
        guard c >= 48 && c <= 57 else { return 0 }
        v = v * 10 + Int64(c - 48)
        if v > 2_147_483_648 { return 0 }
        i += 1
    }
    if neg { v = -v }
    if v > Int64(Int32.max) { return 0 }
    return Int32(v)
}

private func trimSpTab(_ s: ArraySlice<UInt8>) -> ArraySlice<UInt8> {
    var a = s.startIndex, b = s.endIndex
    while a < b && (s[a] == 32 || s[a] == 9) { a += 1 }
    while b > a && (s[b - 1] == 32 || s[b - 1] == 9) { b -= 1 }
    return s[a..<b]
}

private func parseU64Strict(_ s: ArraySlice<UInt8>) -> UInt64? {
    if s.isEmpty { return nil }
    var v: UInt64 = 0
    for c in s {
        guard c >= 48 && c <= 57 else { return nil }
        let (m, o1) = v.multipliedReportingOverflow(by: 10)
        let (a, o2) = m.addingReportingOverflow(UInt64(c - 48))
        if o1 || o2 { return nil }
        v = a
    }
    return v
}

/// read_bytes and write_bytes from /proc/<pid>/io (storage I/O, not cache).
func parseProcIo(_ text: ArraySlice<UInt8>) -> (UInt64, UInt64)? {
    var out: [UInt64?] = [nil, nil]
    let keys: [[UInt8]] = [Array("read_bytes:".utf8), Array("write_bytes:".utf8)]
    for line in text.split(separator: 10, omittingEmptySubsequences: false) {
        for (i, k) in keys.enumerated() where line.starts(with: k) {
            out[i] = parseU64Strict(trimSpTab(line[(line.startIndex + k.count)...]))
        }
    }
    if let r = out[0], let w = out[1] { return (r, w) }
    return nil
}

/// Real uid from /proc/<pid>/status ("Uid:\treal\teffective...").
func parseStatusUid(_ text: ArraySlice<UInt8>) -> UInt32? {
    for line in text.split(separator: 10, omittingEmptySubsequences: false) where line.starts(with: "Uid:".utf8) {
        let rest = line[(line.startIndex + 4)...]
        let tok = rest.split(whereSeparator: { $0 == 32 || $0 == 9 }).first ?? []
        guard let v = parseU64Strict(tok), v <= UInt64(UInt32.max) else { return nil }
        return UInt32(v)
    }
    return nil
}

/// /proc/<pid>/cmdline (NUL-separated) as one line, tabs and controls
/// replaced, at most `max` bytes.
func procCmdline(_ raw: ArraySlice<UInt8>, _ max: Int = 512) -> [UInt8] {
    var s = raw
    while let l = s.last, l == 0 { s = s.dropLast() }
    let n = min(s.count, max)
    let b = s.prefix(n).map { $0 < 0x20 || $0 == 0x7f ? UInt8(32) : $0 }
    return Array(utf8PrefixBytes(b, n))
}

/// macOS KERN_PROCARGS2 buffer: i32 argc, exec path, NULs, argc strings.
/// Returns the arguments joined by spaces (at most `max` bytes).
func procArgs2(_ raw: ArraySlice<UInt8>, _ max: Int = 512) -> [UInt8] {
    if raw.count < 4 { return [] }
    let b0 = raw.startIndex
    let argc = Int32(bitPattern: UInt32(raw[b0]) | UInt32(raw[b0 + 1]) << 8 | UInt32(raw[b0 + 2]) << 16 | UInt32(raw[b0 + 3]) << 24)
    var i = b0 + 4
    let e = raw.endIndex
    while i < e && raw[i] != 0 { i += 1 } // exec path
    while i < e && raw[i] == 0 { i += 1 } // padding
    var out: [UInt8] = []
    var k: Int32 = 0
    while k < argc && i < e && out.count < max {
        if k > 0 { out.append(32) }
        while i < e && raw[i] != 0 && out.count < max {
            let ch = raw[i]
            out.append(ch < 0x20 || ch == 0x7f ? 32 : ch)
            i += 1
        }
        i += 1
        k += 1
    }
    if out.count > max { out.removeLast(out.count - max) }
    return Array(utf8PrefixBytes(out, out.count))
}

/// One line of `nettop -P -L 1 -x -J bytes_in,bytes_out`: "name.pid,in,out,".
func parseNettopLine(_ line: ArraySlice<UInt8>) -> (pid: Int32, rx: UInt64, tx: UInt64)? {
    let parts = line.split(separator: UInt8(ascii: ","), omittingEmptySubsequences: false)
    if parts.count < 3 { return nil }
    let who = parts[0]
    guard let dot = who.lastIndex(of: UInt8(ascii: ".")) else { return nil }
    guard let pid = Int32(String(decoding: who[(dot + 1)...], as: UTF8.self)) else { return nil }
    guard let rx = UInt64(String(decoding: parts[1], as: UTF8.self)),
          let tx = UInt64(String(decoding: parts[2], as: UTF8.self)) else { return nil }
    return (pid, rx, tx)
}

// ---------------------------------------------------------------- wire format

/// Header fields of a `P` answer.
struct ProcHeader {
    var sort: ProcKey = .cpu
    var keys = [Bool](repeating: false, count: 5)
    var energyEst = false
    var procs = 0
    var unreadable = 0
    var window: Double = 0
    /// seconds between the daemon's scans (0: not sent, an older daemon)
    var interval: Double = 0
}

struct ProcRow {
    var pid: Int32 = 0
    var user = ""
    var cpu: Double? = nil
    var mem: Double? = nil
    var rd: Double? = nil
    var wr: Double? = nil
    var rx: Double? = nil
    var tx: Double? = nil
    var watts: Double? = nil
    var name = ""
    var args = ""
}

private func optNum<S: StringProtocol>(_ s: S) -> Double? {
    if s.isEmpty || s == "-" { return nil }
    guard let v = zigParseFloat(String(s)) else { return nil }
    return v.isFinite ? v : nil
}

/// Zig's parseFloat accepts plain decimals, exponents, inf/nan; Swift's
/// Double(String) is close enough for the numbers the daemon writes, but
/// also takes hex floats: refuse those as Zig would ("0x..." parses in Zig
/// too, so keep them).
@inline(__always) func zigParseFloat(_ s: String) -> Double? { Double(s) }

/// Parse a `P` payload: header lines (key=value) up to an empty line, then
/// one tab-separated row per process. Unknown header keys and extra columns
/// are ignored.
func parseProcs(_ text: [UInt8], _ max: Int) -> (ProcHeader, [ProcRow]) {
    var hdr = ProcHeader()
    var rows: [ProcRow] = []
    let lines = text.split(separator: 10, omittingEmptySubsequences: false)
    var li = 0
    while li < lines.count {
        let line = lines[li]
        li += 1
        if line.isEmpty { break }
        guard let eq = line.firstIndex(of: UInt8(ascii: "=")) else { continue }
        let k = String(decoding: line[line.startIndex..<eq], as: UTF8.self)
        let v = String(decoding: line[(eq + 1)...], as: UTF8.self)
        switch k {
        case "sort": hdr.sort = procKeyFromName(v) ?? .cpu
        case "keys":
            for name in v.split(separator: ",", omittingEmptySubsequences: false) {
                if let kk = procKeyFromName(name) { hdr.keys[Int(kk.rawValue)] = true }
            }
        case "energy": hdr.energyEst = v == "est"
        case "procs": hdr.procs = Int(v) ?? 0
        case "unreadable": hdr.unreadable = Int(v) ?? 0
        case "window": hdr.window = optNum(v) ?? 0
        case "interval": hdr.interval = optNum(v) ?? 0
        default: break
        }
    }
    while li < lines.count {
        if rows.count == max { break }
        let line = lines[li]
        li += 1
        if line.isEmpty { continue }
        let f = line.split(separator: 9, omittingEmptySubsequences: false)
        func s(_ i: Int) -> String { i < f.count ? String(decoding: f[i], as: UTF8.self) : "" }
        guard let pid = Int32(s(0)) else { continue }
        var r = ProcRow()
        r.pid = pid
        r.user = s(1)
        r.cpu = optNum(s(2))
        r.mem = optNum(s(3))
        r.rd = optNum(s(4))
        r.wr = optNum(s(5))
        r.rx = optNum(s(6))
        r.tx = optNum(s(7))
        r.watts = optNum(s(8))
        r.name = s(9)
        r.args = s(10)
        rows.append(r)
    }
    return (hdr, rows)
}

/// Text field with tabs and line breaks replaced (they delimit the format).
func textField(_ out: inout [UInt8], _ s: [UInt8]) {
    for ch in s { out.append(ch == 9 || ch == 10 || ch == 13 ? 32 : ch) }
}

private func numField(_ out: inout [UInt8], _ v: Double?, _ prec: Int) {
    guard let x = v, x.isFinite else {
        out.append(UInt8(ascii: "-"))
        return
    }
    out.append(contentsOf: zf(x, prec).utf8)
}

/// Write one row (see parseProcs for the column order).
func writeProcRow(_ out: inout [UInt8], _ p: Proc, _ user: [UInt8], _ args: [UInt8]) {
    out.append(contentsOf: "\(p.pid)\t".utf8)
    textField(&out, user)
    out.append(9)
    numField(&out, p.cpu.map { Double($0) }, 1)
    out.append(9)
    numField(&out, p.mem.map { Double($0) }, 0)
    out.append(9)
    numField(&out, p.rd, 0)
    out.append(9)
    numField(&out, p.wr, 0)
    out.append(9)
    numField(&out, p.rx, 0)
    out.append(9)
    numField(&out, p.tx, 0)
    out.append(9)
    numField(&out, p.watts.map { Double($0) }, 3)
    out.append(9)
    textField(&out, p.name)
    out.append(9)
    textField(&out, args)
    out.append(10)
}

// ---------------------------------------------------------------- scanner

private struct ProcPrev {
    var start: UInt64
    var cpu: UInt64 // Linux clock ticks; macOS ns
    var rd: UInt64? = nil
    var wr: UInt64? = nil
    var energy: UInt64? = nil // nJ
    var ioDenied = false
    /// Linux: /proc/<pid>/stat kept open (pread is cheaper than open + read +
    /// close); owned by whichever map holds the entry
    var statFd: Int32 = -1
    /// Linux: /proc/<pid>/io kept open for a process that used CPU (within
    /// the fd budget), owned like statFd
    var ioFd: Int32 = -1
}

#if os(macOS)
/// struct rusage_info_v6: a 16-byte UUID, then u64 fields; sized past every
/// SDK's v6. f[k]: 0 user_time, 1 system_time (mach units), 7 phys_footprint,
/// 8 proc_start_abstime, 16/17 diskio read/written, 31 billed_energy,
/// 40 energy_nj.
private let RUSAGE_WORDS = 2 + 80

private struct MacProcFns {
    typealias Rusage = @convention(c) (Int32, Int32, UnsafeMutableRawPointer?) -> Int32
    typealias PidInfo = @convention(c) (Int32, Int32, UInt64, UnsafeMutableRawPointer?, Int32) -> Int32
    typealias ListAllPids = @convention(c) (UnsafeMutableRawPointer?, Int32) -> Int32
    typealias Name = @convention(c) (Int32, UnsafeMutableRawPointer?, UInt32) -> Int32
    let rusage: Rusage
    let pidinfo: PidInfo
    let listAllPids: ListAllPids
    let name: Name

    static func load() -> MacProcFns? {
        guard let a = symbol(RTLD_DEFAULT_, "proc_pid_rusage", Rusage.self),
              let b = symbol(RTLD_DEFAULT_, "proc_pidinfo", PidInfo.self),
              let c = symbol(RTLD_DEFAULT_, "proc_listallpids", ListAllPids.self),
              let d = symbol(RTLD_DEFAULT_, "proc_name", Name.self) else { return nil }
        return MacProcFns(rusage: a, pidinfo: b, listAllPids: c, name: d)
    }
}

/// Every pid, in a buffer grown to what the kernel reports (plus slack for
/// processes started meanwhile; a full buffer is grown and asked again).
func listAllPids(_ fn: (UnsafeMutableRawPointer?, Int32) -> Int32, _ buf: inout [Int32]) -> Int {
    while true {
        let need = Int(fn(nil, 0))
        let want = max(need, 64) + 64
        if buf.count < want { buf = [Int32](repeating: 0, count: want + want / 4) }
        let n = Int(buf.withUnsafeMutableBytes { fn($0.baseAddress, Int32(clamping: $0.count)) })
        if n <= 0 { return 0 }
        if n < buf.count { return n }
        buf = [Int32](repeating: 0, count: buf.count * 2)
    }
}
#endif

// ---------------------------------------------------------------- scan period

/// How often to scan while a client wants process data. A scan costs about
/// the same per process (mostly the kernel generating /proc/<pid>/stat), so
/// a host with many processes scans half as often: every 2 s up to about
/// 1,000 processes, every 4 s above. The choice is made from the last scan's
/// count (processes seen, unreadable ones included) with hysteresis so it
/// does not flap: 2 s -> 4 s above `PROC_LARGE_ABOVE`, 4 s -> 2 s below
/// `PROC_SMALL_BELOW`. Rates are always over the actual time between scans.
let PROC_PERIOD_SMALL_NS: UInt64 = 2_000_000_000
let PROC_PERIOD_LARGE_NS: UInt64 = 4_000_000_000
let PROC_LARGE_ABOVE = 1100
let PROC_SMALL_BELOW = 900

/// The period after a scan that saw `procs` processes, from the current one.
func nextProcPeriod(_ cur: UInt64, _ procs: Int) -> UInt64 {
    if cur == PROC_PERIOD_LARGE_NS { return procs < PROC_SMALL_BELOW ? PROC_PERIOD_SMALL_NS : PROC_PERIOD_LARGE_NS }
    return procs > PROC_LARGE_ABOVE ? PROC_PERIOD_LARGE_NS : PROC_PERIOD_SMALL_NS
}

/// The mean CPU package power over a scan window, for the Linux energy
/// split: add each sample taken since the last scan, take the mean at the
/// next one, so a 4 s window splits 4 s of power, not the last second's.
struct PowerMean {
    var sum: Double = 0
    var n: UInt32 = 0

    mutating func add(_ w: Double?) {
        guard let x = w, x.isFinite else { return }
        sum += x
        n += 1
    }

    /// The mean since the last take (`fallback` when nothing was added); clears.
    mutating func take(_ fallback: Double?) -> Double? {
        let r = n > 0 ? sum / Double(n) : fallback
        self = PowerMean()
        return r
    }
}

final class ProcScanner {
    private(set) var list: [Proc] = []
    private var prev: [Int32: ProcPrev] = [:]
    private var next: [Int32: ProcPrev] = [:]
    var lastNs: UInt64 = 0
    private(set) var windowS: Double = 0
    private(set) var unreadable = 0
    /// scan period chosen from the last scan's process count (nextProcPeriod)
    private(set) var periodNs: UInt64 = PROC_PERIOD_SMALL_NS
    private var users: [UInt32: [UInt8]] = [:]
    let energyEst: Bool
    // Linux
    private var procFd: Int32 = -1
    private var page: UInt64 = 4096
    /// stat files kept open, and how many may be (below RLIMIT_NOFILE)
    private(set) var openFds = 0
    private(set) var fdBudget = 0
    // macOS
    private var pids: [Int32] = []
    private var tbNum: UInt64 = 1
    private var tbDen: UInt64 = 1
    // network (macOS nettop), on demand
    private var netUntilNs: UInt64 = 0
    private var netLastNs: UInt64 = 0
    private var netPrev: [Int32: (UInt64, UInt64)] = [:]
    private var netRates: [Int32: (Double, Double)] = [:]
    private var netOk = false
    #if os(macOS)
    private let fns = MacProcFns.load()
    private var argsBuf: [UInt8] = []
    /// proc_pid_rusage v6 works on this kernel
    private var v6Ok = false
    private var ri = [UInt64](repeating: 0, count: RUSAGE_WORDS)
    #endif

    /// Linux: the proc root ("/proc"; a fake one in tests)
    let root: String

    init(root: String = "/proc") {
        self.root = root
        #if os(Linux)
        energyEst = true
        procFd = open(root, O_RDONLY | O_DIRECTORY | O_CLOEXEC)
        let ps = sysconf(Int32(_SC_PAGESIZE))
        if ps > 0 { page = UInt64(ps) }
        // room for a stat fd per process: raise the soft limit toward the
        // hard one, and leave 512 for clients and collectors
        var rl = rlimit()
        let NOFILE = rlimitNofile
        if getrlimit(NOFILE, &rl) == 0 {
            let want = min(rl.rlim_max, 16384)
            if rl.rlim_cur < want {
                rl.rlim_cur = want
                _ = setrlimit(NOFILE, &rl)
                _ = getrlimit(NOFILE, &rl)
            }
            let cur = Int(min(rl.rlim_cur, 16384))
            fdBudget = max(cur - 512, 0)
        }
        #else
        energyEst = false
        #endif
        #if os(macOS)
        var tb = mach_timebase_info_data_t()
        if mach_timebase_info(&tb) == 0 && tb.denom > 0 {
            tbNum = UInt64(tb.numer)
            tbDen = UInt64(tb.denom)
        }
        netOk = access("/usr/bin/nettop", X_OK) == 0
        #endif
    }

    deinit {
        closeFds(&prev)
        closeFds(&next)
        if procFd >= 0 { close(procFd) }
    }

    private func closeFds(_ m: inout [Int32: ProcPrev]) {
        for (k, v) in m where v.statFd >= 0 || v.ioFd >= 0 {
            if v.statFd >= 0 {
                close(v.statFd)
                m[k]!.statFd = -1
                openFds = max(openFds - 1, 0)
            }
            if v.ioFd >= 0 {
                close(v.ioFd)
                m[k]!.ioFd = -1
                openFds = max(openFds - 1, 0)
            }
        }
    }

    /// Forget previous readings (a scan after a long pause would average
    /// rates over the whole pause). The period is kept: it follows the
    /// host's process count, not the client.
    func reset() {
        closeFds(&prev)
        prev.removeAll(keepingCapacity: true)
        lastNs = 0
        windowS = 0
    }

    /// Time from the last scan to the next one. A scan without rates (the
    /// first after a pause) is followed by one at the short period, so a
    /// client that just opened the box sees rates as soon as on a small host.
    var periodNow: UInt64 { windowS == 0 ? PROC_PERIOD_SMALL_NS : periodNs }

    /// A scan is due at `nowNs` (`slackNs`: how early a periodic caller may be).
    func due(_ nowNs: UInt64, _ slackNs: UInt64) -> Bool {
        let el: UInt64 = nowNs > lastNs ? nowNs - lastNs : 0
        return lastNs == 0 || el + slackNs >= periodNow
    }

    /// Sort keys this host can answer.
    var keys: [Bool] {
        var k = [Bool](repeating: true, count: 5)
        #if os(macOS)
        k[Int(ProcKey.net.rawValue)] = netOk
        #else
        k[Int(ProcKey.net.rawValue)] = false
        #endif
        return k
    }

    var keysText: String {
        var parts: [String] = []
        for (i, on) in keys.enumerated() where on { parts.append(PROC_KEY_NAMES[i]) }
        return parts.joined(separator: ",")
    }

    /// Read every process; rates are against the previous scan. `cpuW` is
    /// the CPU package power for the Linux energy estimate (nil: none).
    func scan(_ nowNs: UInt64, _ cpuW: Double?) {
        let dt = lastNs > 0 && nowNs > lastNs ? Double(nowNs - lastNs) / 1e9 : 0
        list.removeAll(keepingCapacity: true)
        next.removeAll(keepingCapacity: true)
        unreadable = 0
        #if os(Linux)
        scanLinux(dt, cpuW)
        #elseif os(macOS)
        scanMac(dt)
        #endif
        closeFds(&prev) // processes that are gone
        swap(&prev, &next)
        windowS = dt
        lastNs = nowNs
        periodNs = nextProcPeriod(periodNs, list.count + unreadable)
        #if os(macOS)
        if nowNs < netUntilNs && nowNs &- netLastNs >= 4_900_000_000 && nowNs >= netLastNs { sampleNet(nowNs) }
        if !netRates.isEmpty && nowNs < netUntilNs {
            for i in list.indices {
                if let r = netRates[list[i].pid] {
                    list[i].rx = r.0
                    list[i].tx = r.1
                }
            }
        }
        #endif
    }

    #if os(Linux)
    private var statBuf = [UInt8](repeating: 0, count: 1024)

    private func scanLinux(_ dt: Double, _ cpuW: Double?) {
        if procFd < 0 { return }
        guard let d = opendir(root) else { return }
        defer { closedir(d) }
        var totalDticks: UInt64 = 0
        var pathBuf = [CChar](repeating: 0, count: 48)
        var ioBuf = [UInt8](repeating: 0, count: 512)
        while let ent = readdir(d) {
            // pid from d_name, and "<pid>/" in pathBuf
            var pidV: Int64 = 0
            var nlen = 0
            let ok: Bool = withUnsafeBytes(of: &ent.pointee.d_name) { raw in
                let p = raw.bindMemory(to: UInt8.self)
                guard p.count > 0, p[0] >= 48 && p[0] <= 57 else { return false }
                var i = 0
                while i < p.count && p[i] != 0 && i < 20 {
                    let c = p[i]
                    if c < 48 || c > 57 { return false }
                    pidV = pidV * 10 + Int64(c - 48)
                    pathBuf[i] = CChar(bitPattern: c)
                    i += 1
                }
                nlen = i
                return i > 0 && i < 20 && pidV <= Int64(Int32.max)
            }
            if !ok { continue }
            let pid = Int32(pidV)
            func path(_ suffix: StaticString) {
                var j = nlen
                suffix.withUTF8Buffer { s in
                    for c in s {
                        pathBuf[j] = CChar(bitPattern: c)
                        j += 1
                    }
                }
                pathBuf[j] = 0
            }
            // the stat fd kept from the last scan (a read fails once its
            // process is gone, even if the pid was reused), else open it
            var fd: Int32 = -1
            var n = -1
            if let o = prev[pid], o.statFd >= 0 {
                fd = o.statFd
                prev[pid]!.statFd = -1
                n = preadOnce(fd, &statBuf)
                if n < 0 {
                    close(fd)
                    openFds = max(openFds - 1, 0)
                    fd = -1
                }
            }
            if n < 0 {
                path("/stat")
                fd = openat(procFd, pathBuf, O_RDONLY | O_CLOEXEC)
                if fd < 0 { continue }
                n = preadOnce(fd, &statBuf)
                if n < 0 || openFds >= fdBudget {
                    close(fd)
                    fd = -1
                } else {
                    openFds += 1
                }
            }
            if n < 0 { continue }
            guard let st = parseProcStat(statBuf[0..<n]) else {
                if fd >= 0 {
                    close(fd)
                    openFds = max(openFds - 1, 0)
                }
                continue
            }
            var p = Proc(pid: pid)
            p.mem = st.rssPages &* page
            p.setName(st.comm)
            let old = prev[pid]
            let same = old != nil && old!.start == st.start
            var np = ProcPrev(start: st.start, cpu: st.ticks, statFd: fd)
            if same && dt > 0 {
                let dtk = st.ticks >= old!.cpu ? st.ticks - old!.cpu : 0
                totalDticks &+= dtk
                p.cpu = Float(Double(dtk) / 100.0 / dt * 100)
            }
            // storage I/O: readable for our own processes only; a denied
            // process is not retried. A process that used no CPU since the
            // last scan (it cannot have issued I/O) keeps its counters
            let idle = same && st.ticks == old!.cpu && !old!.ioDenied
            if idle {
                np.rd = old!.rd
                np.wr = old!.wr
                np.ioDenied = old!.ioDenied
                np.ioFd = old!.ioFd
                prev[pid]!.ioFd = -1
                if dt > 0 && np.rd != nil {
                    p.rd = 0
                    p.wr = 0
                }
            } else if !(same && old!.ioDenied) {
                let k = readIo(same ? pid : nil, &np.ioFd, &ioBuf) {
                    path("/io")
                    return openat(procFd, pathBuf, O_RDONLY | O_CLOEXEC)
                }
                if k >= 0 {
                    if let io = parseProcIo(ioBuf[0..<k]) {
                        np.rd = io.0
                        np.wr = io.1
                        if same && dt > 0, let r0 = old!.rd, let w0 = old!.wr {
                            p.rd = Double(io.0 >= r0 ? io.0 - r0 : 0) / dt
                            p.wr = Double(io.1 >= w0 ? io.1 - w0 : 0) / dt
                        }
                    }
                } else {
                    np.ioDenied = true
                }
            } else {
                np.ioDenied = true
            }
            if let dup = next[pid] {
                if dup.statFd >= 0 {
                    close(dup.statFd)
                    openFds = max(openFds - 1, 0)
                }
                if dup.ioFd >= 0 {
                    close(dup.ioFd)
                    openFds = max(openFds - 1, 0)
                }
            }
            next[pid] = np
            list.append(p)
        }
        // energy estimate: package power split by each process's CPU time
        if let w = cpuW, totalDticks > 0 && dt > 0 {
            for i in list.indices {
                let pid = list[i].pid
                if let old = prev[pid], let cur = next[pid], old.start == cur.start {
                    let share = Double(cur.cpu >= old.cpu ? cur.cpu - old.cpu : 0) / Double(totalDticks)
                    list[i].watts = Float(share * w)
                }
            }
        }
    }

    /// /proc/<pid>/io through the fd kept for the same process (`oldPid`),
    /// else a fresh open (`openIo` opens "<pid>/io"). The fd
    /// is kept in `keep` (within the fd budget) only for a process seen
    /// before that used CPU, as Zig's readIo. A kept fd that fails is
    /// retried by a fresh open. Returns the byte count, -1 when unreadable.
    private func readIo(_ oldPid: Int32?, _ keep: inout Int32, _ buf: inout [UInt8],
                        _ openIo: () -> Int32) -> Int {
        if let pid = oldPid, let o = prev[pid], o.ioFd >= 0 {
            let fd = o.ioFd
            prev[pid]!.ioFd = -1
            let n = preadOnce(fd, &buf)
            if n >= 0 {
                keep = fd
                return n
            }
            close(fd)
            openFds = max(openFds - 1, 0)
        }
        let fd = openIo()
        if fd < 0 { return -1 }
        let n = preadOnce(fd, &buf)
        if n < 0 {
            close(fd)
            return -1
        }
        if oldPid != nil && openFds < fdBudget {
            keep = fd
            openFds += 1
        } else {
            close(fd)
        }
        return n
    }

    /// A file under /proc: `once` for files generated whole on each read
    /// (status), else read to EOF (cmdline comes from the process's memory).
    private func readAt(_ path: [CChar], _ buf: inout [UInt8], once: Bool) -> Int {
        let fd = openat(procFd, path, O_RDONLY | O_CLOEXEC)
        if fd < 0 { return -1 }
        defer { close(fd) }
        return once ? preadOnce(fd, &buf) : preadCount(fd, &buf)
    }
    #endif

    #if os(macOS)
    private func scanMac(_ dt: Double) {
        guard let fns = fns else { return }
        let n = listAllPids({ fns.listAllPids($0, $1) }, &pids)
        for pid in pids.prefix(n) {
            if pid <= 0 { continue }
            var energyOk = true
            var r = ri.withUnsafeMutableBytes { fns.rusage(pid, 6, $0.baseAddress) }
            if r != 0 {
                energyOk = false
                // macOS before 14 has no v6: v4 lacks ri_energy_nj. Once v6
                // worked, a failure means no access: skip the second call.
                if v6Ok {
                    unreadable += 1
                    continue
                }
                r = ri.withUnsafeMutableBytes { fns.rusage(pid, 4, $0.baseAddress) }
                if r != 0 {
                    unreadable += 1
                    continue
                }
            }
            if energyOk { v6Ok = true }
            // f[k] is ri[2 + k] (the UUID takes two words)
            func f(_ k: Int) -> UInt64 { ri[2 + k] }
            let (sum, o) = f(0).addingReportingOverflow(f(1))
            let cpuNs = (o ? UInt64.max : sum).multipliedFullWidth(by: tbNum)
            let cpuNsV = tbDen > 0 ? (cpuNs.high >= tbDen ? UInt64.max : tbDen.dividingFullWidth((cpuNs.high, cpuNs.low)).quotient) : 0
            let energy: UInt64? = energyOk && f(40) > 0 ? f(40) : (f(31) > 0 ? f(31) : nil)
            var p = Proc(pid: pid)
            p.mem = f(7)
            let np = ProcPrev(start: f(8), cpu: cpuNsV, rd: f(16), wr: f(17), energy: energy)
            if let old = prev[pid], old.start == np.start, dt > 0 {
                p.cpu = Float(Double(cpuNsV >= old.cpu ? cpuNsV - old.cpu : 0) / 1e9 / dt * 100)
                let r0 = old.rd ?? 0, w0 = old.wr ?? 0
                p.rd = Double(np.rd! >= r0 ? np.rd! - r0 : 0) / dt
                p.wr = Double(np.wr! >= w0 ? np.wr! - w0 : 0) / dt
                if let e = energy, let e0 = old.energy {
                    p.watts = Float(Double(e >= e0 ? e - e0 : 0) / 1e9 / dt)
                }
            }
            next[pid] = np
            list.append(p)
        }
    }

    /// Per-process network bytes from one run of nettop (macOS). Its
    /// counters are per open socket, so a closed socket lowers a total:
    /// such deltas count as 0.
    private func sampleNet(_ nowNs: UInt64) {
        if !netOk { return }
        let dt = netLastNs > 0 ? Double(nowNs &- netLastNs) / 1e9 : 0
        netLastNs = nowNs
        guard let out = runCapture(["/usr/bin/nettop", "-P", "-L", "1", "-x", "-n", "-J", "bytes_in,bytes_out"], 1500) else { return }
        var cur: [Int32: (UInt64, UInt64)] = [:]
        netRates.removeAll(keepingCapacity: true)
        for line in out.split(separator: 10, omittingEmptySubsequences: false) {
            guard let e = parseNettopLine(line) else { continue }
            cur[e.pid] = (e.rx, e.tx)
            if dt > 0, let p = netPrev[e.pid] {
                netRates[e.pid] = (Double(e.rx >= p.0 ? e.rx - p.0 : 0) / dt, Double(e.tx >= p.1 ? e.tx - p.1 : 0) / dt)
            }
        }
        netPrev = cur
    }
    #endif

    /// Keep network sampling on while a client sorts by network.
    func wantNet(_ nowNs: UInt64) {
        #if os(macOS)
        if !netOk { return }
        let was = nowNs < netUntilNs
        netUntilNs = nowNs + 10_000_000_000
        if !was {
            netLastNs = 0
            sampleNet(nowNs)
        }
        #endif
    }

    private func userName(_ uid: UInt32) -> [UInt8] {
        if let v = users[uid] { return v }
        var v: [UInt8]
        if let pw = getpwuid(uid), let nm = pw.pointee.pw_name {
            v = Array(utf8PrefixBytes(Array(String(cString: nm).utf8), 23))
        } else {
            v = Array("\(uid)".utf8)
        }
        users[uid] = v
        return v
    }

    /// Answer: header, then the top `n` rows for `key`.
    func write(_ out: inout [UInt8], key: ProcKey, n: Int, args withArgs: Bool) {
        out.append(contentsOf: "sort=\(procKeyName(key))\nkeys=\(keysText)\nenergy=\(energyEst ? "est" : "measured")\nprocs=\(list.count + unreadable)\nunreadable=\(unreadable)\nwindow=\(zf(windowS, 2))\ninterval=\(periodNs / 1_000_000_000)\n\n".utf8)
        let top = procTopN(list, key, min(n, 500))
        for i in top {
            var p = list[i]
            var user: [UInt8] = []
            var args: [UInt8] = []
            #if os(Linux)
            var sb = [UInt8](repeating: 0, count: 2048)
            var pb = Array("\(p.pid)/status".utf8CString)
            var k = readAt(pb, &sb, once: true)
            if k >= 0, let uid = parseStatusUid(sb[0..<k]) { user = userName(uid) }
            if withArgs {
                pb = Array("\(p.pid)/cmdline".utf8CString)
                var cb = [UInt8](repeating: 0, count: 512)
                k = readAt(pb, &cb, once: false)
                if k >= 0 { args = procCmdline(cb[0..<k]) }
            }
            #elseif os(macOS)
            if let fns = fns {
                var nb = [UInt8](repeating: 0, count: 64)
                let k = Int(nb.withUnsafeMutableBytes { fns.name(p.pid, $0.baseAddress, 64) })
                if k > 0 { p.setName(nb[0..<min(k, 64)]) }
                var si = [UInt8](repeating: 0, count: 64)
                let r = si.withUnsafeMutableBytes { fns.pidinfo(p.pid, 13, 0, $0.baseAddress, 64) }
                if r == 64 {
                    // struct proc_bsdshortinfo: comm at 16 (16 bytes), uid at 36
                    let uid = UInt32(si[36]) | UInt32(si[37]) << 8 | UInt32(si[38]) << 16 | UInt32(si[39]) << 24
                    user = userName(uid)
                    if p.name.isEmpty {
                        let comm = si[16..<32]
                        p.setName(comm.prefix(while: { $0 != 0 }))
                    }
                }
            }
            if withArgs {
                // the argument area includes the environment: it can be far
                // over a page, and a short buffer fails the call
                if argsBuf.isEmpty { argsBuf = [UInt8](repeating: 0, count: 256 * 1024) }
                var len = argsBuf.count
                var mib: [Int32] = [CTL_KERN, KERN_PROCARGS2, p.pid]
                let r = argsBuf.withUnsafeMutableBytes { sysctl(&mib, 3, $0.baseAddress, &len, nil, 0) }
                if r == 0 { args = procArgs2(argsBuf[0..<min(len, argsBuf.count)]) }
            }
            #endif
            writeProcRow(&out, p, user, args)
        }
    }
}

/// pread the whole (small) file from offset 0 into `buf`; -1 on error.
/// One pread at offset 0 (EINTR retried): /proc stat, io and status are
/// generated whole on each read, so a buffer big enough gets all of it, and
/// a second read at the end would only make the kernel render it again.
/// Zig's sys.preadOnce.
func preadOnce(_ fd: Int32, _ buf: inout [UInt8]) -> Int {
    while true {
        let n = buf.withUnsafeMutableBytes { pread(fd, $0.baseAddress!, $0.count, 0) }
        if n < 0 {
            if errno == EINTR { continue }
            return -1
        }
        return n
    }
}

func preadCount(_ fd: Int32, _ buf: inout [UInt8]) -> Int {
    var got = 0
    while got < buf.count {
        let n = buf.withUnsafeMutableBytes { pread(fd, $0.baseAddress! + got, $0.count - got, off_t(got)) }
        if n < 0 {
            if errno == EINTR { continue }
            return -1
        }
        if n == 0 { break }
        got += n
    }
    return got
}

#if os(macOS)
/// Run a program (no shell) and collect its stdout, waiting at most `ms`.
func runCapture(_ argv: [String], _ ms: UInt64) -> [UInt8]? {
    var p: [Int32] = [0, 0]
    if pipe(&p) != 0 { return nil }
    var fa: posix_spawn_file_actions_t? = nil
    posix_spawn_file_actions_init(&fa)
    defer { posix_spawn_file_actions_destroy(&fa) }
    posix_spawn_file_actions_adddup2(&fa, p[1], 1)
    posix_spawn_file_actions_addopen(&fa, 0, "/dev/null", O_RDWR, 0)
    posix_spawn_file_actions_addopen(&fa, 2, "/dev/null", O_RDWR, 0)
    posix_spawn_file_actions_addclose(&fa, p[0])
    posix_spawn_file_actions_addclose(&fa, p[1])
    var cargs: [UnsafeMutablePointer<CChar>?] = argv.map { strdup($0) }
    cargs.append(nil)
    defer { for a in cargs { free(a) } }
    var envp: [UnsafeMutablePointer<CChar>?] = [nil]
    var pid: pid_t = 0
    let rc = posix_spawn(&pid, argv[0], &fa, nil, &cargs, &envp)
    close(p[1])
    defer { close(p[0]) }
    if rc != 0 { return nil }
    var out: [UInt8] = []
    let deadline = monoNs() + ms * 1_000_000
    var buf = [UInt8](repeating: 0, count: 8192)
    while true {
        let nowV = monoNs()
        if nowV >= deadline { break }
        var pfd = pollfd(fd: p[0], events: Int16(POLLIN), revents: 0)
        if poll(&pfd, 1, Int32((deadline - nowV) / 1_000_000 + 1)) <= 0 { break }
        let n = buf.withUnsafeMutableBytes { read(p[0], $0.baseAddress!, $0.count) }
        if n <= 0 { break }
        out.append(contentsOf: buf[0..<n])
        if out.count > 4 << 20 { break }
    }
    var st: Int32 = 0
    if waitpid(pid, &st, WNOHANG) == 0 {
        kill(pid, SIGKILL)
        waitpid(pid, &st, 0)
    }
    return out
}
#endif

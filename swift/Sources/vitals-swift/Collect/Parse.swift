// Parsers for /proc and /sys text (Linux; compiled everywhere so the fixture
// tests run on any host). They work on byte slices of a reused read buffer:
// no String is built per line, so a sample allocates almost nothing.

typealias Bytes = ArraySlice<UInt8>

@inline(__always) private func isDigit(_ c: UInt8) -> Bool { c >= 48 && c <= 57 }

/// Unsigned decimal; nil on anything else or overflow.
func parseU64(_ s: Bytes) -> UInt64? {
    if s.isEmpty { return nil }
    var v: UInt64 = 0
    for c in s {
        guard isDigit(c) else { return nil }
        let (m, o1) = v.multipliedReportingOverflow(by: 10)
        let (a, o2) = m.addingReportingOverflow(UInt64(c - 48))
        if o1 || o2 { return nil }
        v = a
    }
    return v
}

func parseU64(_ s: String) -> UInt64? { parseU64(Bytes(s.utf8)) }

/// Trim spaces, tabs and newlines.
func trimB(_ s: Bytes) -> Bytes {
    var lo = s.startIndex, hi = s.endIndex
    while lo < hi && (s[lo] == 32 || s[lo] == 10 || s[lo] == 9 || s[lo] == 13) { lo += 1 }
    while hi > lo && (s[hi - 1] == 32 || s[hi - 1] == 10 || s[hi - 1] == 9 || s[hi - 1] == 13) { hi -= 1 }
    return s[lo..<hi]
}

/// Signed decimal after trimming " \n\t".
func parseI64(_ s: Bytes) -> Int64? {
    let t = trimB(s)
    if t.first == UInt8(ascii: "-") {
        guard let u = parseU64(t.dropFirst()), u <= UInt64(Int64.max) + 1 else { return nil }
        return u == UInt64(Int64.max) + 1 ? Int64.min : -Int64(u)
    }
    if t.first == UInt8(ascii: "+") { return parseU64(t.dropFirst()).flatMap { $0 <= UInt64(Int64.max) ? Int64($0) : nil } }
    guard let u = parseU64(t), u <= UInt64(Int64.max) else { return nil }
    return Int64(u)
}

func parseF64(_ s: Bytes) -> Double? {
    if s.isEmpty || s.count > 64 { return nil }
    return Double(String(decoding: s, as: UTF8.self))
}

@inline(__always) func startsWith(_ s: Bytes, _ p: StaticString) -> Bool {
    let n = p.utf8CodeUnitCount
    if s.count < n { return false }
    return p.withUTF8Buffer { pb in
        var i = s.startIndex
        for c in pb {
            if s[i] != c { return false }
            i += 1
        }
        return true
    }
}

@inline(__always) func eq(_ s: Bytes, _ p: StaticString) -> Bool {
    s.count == p.utf8CodeUnitCount && startsWith(s, p)
}

func indexOf(_ s: Bytes, _ c: UInt8) -> Int? { s.firstIndex(of: c) }

/// Round to `digits` significant figures (rates rarely need more; it compresses).
func sig(_ v: Double, _ digits: Int) -> Double {
    if !(v > 0) { return 0 }
    let mag = log10(v).rounded(.down) + 1
    let p = pow(10.0, mag - Double(digits))
    if p <= 1 { return v.rounded() }
    return (v / p).rounded() * p
}

/// Call `body` for each '\n'-separated line (the last one may be empty).
@inline(__always) func forEachLine(_ text: Bytes, _ body: (Bytes) -> Void) {
    var start = text.startIndex
    var i = start
    let end = text.endIndex
    while i < end {
        if text[i] == 10 {
            body(text[start..<i])
            start = i + 1
        }
        i += 1
    }
    body(text[start..<end])
}

/// Space/tab separated fields of a line (no allocation).
struct Fields: IteratorProtocol, Sequence {
    let s: Bytes
    var i: Int
    init(_ s: Bytes) {
        self.s = s
        i = s.startIndex
    }
    mutating func next() -> Bytes? {
        let end = s.endIndex
        while i < end && (s[i] == 32 || s[i] == 9) { i += 1 }
        if i >= end { return nil }
        let st = i
        while i < end && s[i] != 32 && s[i] != 9 { i += 1 }
        return s[st..<i]
    }
}

// ---------------------------------------------------------------- /proc/stat

/// user nice system idle iowait irq softirq steal
let TICKS = 8

struct ProcStat {
    var total = [UInt64](repeating: 0, count: TICKS)
    var ncores = 0
    var procsRunning: UInt64 = 0
    var procsBlocked: UInt64 = 0
    var forks: UInt64 = 0
}

/// Parse /proc/stat; per-core ticks go into `cores` (8 per core, up to its size).
func parseStat(_ text: Bytes, _ cores: inout [UInt64]) -> ProcStat {
    var st = ProcStat()
    let maxCores = cores.count / TICKS
    forEachLine(text) { line in
        if startsWith(line, "cpu") {
            var f = Fields(line)
            guard let name = f.next() else { return }
            if name.count == 3 {
                for k in 0..<TICKS { st.total[k] = f.next().flatMap(parseU64) ?? 0 }
            } else if st.ncores < maxCores {
                let base = st.ncores * TICKS
                for k in 0..<TICKS { cores[base + k] = f.next().flatMap(parseU64) ?? 0 }
                st.ncores += 1
            }
        } else if startsWith(line, "procs_running ") {
            st.procsRunning = parseU64(line.dropFirst(14)) ?? 0
        } else if startsWith(line, "procs_blocked ") {
            st.procsBlocked = parseU64(line.dropFirst(14)) ?? 0
        } else if startsWith(line, "processes ") {
            st.forks = parseU64(line.dropFirst(10)) ?? 0
        }
    }
    return st
}

struct CpuSplit {
    var busy, usr, sys, iow, nice, steal: Double
}

/// Shares of the interval between two tick vectors (at offsets pa / ca).
func cpuSplit(_ prev: [UInt64], _ pa: Int, _ cur: [UInt64], _ ca: Int) -> CpuSplit? {
    var d = [Double](repeating: 0, count: TICKS)
    var total = 0.0
    for i in 0..<TICKS {
        let c = cur[ca + i], p = prev[pa + i]
        d[i] = c > p ? Double(c - p) : 0
        total += d[i]
    }
    if total <= 0 { return nil }
    let k = 100.0 / total
    return CpuSplit(busy: (total - d[3] - d[4]) * k, usr: d[0] * k, sys: (d[2] + d[5] + d[6]) * k,
                    iow: d[4] * k, nice: d[1] * k, steal: d[7] * k)
}

// ---------------------------------------------------------------- meminfo

/// Values in kB.
struct MemInfo {
    var total: UInt64 = 0, free: UInt64 = 0, available: UInt64 = 0, buffers: UInt64 = 0, cached: UInt64 = 0
    var sreclaimable: UInt64 = 0, swapTotal: UInt64 = 0, swapFree: UInt64 = 0
    var sunreclaim: UInt64 = 0, kernelStack: UInt64 = 0, pageTables: UInt64 = 0, percpu: UInt64 = 0

    /// Kernel memory that cannot be reclaimed (kB): the Linux "wired".
    var wired: UInt64 { sunreclaim &+ kernelStack &+ pageTables &+ percpu }
}

func parseMeminfo(_ text: Bytes) -> MemInfo {
    var m = MemInfo()
    forEachLine(text) { line in
        guard let colon = indexOf(line, UInt8(ascii: ":")) else { return }
        var f = Fields(line[(colon + 1)...])
        guard let v = f.next().flatMap(parseU64) else { return }
        let k = line[line.startIndex..<colon]
        if eq(k, "MemTotal") { m.total = v }
        else if eq(k, "MemFree") { m.free = v }
        else if eq(k, "MemAvailable") { m.available = v }
        else if eq(k, "Buffers") { m.buffers = v }
        else if eq(k, "Cached") { m.cached = v }
        else if eq(k, "SReclaimable") { m.sreclaimable = v }
        else if eq(k, "SwapTotal") { m.swapTotal = v }
        else if eq(k, "SwapFree") { m.swapFree = v }
        else if eq(k, "SUnreclaim") { m.sunreclaim = v }
        else if eq(k, "KernelStack") { m.kernelStack = v }
        else if eq(k, "PageTables") { m.pageTables = v }
        else if eq(k, "Percpu") { m.percpu = v }
    }
    return m
}

// ---------------------------------------------------------------- vmstat

struct VmStat {
    var pswpin: UInt64 = 0, pswpout: UInt64 = 0, pgmajfault: UInt64 = 0
}

func parseVmstat(_ text: Bytes) -> VmStat {
    var v = VmStat()
    forEachLine(text) { line in
        var f = Fields(line)
        guard let k = f.next(), let n = f.next().flatMap(parseU64) else { return }
        if eq(k, "pswpin") { v.pswpin = n }
        else if eq(k, "pswpout") { v.pswpout = n }
        else if eq(k, "pgmajfault") { v.pgmajfault = n }
    }
    return v
}

// ---------------------------------------------------------------- pressure

struct Pressure {
    var someUs: UInt64? = nil
    var fullUs: UInt64? = nil
    var someAvg10: Double? = nil
}

/// /proc/pressure/* or a cgroup's *.pressure.
func parsePressure(_ text: Bytes) -> Pressure {
    var p = Pressure()
    forEachLine(text) { line in
        var f = Fields(line)
        guard let kind = f.next() else { return }
        var total: UInt64? = nil
        var avg10: Double? = nil
        while let kv = f.next() {
            if startsWith(kv, "total=") { total = parseU64(kv.dropFirst(6)) }
            if startsWith(kv, "avg10=") { avg10 = parseF64(kv.dropFirst(6)) }
        }
        if eq(kind, "some") {
            p.someUs = total
            p.someAvg10 = avg10
        } else if eq(kind, "full") {
            p.fullUs = total
        }
    }
    return p
}

// ---------------------------------------------------------------- diskstats / net

struct DiskLine {
    var name: Bytes
    var rdSectors: UInt64
    var wrSectors: UInt64
    var ioMs: UInt64
}

func forEachDisk(_ text: Bytes, _ body: (DiskLine) -> Void) {
    forEachLine(text) { line in
        var f = Fields(line)
        var cols: [Bytes] = []
        cols.reserveCapacity(14)
        while cols.count < 14, let c = f.next() { cols.append(c) }
        if cols.count < 14 { return }
        body(DiskLine(name: cols[2], rdSectors: parseU64(cols[5]) ?? 0, wrSectors: parseU64(cols[9]) ?? 0, ioMs: parseU64(cols[12]) ?? 0))
    }
}

struct NetLine {
    var name: Bytes
    var rx: UInt64
    var tx: UInt64
}

func forEachNet(_ text: Bytes, _ body: (NetLine) -> Void) {
    forEachLine(text) { line in
        guard let colon = indexOf(line, UInt8(ascii: ":")) else { return }
        let name = trimB(line[line.startIndex..<colon])
        var f = Fields(line[(colon + 1)...])
        var cols = [UInt64](repeating: 0, count: 9)
        for k in 0..<9 {
            guard let c = f.next() else { return }
            cols[k] = parseU64(c) ?? 0
        }
        body(NetLine(name: name, rx: cols[0], tx: cols[8]))
    }
}

// ---------------------------------------------------------------- zfs / zram / misc

struct ArcStats {
    var size: UInt64 = 0, hits: UInt64 = 0, misses: UInt64 = 0
}

func parseArcstats(_ text: Bytes) -> ArcStats {
    var a = ArcStats()
    forEachLine(text) { line in
        var f = Fields(line)
        guard let k = f.next(), f.next() != nil, let vs = f.next(), let v = parseU64(vs) else { return }
        if eq(k, "size") { a.size = v }
        else if eq(k, "hits") { a.hits = v }
        else if eq(k, "misses") { a.misses = v }
    }
    return a
}

/// zram mm_stat: (orig_data_size, compr_data_size, mem_used_total) bytes.
func parseMmStat(_ text: Bytes) -> [UInt64]? {
    var f = Fields(text)
    var out = [UInt64](repeating: 0, count: 3)
    for k in 0..<3 {
        guard let c = f.next(), let v = parseU64(trimB(c)) else { return nil }
        out[k] = v
    }
    return out
}

/// 1, 5 and 15-minute load averages from /proc/loadavg.
func parseLoad(_ text: Bytes) -> [Double]? {
    var f = Fields(text)
    var out = [Double](repeating: 0, count: 3)
    for k in 0..<3 {
        guard let c = f.next(), let v = parseF64(c) else { return nil }
        out[k] = v
    }
    return out
}

/// "btime N" from /proc/stat: boot time in Unix seconds.
func parseBtime(_ text: Bytes) -> Int64? {
    var out: Int64? = nil
    forEachLine(text) { line in
        if out == nil && startsWith(line, "btime ") { out = parseI64(line.dropFirst(6)) }
    }
    return out
}

/// Average "cpu MHz" over the processors listed in /proc/cpuinfo.
func parseCpuinfoMhz(_ text: Bytes) -> Double? {
    var sum = 0.0
    var n = 0
    forEachLine(text) { line in
        guard startsWith(line, "cpu MHz"), let colon = indexOf(line, UInt8(ascii: ":")) else { return }
        if let v = parseF64(trimB(line[(colon + 1)...])) {
            sum += v
            n += 1
        }
    }
    return n > 0 ? sum / Double(n) : nil
}

/// coretemp label "Core 7" -> 7.
func coreLabel(_ label: String) -> UInt32? {
    let t = trimB(Bytes(label.utf8))
    guard startsWith(t, "Core "), let v = parseU64(t.dropFirst(5)), v <= UInt64(UInt32.max) else { return nil }
    return UInt32(v)
}

/// APU power split from an amdgpu gpu_metrics v2.x table (watts).
struct ApuSplit {
    var socket: Double?
    var cpu: Double
    var soc: Double
    var gfx: Double?
}

func parseGpuMetricsV2(_ b: Bytes) -> ApuSplit? {
    if b.count < 64 { return nil }
    let o = b.startIndex
    if b[o + 2] != 2 { return nil }
    func rd(_ off: Int) -> UInt16 { UInt16(b[o + off]) | UInt16(b[o + off + 1]) << 8 }
    let sock = rd(40), cpu = rd(42), soc = rd(44), gfx = rd(46)
    if cpu == 0xFFFF || soc == 0xFFFF { return nil }
    let socket: Double? = (sock > 0 && sock < 1000) ? Double(sock) : nil
    let cpuW = Double(cpu) / 1000, socW = Double(soc) / 1000
    if let s = socket, cpuW > s * 1.5 + 5 { return nil }
    return ApuSplit(socket: socket, cpu: cpuW, soc: socW, gfx: gfx == 0xFFFF ? nil : Double(gfx) / 1000)
}

/// cgroup cpu.stat: usage/user/system usec.
struct CpuStat {
    var usageUs: UInt64 = 0, userUs: UInt64 = 0, systemUs: UInt64 = 0
}

func parseCpuStat(_ text: Bytes) -> CpuStat {
    var c = CpuStat()
    forEachLine(text) { line in
        var f = Fields(line)
        guard let k = f.next(), let v = f.next().flatMap(parseU64) else { return }
        if eq(k, "usage_usec") { c.usageUs = v }
        else if eq(k, "user_usec") { c.userUs = v }
        else if eq(k, "system_usec") { c.systemUs = v }
    }
    return c
}

/// cgroup io.stat summed over devices: rbytes, wbytes (saturating: Zig's
/// `+=` here can overflow on a hostile or corrupt file).
func parseIoStat(_ text: Bytes) -> [UInt64] {
    var out: [UInt64] = [0, 0]
    forEachLine(text) { line in
        var f = Fields(line)
        _ = f.next()
        while let kv = f.next() {
            if startsWith(kv, "rbytes=") {
                let (s, o) = out[0].addingReportingOverflow(parseU64(kv.dropFirst(7)) ?? 0)
                out[0] = o ? UInt64.max : s
            }
            if startsWith(kv, "wbytes=") {
                let (s, o) = out[1].addingReportingOverflow(parseU64(kv.dropFirst(7)) ?? 0)
                out[1] = o ? UInt64.max : s
            }
        }
    }
    return out
}

/// The unified (v2) cgroup path from /proc/PID/cgroup ("0::/path").
func cgroupV2Path(_ text: Bytes) -> Bytes? {
    var out: Bytes? = nil
    forEachLine(text) { line in
        if out == nil && startsWith(line, "0::") { out = line.dropFirst(3) }
    }
    return out
}

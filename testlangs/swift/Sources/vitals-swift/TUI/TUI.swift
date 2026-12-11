// The TUI. Two looks: the btop-style view (the default; see Btop.swift) and
// the classic view (one column on a narrow terminal, two on a wide one,
// graphs that grow with the space). Both have history zoom and scrollback
// from the daemon's rollups, a jobs view, host switching with a per-host
// cache, a fleet view of every host and a power/cost line. Falls back to
// sampling locally when no daemon runs on the local socket, and reconnects
// by itself when the daemon connection drops.

/// TUI options from the command line.
struct TUIOptions {
    var dumpSpec: String? = nil
    var dumpAnsi = false
    var dumpZoom: UInt8 = 0
    var dumpJobs = false
    var style: String? = nil
    var privacy: UInt8 = 0
    var fleet = false
    var noMouse = false
    var dumpKeys: String? = nil
    var dumpScroll = 0
}

/// "WxH" for --dump: nil when malformed or over 900x1000 (a row must fit
/// the Zig build's line buffer); "0x0" is an empty frame.
func parseDumpSize(_ spec: String) -> (Int, Int)? {
    let b = Array(spec.utf8)
    guard let x = b.firstIndex(of: UInt8(ascii: "x")) else { return nil }
    func num(_ s: ArraySlice<UInt8>) -> Int? {
        if s.isEmpty || s.count > 18 { return nil }
        var v = 0
        for c in s {
            guard c >= 48 && c <= 57 else { return nil }
            v = v * 10 + Int(c - 48)
        }
        return v
    }
    guard let w = num(b[..<x]), let h = num(b[(x + 1)...]) else { return nil }
    if w > 900 || h > 1000 { return nil }
    return (w, h)
}

let HIST = 600
let ZMAX = 2048
let TMAX_GPUS = 4
let MAX_CACHED = 10
let BLOCKS: [Unicode.Scalar] = [" ", "▁", "▂", "▃", "▄", "▅", "▆", "▇", "█"]

/// Screenshot privacy (p cycles, --privacy N): 0 off; 1 hides host names
/// and IP addresses; 2 also hides hardware and OS identity.
var gPrivacy: UInt8 = 0

/// The tailnet interface's traffic label: "vpn" at privacy 2, which hides
/// interface names (and so the VPN product).
func vpnLabel() -> String { gPrivacy >= 2 ? "vpn" : "tailscale" }

/// `real`, or "prefix N" when privacy is at least `level`.
func masked(_ level: UInt8, _ prefix: String, _ n: Int, _ real: String) -> String {
    gPrivacy < level ? real : "\(prefix)\(n)"
}

// ---------------------------------------------------------------- formatting

func pctColor(_ p: Double?) -> Style {
    guard let v = p else { return .dim_ }
    if v >= 85 { return .fg(.red) }
    if v >= 60 { return .fg(.yellow) }
    return .fg(.green)
}

/// Compact binary size: 7.1G, 512M, 660B.
func human(_ n0: Double, _ suffix: String) -> String {
    let units = ["B", "K", "M", "G", "T"]
    var n = n0
    for (i, u) in units.enumerated() {
        if n.magnitude < 1000 || i == units.count - 1 {
            if i == 0 { return "\(zf(n, 0))B\(suffix)" }
            if n.magnitude < 100 { return "\(zf(n, 1))\(u)\(suffix)" }
            return "\(zf(n, 0))\(u)\(suffix)"
        }
        n /= 1024
    }
    return ""
}

func wattsStr(_ w: Double) -> String { w < 10 ? "\(zf(w, 1))W" : "\(zf(w, 0))W" }

@inline(__always) func ulen(_ s: String) -> Int { s.unicodeScalars.count }

/// The first `n` codepoints of `s` (labels cut to a column width).
func cut(_ s: String, _ n: Int) -> String {
    if n <= 0 { return "" }
    // a scalar is at least one UTF-8 byte; otherwise walk only the first n
    // scalars (process command lines are long: no count of all of them)
    if s.utf8.count <= n { return s }
    let u = s.unicodeScalars
    var i = u.startIndex
    var k = 0
    while k < n && i != u.endIndex {
        u.formIndex(after: &i)
        k += 1
    }
    if i == u.endIndex { return s }
    return String(u[..<i])
}

/// At most `max` UTF-8 bytes of `s`, ending on a character boundary (Zig's
/// sys.utf8Prefix, for text copied into a fixed buffer there).
func utf8Cut(_ s: String, _ max: Int) -> String {
    let b = Array(s.utf8)
    if b.count <= max { return s }
    return String(decoding: utf8PrefixBytes(b, max), as: UTF8.self)
}

/// `s` as Zig's sys.fmtCut formats it into a buffer of `max` bytes: text
/// that does not fit is cut rather than dropped, to the longest prefix that
/// ends on a character boundary and leaves room for "…" (3 bytes), then "…".
/// Under 3 bytes only the cut prefix is kept.
func fmtCut(_ s: String, _ max: Int) -> String {
    let b = Array(s.utf8)
    if b.count <= max { return s }
    if max < 3 { return String(decoding: utf8PrefixBytes(b, Swift.max(max - 1, 0)), as: UTF8.self) }
    return String(decoding: utf8PrefixBytes(b, max - 3), as: UTF8.self) + "\u{2026}"
}

/// Bytes kept of a status line message: a longer one keeps its first
/// statusMax - 3 bytes (cut on a character boundary) and "…" (as the Zig
/// TUI's 512-byte status buffer).
let statusMax = 512

/// Zig `{d:N.P}`: right-aligned in N columns.
@inline(__always) func zfw(_ v: Double, _ w: Int, _ p: Int) -> String { lpad(zf(v, p), w) }

/// Clamp to a sane Int range and convert.
@inline(__always) func clampInt(_ v: Double, _ lo: Int, _ hi: Int) -> Int {
    if v.isNaN { return lo }
    return Int(Swift.min(Swift.max(v, Double(lo)), Double(hi)))
}

// ---------------------------------------------------------------- history

/// Ring of the last HIST live values (NaN = missing).
struct Hist: Src {
    var v = [Float](repeating: .nan, count: HIST)
    var head = 0
    var len = 0

    mutating func push(_ x: Double?) {
        v[head] = x.map { Float($0) } ?? .nan
        head = (head + 1) % HIST
        len = Swift.min(len + 1, HIST)
    }

    mutating func clear() {
        len = 0
        head = 0
    }

    func at(_ n: Int, _ i: Int) -> Float? {
        if n > len {
            let pad = n - len
            return i < pad ? nil : at(len, i - pad)
        }
        let x = v[(head + HIST - n + i) % HIST]
        return x.isNaN ? nil : x
    }

    func max(_ n: Int) -> Float {
        let k = Swift.min(n, len)
        var m: Float = 0
        for i in 0..<Swift.max(0, k) { if let x = at(k, i) { m = Swift.max(m, x) } }
        return m
    }
}

/// The first `n` zoom buckets, right-aligned in the graph.
struct ZSrc: Src {
    let a: [Float]
    let n: Int

    func at(_ nn: Int, _ i: Int) -> Float? {
        if nn > n { return i < nn - n ? nil : at(n, i - (nn - n)) }
        let x = a[n - nn + i]
        return x.isNaN ? nil : x
    }

    func max(_ nn: Int) -> Float {
        let k = Swift.min(nn, n)
        var m: Float = 0
        for i in (n - k)..<n where !a[i].isNaN { m = Swift.max(m, a[i]) }
        return m
    }
}

func lastZ(_ v: [Float], _ n: Int) -> Double? {
    var i = n - 1
    while i >= 0 {
        if !v[i].isNaN { return Double(v[i]) }
        i -= 1
    }
    return nil
}

typealias Look = (String) -> Double?

/// Per-series history for the btop view: a live ring and zoom buckets for
/// each wanted directory name.
struct Tracks {
    var names: [String] = []
    var hist: [Hist] = []
    var z: [[Float]] = []
    var map: [String: Int] = [:]

    mutating func clear() {
        names = []
        hist = []
        z = []
        map = [:]
    }

    static func wanted(_ name: String) -> Bool {
        let b = Array(name.utf8)
        func digit(_ c: UInt8) -> Bool { c >= 48 && c <= 57 }
        if name.hasPrefix("c.") && b.count > 2 && digit(b[2]) { return true }
        if name.hasPrefix("d.") && name.hasSuffix(".u") { return true }
        if name.hasPrefix("t.c.") || name == "t.cpu" { return true }
        if b.count > 2 && (b[0] == UInt8(ascii: "g") || b[0] == UInt8(ascii: "m")) && digit(b[1]) && name.hasSuffix(".t") { return true }
        if b.count > 2 && (b[0] == UInt8(ascii: "g") || b[0] == UInt8(ascii: "a") || b[0] == UInt8(ascii: "m")) && digit(b[1])
            && (name.hasSuffix(".mem") || name.hasSuffix(".vram") || name.hasSuffix(".gtt")) { return true }
        switch name {
        case "mem.used", "mem.avail", "mem.cache", "mem.free", "mem.app", "mem.wired", "mem.comp", "zram.mem", "swap.used": return true
        default: return false
        }
    }

    mutating func sync(_ list: [String]) {
        for name in list where Tracks.wanted(name) && map[name] == nil {
            map[name] = names.count
            names.append(name)
            hist.append(Hist())
            z.append([])
        }
    }

    mutating func push(_ look: Look) {
        for i in names.indices { hist[i].push(look(names[i])) }
    }

    func find(_ name: String) -> Int? { map[name] }
}

// ---------------------------------------------------------------- data model

/// The current series directory with the latest value of each.
struct Dir {
    var names: [String] = []
    var scales: [UInt32] = []
    var vals: [Int64] = []
    var map: [String: Int] = [:]

    mutating func setAll(_ list: [(String, UInt32)]) {
        names = []
        scales = []
        map = [:]
        names.reserveCapacity(list.count)
        for (i, (n, s)) in list.enumerated() {
            names.append(n)
            scales.append(Swift.max(s, 1))
            if map[n] == nil { map[n] = i }
        }
        vals = [Int64](repeating: MISSING, count: names.count)
    }

    mutating func clear() { setAll([]) }

    /// Apply a 'D' frame: u32 generation, u16 count, (str16 name, u32 scale)*.
    /// The same directory again keeps the values.
    mutating func onDirectory(_ p: [UInt8]) throws {
        var r = Reader(p)
        _ = try r.u32le()
        let n = Int(try r.u16le())
        var list: [(String, UInt32)] = []
        list.reserveCapacity(n)
        for _ in 0..<n {
            // a frame cut short keeps the entries before the cut (as Zig)
            guard let name = try? r.str16(), let sc = try? r.u32le() else {
                setAll(list)
                throw VError.corrupt
            }
            list.append((name, sc))
        }
        var same = n > 0 && list.count == names.count
        if same {
            for (i, (a, sa)) in list.enumerated() where a != names[i] || Swift.max(sa, 1) != scales[i] {
                same = false
                break
            }
        }
        if !same { setAll(list) }
    }

    /// Apply an 'L' frame: i64 time, u16 count, i32 values. Returns the time.
    mutating func onLive(_ p: [UInt8]) throws -> Int64 {
        var r = Reader(p)
        let t = try r.i64le()
        let n = Int(try r.u16le())
        for i in 0..<n {
            let v = try r.i32le()
            if i < vals.count { vals[i] = v == NONE32 ? MISSING : Int64(v) }
        }
        return t
    }

    func get(_ name: String) -> Double? {
        guard let i = map[name] else { return nil }
        let v = vals[i]
        return v == MISSING ? nil : Double(v) / Double(scales[i])
    }

    func has(_ name: String) -> Bool { map[name] != nil }
}

/// Info text (key=value lines) from the daemon or the local collector.
struct Info {
    var kv: [(String, String)] = []

    mutating func set(_ text: [UInt8]) {
        let s = String(decoding: text.prefix(8192), as: UTF8.self)
        kv = []
        for raw in s.split(separator: "\n", omittingEmptySubsequences: false) {
            var line = raw
            if line.hasSuffix("\r") { line = line.dropLast() }
            guard let eq = line.firstIndex(of: "=") else { continue }
            kv.append((String(line[..<eq]), String(line[line.index(after: eq)...])))
        }
    }

    mutating func setText(_ s: String) { set(Array(s.utf8)) }

    /// Value of `{prefix}{key}`.
    func get2(_ prefix: String, _ key: String) -> String? {
        let k = prefix + key
        for (a, v) in kv where a == k { return v }
        return nil
    }

    func get(_ key: String) -> String? { get2("", key) }

    func num(_ key: String) -> Double? {
        guard let s = get(key) else { return nil }
        let t = trimWS(s)
        guard !t.isEmpty, !t.hasPrefix("0x"), !t.hasPrefix("0X"), let v = Double(t), v.isFinite else { return nil }
        return v
    }

    var isLinux: Bool { self.get("os") == "linux" }
}

/// Values used by panels and graphs, from any name lookup.
struct Derived {
    var cpu: Double? = nil
    var gpu = [Double?](repeating: nil, count: TMAX_GPUS)
    var watts: Double? = nil
    var ram: Double? = nil
    var rx: Double? = nil
    var tx: Double? = nil
}

struct PowerPart {
    var label: String
    var w: Double?
    var limit: Double?
}

struct Power {
    var total: Double? = nil
    var label = ""
    var parts: [PowerPart] = []
    var note = ""
    mutating func add(_ l: String, _ w: Double?, _ limit: Double?) { parts.append(PowerPart(label: l, w: w, limit: limit)) }
}

enum GpuKind { case nvidia, amd, apple }

struct Gpu {
    var prefix: String
    var kind: GpuKind
    var name: String
}

/// GPUs from the info `gpu.PREFIX=name` lines (at most TMAX_GPUS).
func gpusOf(_ info: Info) -> [Gpu] {
    var out: [Gpu] = []
    for (k, v) in info.kv where k.hasPrefix("gpu.") {
        let pre = String(k.dropFirst(4))
        guard let c = pre.utf8.first else { continue }
        let kind: GpuKind = c == UInt8(ascii: "g") ? .nvidia : c == UInt8(ascii: "a") ? .amd : .apple
        out.append(Gpu(prefix: pre, kind: kind, name: v))
        if out.count == TMAX_GPUS { break }
    }
    return out
}

/// Power breakdown from a host's info and a value lookup.
func powerOf(_ info: Info, _ look: Look) -> Power {
    var p = Power()
    if let sysw = look("p.sys") {
        p.add("CPU", look("p.cpu"), nil)
        p.add("GPU", look("p.gpu"), nil)
        if let a = look("p.ane"), a > 0.05 { p.add("ANE", a, nil) }
        if let a = look("p.dram") { p.add("DRAM", a, nil) }
        if let a = look("p.display"), a > 0.05 { p.add("Display", a, nil) }
        var known = 0.0
        for x in p.parts { if let w = x.w { known += w } }
        if sysw - known > 0.05 { p.add("Other", sysw - known, nil) }
        p.total = sysw
        p.label = "whole Mac"
        return p
    }
    if let apu = look("p.apu") {
        p.add("CPU", look("p.apu.cpu"), nil)
        if let g = look("p.apu.gfx") {
            p.add("GPU", g, nil)
            p.add("SoC", look("p.apu.soc"), nil)
        } else {
            p.add("GPU+SoC", look("p.apu.soc"), nil)
        }
        p.total = apu
        p.label = "chip"
        return p
    }
    if let cpuw = look("p.cpu") {
        p.add("CPU", cpuw, nil)
        p.add("GPU", look("p.gpu"), nil)
        p.total = cpuw + (look("p.gpu") ?? 0) + (look("p.ane") ?? 0)
        p.label = "chip"
        return p
    }
    let pkg = look("p.pkg")
    p.add("CPU", pkg, nil)
    var gsum = 0.0, ng = 0
    for g in gpusOf(info) {
        let w = look("\(g.prefix).pw")
        p.add("GPU", w, look("\(g.prefix).pl"))
        if let x = w {
            gsum += x
            ng += 1
        }
    }
    switch (pkg, ng > 0) {
    case let (x?, true):
        p.total = x + gsum
        p.label = "CPU+GPU"
    case (nil, true):
        p.total = gsum
        p.label = "GPU only"
        p.note = info.get("note.rapl") ?? "CPU power: RAPL is root-only (install vitals-rapl)"
    case let (x?, false):
        p.total = x
        p.label = "CPU"
    default:
        break
    }
    return p
}

enum ZMode: Int {
    case live = 0, h1, d1, w1, mo1
    var span: Int64 { ([0, 3600, 86400, 7 * 86400, 30 * 86400] as [Int64])[rawValue] }
    var name: String { ["live", "1h", "1d", "1w", "1mo"][rawValue] }
    func step(_ d: Int) -> ZMode { ZMode(rawValue: Swift.min(Swift.max(rawValue + d, 0), 4))! }
}

enum ViewStyle { case classic, btop }

/// Bucketed history for a zoomed view (NaN = no data).
final class Zoom {
    var n = 0
    var cpu = [Float](repeating: .nan, count: ZMAX)
    var gpu = [[Float]](repeating: [Float](repeating: .nan, count: ZMAX), count: TMAX_GPUS)
    var watts = [Float](repeating: .nan, count: ZMAX)
    var ram = [Float](repeating: .nan, count: ZMAX)
    var rx = [Float](repeating: .nan, count: ZMAX)
    var tx = [Float](repeating: .nan, count: ZMAX)
    var kwh = 0.0
    var start: Int64 = 0
    var end: Int64 = 0
    var tier = ""
}

struct LocalSampler {
    let reg: Registry
    let col: Collector
    let sample: Sample
    let procs: ProcScanner
    /// CPU package power since the last process scan (energy split)
    var procsW = PowerMean()
}

/// What a cached layout depends on; any change re-plans from scratch.
struct LayoutKey: Equatable {
    var w = 0, h = 0, host = 0, np = 0, ng = 0, style = 0
}

/// Sticky panel layout (classic view).
struct Layout {
    var valid = false
    var key = LayoutKey()
    var gh = 0
    var side = [UInt8](repeating: 0, count: 16)

    mutating func plan(_ key: LayoutKey, _ rows: Int, _ ncol: Int, _ measure: (Int, inout [Int]) -> Int, _ heights: inout [Int]) -> Int {
        if valid && self.key == key {
            var gh = self.gh
            while true {
                let np = measure(gh, &heights)
                if np != key.np { break }
                if body(Array(heights[0..<np]), ncol) + 2 <= rows {
                    self.gh = gh
                    return np
                }
                if gh == 0 { break }
                gh -= 1
            }
        }
        var gh = Swift.min(Swift.max(rows / 3, 8), 30)
        var np = 0
        while true {
            np = measure(gh, &heights)
            let hs = Array(heights[0..<np])
            let b = ncol == 1 ? hs.reduce(0, +) : twoColHeight(hs)
            if b + 2 <= rows || gh == 0 { break }
            gh -= 1
        }
        var hl = 0, hr = 0
        for i in 0..<np {
            if ncol == 1 || hl <= hr {
                side[i] = 0
                hl += heights[i]
            } else {
                side[i] = 1
                hr += heights[i]
            }
        }
        self.gh = gh
        self.key = key
        valid = true
        return np
    }

    func body(_ h: [Int], _ ncol: Int) -> Int {
        var t = [0, 0]
        for (i, x) in h.enumerated() { t[ncol == 1 ? 0 : Int(side[i])] += x }
        return Swift.max(t[0], t[1])
    }
}

func twoColHeight(_ h: [Int]) -> Int {
    var hl = 0, hr = 0
    for x in h {
        if hl <= hr { hl += x } else { hr += x }
    }
    return Swift.max(hl, hr)
}

/// State of a host switched away from, restored on return within the TTL.
struct HostCache {
    var saved: Int64
    var lastT: Int64
    var intervalS: UInt32
    var dir: Dir
    var info: Info
    var tracks: Tracks
    var hCpu: Hist
    var hGpu: [Hist]
    var hWatts: Hist
    var hRam: Hist
    var hRx: Hist
    var hTx: Hist
    var jobs: [UInt8]
}

// ---------------------------------------------------------------- state

final class TState {
    let cfg: Config
    var dir = Dir()
    var info = Info()
    var local: LocalSampler? = nil
    var conn: Conn? = nil
    var hosts: [Host] = []
    var hostI = 0
    var hCpu = Hist()
    var hGpu = [Hist](repeating: Hist(), count: TMAX_GPUS)
    var hWatts = Hist()
    var hRam = Hist()
    var hRx = Hist()
    var hTx = Hist()
    var tracks = Tracks()
    var mode = ZMode.live
    var offset: Int64 = 0
    let z = Zoom()
    var zDirty = true
    var zLastNs: UInt64 = 0
    var lastT: Int64 = 0
    /// The status line: cut with "…" past statusMax bytes (fmtCut).
    var status = "" {
        didSet { if status.utf8.count > statusMax { status = fmtCut(status, statusMax) } }
    }
    var showJobs = false
    let jobs = JobsView()
    var intervalS: UInt32 = 1
    var quit = false
    var style: ViewStyle
    var memSplit: Bool
    var netSync = false
    var narrow = false
    var layout = Layout()
    var cache = [HostCache?](repeating: nil, count: MAX_CACHED)
    var loaded: Int? = nil
    var cacheTtl: Int64
    var haveData = false
    var cachedAt: Int64 = 0
    var connecting = false
    var connectNs: UInt64 = 0
    var reconnectAtNs: UInt64 = 0
    var backoffMs: UInt64 = 0
    var lastFrameNs: UInt64 = 0
    var tty = false
    var slowPainted = false
    var pendLive: [UInt8] = []
    var fleet: Fleet? = nil
    var showFleet = false
    var wantConnect = false
    /// Draw and flush now (set by the interactive app).
    var paintNow: (() -> Void)? = nil
    /// an escape sequence cut at the end of a read, and when a lone ESC was
    /// held back
    var keyPend: [UInt8] = []
    var keyPendNs: UInt64 = 0
    /// The status line says "reconnected; waiting for data" until a live
    /// frame arrives.
    var awaitLive = false
    /// process and sensors boxes (btop view): answers and key state
    let pv = PanelState()
    /// `o`: the process/sensors boxes off where they are on by default
    /// (wide, narrow, strip) and on where they are off (medium)
    var panelsFlip = false
    /// clickable areas of the last frame
    var hits = Hits()
    /// host view page taller than the window (narrow btop layouts that
    /// would drop or squeeze boxes): first row shown, the largest first row
    /// (0: the page fits), rows shown
    var vscroll = 0
    var vmax = 0
    var vpage = 0
    /// the tall page is drawn here, then its visible rows are copied
    let vscr = Screen()
    /// the process box has rows on screen this frame
    var procsOnScreen = false
    /// a left-button press: a click on release if it did not move, a drag
    /// (touch scrolling) if it did
    struct Press {
        var x: Int, y: Int, lastY: Int
        var moved: Bool
        var acc: Int
        var target: Act?
    }
    var press: Press? = nil
    /// the screen size of the last frame (panelsAvail)
    var scrW = 0, scrH = 0

    init(_ cfg: Config) {
        self.cfg = cfg
        style = cfg.style == "classic" ? .classic : .btop
        memSplit = cfg.memGraphs == "split"
        cacheTtl = cfg.cacheTtl
    }

    // ------------------------------------------------------------ host cache

    func saveHost() {
        guard let i = loaded else { return }
        loaded = nil
        if i >= MAX_CACHED || dir.names.isEmpty { return }
        cache[i] = HostCache(saved: now(), lastT: lastT, intervalS: intervalS, dir: dir, info: info, tracks: tracks,
                             hCpu: hCpu, hGpu: hGpu, hWatts: hWatts, hRam: hRam, hRx: hRx, hTx: hTx, jobs: jobs.raw)
        dir = Dir()
        tracks = Tracks()
        jobs.raw = []
    }

    func restoreHost(_ i: Int) -> Int64? {
        guard i < cache.count, let hc = cache[i] else { return nil }
        cache[i] = nil
        if now() - hc.saved > cacheTtl { return nil }
        dir = hc.dir
        tracks = hc.tracks
        info = hc.info
        lastT = hc.lastT
        intervalS = hc.intervalS
        hCpu = hc.hCpu
        hGpu = hc.hGpu
        hWatts = hc.hWatts
        hRam = hc.hRam
        hRx = hc.hRx
        hTx = hc.hTx
        if !hc.jobs.isEmpty { jobs.restore(hc.jobs, hc.saved) }
        return hc.saved
    }

    /// Swap the shown state to hostI; returns the restored snapshot's time.
    @discardableResult
    func switchState() -> Int64? {
        saveHost()
        jobs.reset()
        pv.reset()
        let since = restoreHost(hostI)
        cachedAt = since ?? 0
        if since == nil {
            hCpu.clear()
            for i in hGpu.indices { hGpu[i].clear() }
            hWatts.clear()
            hRx.clear()
            hTx.clear()
            hRam.clear()
            tracks.clear()
            dir.clear()
            info.set([])
            lastT = 0
        }
        loaded = hostI
        zDirty = true
        haveData = since != nil
        connectNs = monoNs()
        slowPainted = false
        status = ""
        return since
    }

    // ------------------------------------------------------------ connection

    func scheduleReconnect() -> UInt64 {
        backoffMs = backoffMs == 0 ? 1000 : Swift.min(backoffMs * 2, 10_000)
        reconnectAtNs = monoNs() + backoffMs * 1_000_000
        return backoffMs / 1000
    }

    func connLost(_ why: String) {
        conn = nil
        let wait = scheduleReconnect()
        status = "daemon connection \(why); reconnecting in \(wait)s (r now)"
    }

    func connectFailed() {
        let wait = scheduleReconnect()
        let h = hosts[hostI]
        if hostI == 0 {
            startLocal()
            let addr = gPrivacy >= 1 ? "this host" : h.addr
            status = "no daemon on \(addr): sampling locally, retrying in \(wait)s"
        } else if gPrivacy >= 1 {
            status = "cannot connect to \(hostName()); retrying in \(wait)s (r now)"
        } else {
            status = "cannot connect to \(h.name) (\(h.addr)); retrying in \(wait)s (r now)"
            if !haveData {
                info.set([])
                dir.clear()
            }
        }
    }

    func connected(_ cn: Conn) {
        reconnectAtNs = 0
        backoffMs = 0
        lastFrameNs = monoNs()
        local = nil
        var b: [UInt8] = []
        frameSimple(&b, Req.info)
        frameSimple(&b, Req.subscribe)
        try? cn.send(b)
        conn = cn
        status = ""
        pendLive = []
    }

    /// (Re)connect the current host; with a terminal, "connecting to …" is
    /// painted while the connection is made.
    func connectHost() {
        conn = nil
        // a retry after a lost or failed connection (the status line says
        // so): keep saying it until data arrives, not a plain "loading…"
        let retry = !status.isEmpty && loaded == hostI
        let since = switchState()
        if tty {
            connecting = true
            paintNow?()
        }
        let addr = hosts[hostI].addr
        let cn = try? Conn.open(addr)
        connecting = false
        if let cn = cn {
            connected(cn)
            awaitLive = retry
            if retry { status = "reconnected; waiting for data from \(hostName())…" }
            if tty { paintNow?() }
            prefill(since)
            applyPendLive()
        } else {
            connectFailed()
        }
    }

    func applyPendLive() {
        if !pendLive.isEmpty {
            let p = pendLive
            pendLive = []
            onLive(p)
        }
    }

    func startLocal() {
        if local != nil { return }
        let reg = Registry()
        guard let col = try? Collector(reg) else { return }
        let l = LocalSampler(reg: reg, col: col, sample: Sample(), procs: ProcScanner())
        intervalS = cfg.interval
        var ib = "host=\(hostname())\nsource=local\n"
        l.sample.reset(reg.count, now())
        col.sample(reg, l.sample)
        col.info(&ib)
        ib += "procs=\(l.procs.keysText)\n"
        if let p = cfg.pricePerKwh { ib += "price_per_kwh=\(zf(p))\ncurrency=\(cfg.currency)\n" }
        ib += "baseline_watts=\(zf(cfg.baselineWatts))\npsu_efficiency=\(zf(cfg.psuEfficiency))\n"
        info.setText(ib)
        local = l
    }

    func localSample() {
        guard let l = local else { return }
        l.sample.reset(l.reg.count, now())
        l.col.sample(l.reg, l.sample)
        if dir.names.count != l.reg.count {
            dir.setAll(l.reg.list.map { ($0.name, $0.scale) })
            tracks.sync(dir.names)
        }
        for i in 0..<Swift.min(dir.vals.count, l.sample.vals.count) { dir.vals[i] = l.sample.vals[i] }
        haveData = true
        lastT = l.sample.t
        pushHist()
        localPanels()
    }

    /// Standalone mode: the process and sensors boxes from in-process readers.
    func localPanels() {
        guard local != nil else { return }
        if !pv.wantProcs && !pv.wantSensors { return }
        let cpuW = dir.get("p.pkg") ?? dir.get("p.apu.cpu")
        if pv.wantProcs { local!.procsW.add(cpuW) }
        pv.localRefresh(&local!, cpuW)
    }

    /// Which boxes the btop layout has for this host.
    func boxOpts(_ hasPower: Bool) -> BoxOpts {
        BoxOpts(hasPower: hasPower, procs: supportsProcs(info), sensors: supportsSensors(info), flip: panelsFlip)
    }

    /// Load history for every graphed series, then seed values still missing
    /// from the newest bucket so bars show numbers at once.
    func prefill(_ since: Int64?) {
        guard let infoP = try? awaitFrame(Resp.info, 3000) else { return }
        info.set(infoP)
        intervalS = UInt32(clampInt(info.num("interval") ?? 1, 1, 3600))
        if dir.names.isEmpty {
            guard let d = try? awaitFrame(Resp.directory, 3000) else { return }
            onDirectory(d)
        }
        let nowS = now()
        let iv = Int64(intervalS)
        var start = nowS - Int64(HIST) * iv
        if let s0 = since {
            if nowS - s0 < iv { return }
            start = Swift.max(start, s0)
        }
        var b: [UInt8] = []
        encodeQuery(&b, start, nowS, UInt32(iv), graphNames())
        guard let cn = conn, (try? cn.send(b)) != nil else { return }
        guard let payload = try? awaitFrame(Resp.result, 5000), let f = try? decodeResult(payload) else { return }
        let idx = seriesIndex(f)
        for i in 0..<Int(f.nb) {
            let look: Look = { n in idx[n].flatMap { f.series[$0].avg(i) } }
            pushDerived(derive(look))
            tracks.push(look)
        }
        for di in dir.names.indices where dir.vals[di] == MISSING {
            guard let si = idx[dir.names[di]] else { continue }
            let sr = f.series[si]
            var k = Int(f.nb) - 1
            while k >= 0 {
                if let v = sr.avg(k) {
                    dir.vals[di] = sat64((v * Double(dir.scales[di])).rounded())
                    haveData = true
                    break
                }
                k -= 1
            }
        }
    }

    /// Wait for one frame of type `want`; other frames are applied (a live
    /// sample is kept for after the history).
    func awaitFrame(_ want: UInt8, _ timeoutMs: Int32) throws -> [UInt8] {
        while true {
            guard let cn = conn else { throw ConnError.closed }
            if let (ty, p) = try cn.pollFrame() {
                if ty == want { return p }
                switch ty {
                case Resp.directory: onDirectory(p)
                case Resp.info: info.set(p)
                case Resp.jobs: jobs.onJobs(p)
                case Resp.live: pendLive = p
                case Resp.err: throw ConnError.server(String(decoding: p, as: UTF8.self))
                default: break
                }
            } else if !(try cn.fill(timeoutMs)) {
                throw ConnError.closed
            }
        }
    }

    /// Process every buffered frame from the daemon.
    func drainFrames() {
        while let cn = conn, let fr = try? cn.pollFrame() {
            let (ty, p) = fr
            switch ty {
            case Resp.directory: onDirectory(p)
            case Resp.live: onLive(p)
            case Resp.info: info.set(p)
            case Resp.jobs: jobs.onJobs(p)
            case Resp.result: onResult(p)
            case Resp.procs: pv.onProcs(p)
            case Resp.sensors: pv.onSensors(p)
            default: break
            }
        }
    }

    func onDirectory(_ p: [UInt8]) {
        try? dir.onDirectory(p)
        tracks.sync(dir.names)
    }

    func onLive(_ p: [UInt8]) {
        if let t = try? dir.onLive(p) {
            lastT = t
            haveData = true
            cachedAt = 0
            if awaitLive {
                awaitLive = false
                status = ""
            }
            pushHist()
        }
    }

    func pushHist() {
        let d = dir
        let look: Look = { d.get($0) }
        pushDerived(derive(look))
        tracks.push(look)
    }

    func pushDerived(_ d: Derived) {
        hCpu.push(d.cpu)
        for i in 0..<TMAX_GPUS { hGpu[i].push(d.gpu[i]) }
        hWatts.push(d.watts)
        hRam.push(d.ram)
        hRx.push(d.rx)
        hTx.push(d.tx)
    }

    // ------------------------------------------------------------ derivations

    func gpus() -> [Gpu] { gpusOf(info) }

    func ifaceKind(_ ifname: Substring) -> String { info.get2("if.", String(ifname)) ?? "" }

    func look(_ n: String) -> Double? { dir.get(n) }

    /// Series needed for graphs (history queries).
    func graphNames() -> [String] {
        var v = ["cpu", "mem.used", "mem.total", "p.pkg", "p.core", "p.apu", "p.apu.cpu", "p.apu.soc", "p.apu.gfx", "p.sys", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.display", "p.wall"]
        let maxN = 512
        for name in dir.names {
            if v.count >= maxN { break }
            let b = Array(name.utf8.prefix(2))
            let isGpu = name.utf8.count > 2 && (b[0] == UInt8(ascii: "g") || b[0] == UInt8(ascii: "a") || b[0] == UInt8(ascii: "m"))
                && b[1] >= 48 && b[1] <= 57 && (name.hasSuffix(".u") || name.hasSuffix(".pw"))
            let isNet = name.hasPrefix("n.") && (name.hasSuffix(".rx") || name.hasSuffix(".tx"))
            if isGpu || isNet { v.append(name) }
        }
        for name in tracks.names {
            if v.count >= maxN { break }
            v.append(name)
        }
        return v
    }

    /// Derived values from a lookup (current values or one history bucket).
    func derive(_ look: Look) -> Derived {
        var d = Derived()
        d.cpu = look("cpu")
        if let u = look("mem.used"), let t = look("mem.total"), t > 0 { d.ram = 100 * u / t }
        for (i, g) in gpus().enumerated() { d.gpu[i] = look("\(g.prefix).u") }
        d.watts = powerOf(info, look).total
        var rx = 0.0, tx = 0.0, any = false
        for name in dir.names where name.hasPrefix("n.") {
            let rest = name.dropFirst(2)
            let isRx: Bool
            let ifn: Substring
            if rest.hasSuffix(".rx") {
                isRx = true
                ifn = rest.dropLast(3)
            } else if rest.hasSuffix(".tx") {
                isRx = false
                ifn = rest.dropLast(3)
            } else {
                continue
            }
            let k = ifaceKind(ifn)
            if k != "ether" && k != "wifi" { continue }
            guard let v = look(name) else { continue }
            any = true
            if isRx { rx += v * 1024 } else { tx += v * 1024 }
        }
        if any {
            d.rx = rx
            d.tx = tx
        }
        return d
    }

    func power(_ look: Look) -> Power { powerOf(info, look) }

    // ------------------------------------------------------------ zoom queries

    func refreshZoom(_ width: Int, _ scrW: Int) {
        zDirty = false
        zLastNs = monoNs()
        guard let cn = conn else {
            z.n = 0
            status = "history needs the daemon (vitals daemon)"
            return
        }
        let span = mode.span
        let end = now() - offset
        let want = style == .btop ? 2 * scrW : width
        let nb = Int64(Swift.min(Swift.max(want, 8), ZMAX))
        let step = UInt32(Swift.max(span / nb, 1))
        var b: [UInt8] = []
        encodeQuery(&b, end - span, end, step, graphNames())
        try? cn.send(b)
    }

    func onResult(_ payload: [UInt8]) {
        guard let f = try? decodeResult(payload) else { return }
        let n = Swift.min(Int(f.nb), ZMAX)
        z.n = n
        z.start = f.start
        let (prod, o1) = Int64(f.nb).multipliedReportingOverflow(by: Int64(f.step))
        let (e, o2) = f.start.addingReportingOverflow(prod)
        z.end = o1 || o2 ? Int64.max : e
        z.tier = f.tier
        let idx = seriesIndex(f)
        var kwh = 0.0
        func to(_ x: Double?) -> Float { x.map { Float($0) } ?? .nan }
        for i in 0..<n {
            let look: Look = { nm in idx[nm].flatMap { f.series[$0].avg(i) } }
            let d = derive(look)
            z.cpu[i] = to(d.cpu)
            for g in 0..<TMAX_GPUS { z.gpu[g][i] = to(d.gpu[g]) }
            z.watts[i] = to(d.watts)
            z.ram[i] = to(d.ram)
            z.rx[i] = to(d.rx)
            z.tx[i] = to(d.tx)
            if let w = d.watts { kwh += w * Double(f.step) / 3.6e6 }
        }
        z.kwh = kwh
        for (ti, name) in tracks.names.enumerated() {
            tracks.z[ti] = []
            guard let si = idx[name] else { continue }
            let sr = f.series[si]
            tracks.z[ti] = (0..<n).map { to(sr.avg($0)) }
        }
    }

    var zoomed: Bool { mode != .live && z.n > 0 }

    // ------------------------------------------------------------ keys

    /// Returns true when the screen needs a redraw.
    func onKeys(_ keysIn: ArraySlice<UInt8>) -> Bool {
        // a lone ESC held from a read long ago was typed: drop it, so the
        // next key is not read as alt+key
        if keyPend.count == 1 && monoNs() > keyPendNs && monoNs() - keyPendNs > ESC_JOIN_NS { keyPend = [] }
        // a sequence cut by the previous read comes first
        var keys: [UInt8]
        if !keyPend.isEmpty {
            keys = keyPend + keysIn.prefix(KEY_PEND_MAX + READ_MAX - keyPend.count)
            keyPend = []
        } else {
            keys = Array(keysIn)
        }
        var changed = false
        var i = 0
        loop: while i < keys.count {
            // a read that ends in ESC may have cut a sequence (a burst of
            // wheel reports): keep the ESC for the next read, which joins it
            // if it comes at once (a typed ESC does nothing either way)
            if keys[i] == 0x1b && i + 1 == keys.count {
                keyPend = [0x1b]
                keyPendNs = monoNs()
                break
            }
            let (pk, len) = parseKey(keys[i...])
            let c: UInt8
            switch pk {
            case .byte(let b): c = b
            case .mouse(let m):
                i += len
                if onMouse(m) { changed = true }
                continue loop
            case .incomplete:
                // wait for the rest (terminals write a sequence at once, so
                // this is a read boundary, not a typed ESC)
                if len <= KEY_PEND_MAX { keyPend = Array(keys[i..<(i + len)]) }
                break loop
            case .ignored:
                i += len
                continue loop
            case .csi, .ss3:
                i += len
                if onSequence(pk) { changed = true }
                continue loop
            }
            i += len
            // process box sort keys (only those the host offers, only while shown)
            if pv.wantProcs && !showJobs && !showFleet && pv.onKey(c, info) {
                changed = true
                continue
            }
            switch c {
            case UInt8(ascii: "q"), UInt8(ascii: "Q"), 3: quit = true
            case UInt8(ascii: "\t"): nextHost()
            case UInt8(ascii: "+"), UInt8(ascii: "="), UInt8(ascii: "z"): zoom(-1)
            case UInt8(ascii: "-"), UInt8(ascii: "_"), UInt8(ascii: "Z"): zoom(1)
            case UInt8(ascii: "h"): scroll(1)
            case UInt8(ascii: "l"): scroll(-1)
            case UInt8(ascii: "L"), UInt8(ascii: "g"):
                mode = .live
                offset = 0
            case UInt8(ascii: "j"), UInt8(ascii: "J"):
                showJobs.toggle()
                jobs.lastReqNs = 0
            case UInt8(ascii: "r"):
                backoffMs = 0
                reconnectAtNs = 0
                wantConnect = true
            case UInt8(ascii: "b"), UInt8(ascii: "B"):
                style = style == .classic ? .btop : .classic
                layout.valid = false
                if mode != .live { zDirty = true }
            case UInt8(ascii: "s"), UInt8(ascii: "S"): netSync.toggle()
            case UInt8(ascii: "o"), UInt8(ascii: "O"):
                if style != .btop || !panelsAvail() { continue }
                panelsFlip.toggle()
                pv.scroll = 0
            case UInt8(ascii: "f"), UInt8(ascii: "F"): toggleFleet()
            case UInt8(ascii: "p"), UInt8(ascii: "P"):
                gPrivacy = (gPrivacy + 1) % 3
                layout.valid = false
            case UInt8(ascii: "1")...UInt8(ascii: "9"):
                let idx = Int(c - UInt8(ascii: "1"))
                // in the fleet view a number opens that host
                if showFleet && idx < hosts.count { toggleFleet() }
                if idx < hosts.count && idx != hostI {
                    hostI = idx
                    wantConnect = true
                }
            default:
                continue
            }
            changed = true
        }
        return changed
    }

    /// Arrows, shift-tab, page keys and Home/End; every other complete
    /// sequence (F1, F2, modified arrows, ...) is ignored rather than read
    /// as its bytes.
    func onSequence(_ key: Key) -> Bool {
        let a: UInt8, params: [UInt8]
        var isCsi = false
        switch key {
        case .csi(let p, let f):
            a = f
            params = p
            isCsi = true
        case .ss3(let f):
            a = f // application cursor keys: ESC O C
            params = []
        default:
            return false
        }
        if params.isEmpty {
            switch a {
            case UInt8(ascii: "D"): scroll(1)
            case UInt8(ascii: "C"): scroll(-1)
            case UInt8(ascii: "Z"):
                if !isCsi { return false }
                prevHost()
            case UInt8(ascii: "A"): return nav(.up, false)
            case UInt8(ascii: "B"): return nav(.down, false)
            case UInt8(ascii: "H"): return nav(.home, true)
            case UInt8(ascii: "F"): return nav(.end, true)
            default: return false
            }
            return true
        }
        if !isCsi { return false }
        let p = String(decoding: params, as: UTF8.self)
        // shift+arrows and shift+PgUp/PgDn: the page, never the process list
        if p == "1;2" && (a == UInt8(ascii: "A") || a == UInt8(ascii: "B")) { return nav(a == UInt8(ascii: "A") ? .up : .down, true) }
        if a != UInt8(ascii: "~") { return false }
        switch p {
        case "5": return nav(.pageUp, false)
        case "6": return nav(.pageDown, false)
        case "5;2": return nav(.pageUp, true)
        case "6;2": return nav(.pageDown, true)
        case "1", "7": return nav(.home, true)
        case "4", "8": return nav(.end, true)
        default: return false
        }
    }

    /// Scrolling by keys, wheel, swipe or a "more" count. The fleet view
    /// scrolls by card rows. The host view: the process list when its box
    /// is on screen (unless `page`), else the page when it is taller than
    /// the window; at either end of the list, the page goes on (as nested
    /// scroll areas do in a browser). True when something moved.
    func nav(_ n: Nav, _ page: Bool) -> Bool {
        if showJobs { return false }
        if showFleet {
            guard let f = fleet else { return false }
            let g = f.grid
            if !g.scrolls { return false }
            let step: Int
            switch n {
            case .up, .down: step = 1
            case .pageUp, .pageDown: step = Swift.max(g.vis, 2) - 1
            case .home, .end: step = g.rows
            }
            let old = f.scroll
            switch n {
            case .up, .pageUp, .home: f.scroll = Swift.max(f.scroll - step, 0)
            case .down, .pageDown, .end: f.scroll = Swift.min(f.scroll + step, g.maxFirst)
            }
            return f.scroll != old
        }
        if !page && pv.wantProcs && procsOnScreen && n != .home && n != .end {
            let before = pv.scroll
            let pstep = n == .up || n == .down ? 1 : Swift.max(pv.visible, 2) - 1
            pv.scrollBy(n == .up || n == .pageUp ? -pstep : pstep)
            if pv.scroll != before || vmax == 0 { return true }
        }
        if vmax == 0 { return false }
        let step: Int
        switch n {
        case .up, .down: step = 1
        case .pageUp, .pageDown: step = Swift.max(vpage, 2) - 1
        case .home, .end: step = vmax
        }
        let old = vscroll
        switch n {
        case .up, .pageUp, .home: vscroll = Swift.max(vscroll - step, 0)
        case .down, .pageDown, .end: vscroll = Swift.min(vscroll + step, vmax)
        }
        return vscroll != old
    }

    /// Wheel (and phone swipes, which arrive as wheel events): over the
    /// process list it scrolls the list, elsewhere the page or the fleet. A
    /// left click acts on release where it was pressed; a press that moves
    /// is a drag, which scrolls like a swipe (finger up = down).
    func onMouse(_ m: Mouse) -> Bool {
        switch m.ev {
        case .wheelUp, .wheelDown:
            let up = m.ev == .wheelUp
            if showFleet { return nav(up ? .up : .down, false) }
            let onProcs = hits.at(m.x, m.y) == .procs
            var moved = false
            for _ in 0..<WHEEL_LINES where nav(up ? .up : .down, !onProcs) { moved = true }
            return moved
        case .press:
            if m.button != 0 { return false }
            press = Press(x: m.x, y: m.y, lastY: m.y, moved: false, acc: 0, target: hits.at(m.x, m.y))
            return false
        case .drag:
            guard var p = press else { return false }
            if m.button != 0 || m.y == p.lastY { return false }
            let d = p.lastY - m.y
            p.lastY = m.y
            p.moved = true
            let r = dragBy(d, &p)
            press = p
            return r
        case .release:
            guard let p = press else { return false }
            press = nil
            if p.moved { return false }
            // a click: pressed and released on the same target
            guard let t = p.target, let r = hits.at(m.x, m.y), t == r else { return false }
            return act(t)
        case .move, .other:
            return false
        }
    }

    /// Drag scrolling: the fleet by whole card rows, the page or the process
    /// list (when the drag started on it) by lines.
    func dragBy(_ d: Int, _ p: inout Press) -> Bool {
        if showFleet {
            guard let f = fleet else { return false }
            p.acc += d
            let rh = Swift.max(f.grid.rowH(0), 1)
            var moved = false
            while p.acc >= rh {
                moved = nav(.down, false) || moved
                p.acc -= rh
            }
            while p.acc <= -rh {
                moved = nav(.up, false) || moved
                p.acc += rh
            }
            return moved
        }
        let onProcs = p.target == .procs
        var moved = false
        for _ in 0..<d.magnitude { moved = nav(d > 0 ? .down : .up, !onProcs) || moved }
        return moved
    }

    /// A click on a target: the key it stands for, the host, or scrolling.
    func act(_ a: Act) -> Bool {
        switch a {
        case .key(let k): return onKeys([k][...])
        case .host(let idx):
            if idx >= hosts.count { return false }
            // as its number key does in the fleet view
            if showFleet { toggleFleet() }
            if idx != hostI {
                hostI = idx
                wantConnect = true
            }
            return true
        case .nav(let n): return nav(n, true)
        case .procs: return false
        }
    }

    /// The host offers process or sensor lists and the btop layout at this
    /// size can show them.
    func panelsAvail() -> Bool {
        if !supportsProcs(info) && !supportsSensors(info) { return false }
        return btopKindOf(scrW, scrH) != .ticker
    }

    func toggleFleet() {
        if showFleet {
            showFleet = false
            fleet?.close()
            layout.valid = false
            return
        }
        if fleet == nil { fleet = Fleet(hosts) }
        fleet!.open()
        showFleet = true
    }

    func nextHost() {
        if hosts.count >= 2 {
            hostI = (hostI + 1) % hosts.count
            wantConnect = true
        }
    }

    func prevHost() {
        if hosts.count >= 2 {
            hostI = (hostI + hosts.count - 1) % hosts.count
            wantConnect = true
        }
    }

    func zoom(_ d: Int) {
        mode = mode.step(d)
        if mode == .live { offset = 0 }
        zDirty = true
    }

    func scroll(_ d: Int64) {
        if mode == .live {
            if d > 0 {
                mode = .h1
                offset = 0
                zDirty = true
            }
            return
        }
        // no further back than the longest retention (the 15m tier: 10 years
        // by default): beyond it there is never data
        let oldest = Swift.max(cfg.tiers.m15.retention, cfg.tiers.m1.retention, cfg.tiers.raw.retention)
        let (v, o) = (mode.span / 2).multipliedReportingOverflow(by: d)
        let (sum, o2) = offset.addingReportingOverflow(v)
        let next = o || o2 ? (d > 0 ? Int64.max : Int64.min) : sum
        offset = Swift.min(Swift.max(next, 0), Swift.max(oldest, 0))
        zDirty = true
    }

    func hostName() -> String {
        masked(1, "host ", hostI + 1, info.get("host") ?? hosts[hostI].name)
    }

    /// The CPU model, or "CPU" at privacy 2.
    func cpuModel() -> String { gPrivacy >= 2 ? "CPU" : info.get("cpu") ?? "CPU" }

    /// What panels show while the loaded host has no data yet, or nil.
    func loadingMsg() -> String? {
        if haveData || local != nil { return nil }
        let host = masked(1, "host ", hostI + 1, hosts[hostI].name)
        if connecting { return "connecting to \(host)…" }
        if conn == nil { return nil }
        if monoNs() &- connectNs > 10_000_000_000 && monoNs() > connectNs { return "still waiting for data from \(host)…" }
        return "loading…"
    }

    /// " · cached 12s ago" while the shown values come from the host cache.
    func cachedLabel() -> String {
        if cachedAt == 0 { return "" }
        return " · cached \(Swift.max(0, now() - cachedAt))s ago"
    }
}

func seriesIndex(_ f: RFrame) -> [String: Int] {
    var m: [String: Int] = [:]
    for (i, s) in f.series.enumerated() where m[s.name] == nil { m[s.name] = i }
    return m
}

func graphWidth(_ cols: Int) -> Int { cols < 84 ? Swift.min(cols, 72) : (cols - 3) / 2 }

func rightWidth(_ w: Int) -> Int { Swift.min(Swift.max(w / 3, 6), 13) }

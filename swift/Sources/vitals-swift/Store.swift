// Chunk files, rollup tiers, retention and range queries. See docs/FORMAT.md.

let CHUNK_MAGIC: [UInt8] = Array("VTLC".utf8)
let CHUNK_VERSION: UInt16 = 1
let HEADER_LEN = 28

enum Kind: UInt8 {
    case raw = 0, rollup = 1
}

/// Rollup columns per series.
let COL_N = 0, COL_MIN = 1, COL_AVG = 2, COL_MAX = 3

/// Floor modulo / division for timestamps (Zig @mod / @divFloor).
@inline(__always) func modFloor(_ a: Int64, _ b: Int64) -> Int64 {
    let r = a % b
    return r < 0 ? r + b : r
}

@inline(__always) func divFloor(_ a: Int64, _ b: Int64) -> Int64 {
    let q = a / b
    return (a % b != 0 && (a < 0) != (b < 0)) ? q - 1 : q
}

struct Tier {
    var name: String
    /// seconds per slot (raw tier: sampling interval)
    var interval: UInt32
    var chunkSecs: UInt32
    /// seconds
    var retention: Int64

    var slots: UInt32 { chunkSecs / interval }
    func chunkStart(_ ts: Int64) -> Int64 { ts - modFloor(ts, Int64(chunkSecs)) }
}

struct Tiers {
    var raw = Tier(name: "raw", interval: 1, chunkSecs: 3600, retention: 30 * 86400)
    var m1 = Tier(name: "1m", interval: 60, chunkSecs: 86400, retention: 2 * 365 * 86400)
    var m15 = Tier(name: "15m", interval: 900, chunkSecs: 7 * 86400, retention: 10 * 365 * 86400)

    var rollups: [Tier] { [m1, m15] }
    var all: [Tier] { [raw, m1, m15] }
}

// ---------------------------------------------------------------- writer

struct ChunkWriter {
    var out: [UInt8] = []
    var body: [UInt8] = []
    var nseries: UInt32 = 0
    let ncols: Int

    init(_ kind: Kind, start: Int64, interval: UInt32, slots: UInt32) {
        out.reserveCapacity(64 * 1024)
        out.append(contentsOf: CHUNK_MAGIC)
        out.u16le(CHUNK_VERSION)
        out.append(kind.rawValue)
        out.append(0)
        out.i64le(start)
        out.u32le(interval)
        out.u32le(slots)
        out.u32le(0) // nseries, patched in finish
        ncols = kind == .raw ? 1 : 4
    }

    /// `cols` holds ncols columns of `slots` values back to back.
    mutating func addSeries(_ scratch: Scratch, _ name: String, _ scale: UInt32, _ cols: [Int64], slots: Int) throws {
        precondition(cols.count == ncols * slots)
        body.removeAll(keepingCapacity: true)
        for c in 0..<ncols {
            do {
                try encodeColumn(scratch, &body, cols[(c * slots)..<((c + 1) * slots)])
            } catch {
                throw VError("Overflow")
            }
        }
        out.vstr(name)
        out.varint(UInt64(scale))
        out.append(UInt8(ncols))
        out.varint(body.count)
        out.append(contentsOf: body)
        nseries += 1
    }

    /// Patch the series count, append the CRC; returns the encoded file.
    mutating func finish() -> [UInt8] {
        out.patchU32(24, nseries)
        let crc = crc32(out)
        out.u32le(crc)
        return out
    }
}

// ---------------------------------------------------------------- reader

struct Entry {
    /// UTF-8 per FORMAT.md; invalid bytes are replaced
    var name: String
    var scale: UInt32
    var ncols: Int
    var body: Range<Int>
}

struct ChunkReader {
    let kind: Kind
    let start: Int64
    let interval: UInt32
    let slots: UInt32
    let nseries: UInt32
    var seen: UInt32 = 0
    var r: Reader

    init(_ data: [UInt8]) throws {
        if data.count < HEADER_LEN + 4 || Array(data[0..<4]) != CHUNK_MAGIC { throw VError.corrupt }
        let bodyEnd = data.count - 4
        if crc32(data[0..<bodyEnd]) != le32(data, bodyEnd) { throw VError.corrupt }
        var r = Reader(data, from: 0, to: bodyEnd)
        _ = try r.take(4)
        if try r.u16le() != CHUNK_VERSION { throw VError.corrupt }
        switch try r.byte() {
        case 0: kind = .raw
        case 1: kind = .rollup
        default: throw VError.corrupt
        }
        _ = try r.byte()
        start = try r.i64le()
        interval = try r.u32le()
        slots = try r.u32le()
        nseries = try r.u32le()
        if interval == 0 || slots == 0 || slots > 1 << 20 { throw VError.corrupt }
        self.r = r
    }

    var data: [UInt8] { r.data }

    mutating func next() throws -> Entry? {
        if seen >= nseries { return nil }
        let name = try r.vstring()
        let scale = try r.varint()
        let ncols = Int(try r.byte())
        let blen = try r.varint()
        if blen > UInt64(r.rest) { throw VError.corrupt }
        let body = try r.take(Int(blen))
        seen += 1
        if ncols != (kind == .raw ? 1 : 4) { throw VError.corrupt }
        return Entry(name: name, scale: UInt32(min(scale, UInt64(UInt32.max))), ncols: ncols, body: body)
    }

    /// Decode all columns of an entry into `cols` (ncols * slots values, column-major).
    func decode(_ e: Entry, _ cols: inout [Int64], _ u: inout [UInt64]) throws {
        let slots = Int(self.slots)
        if cols.count < e.ncols * slots { cols = [Int64](repeating: 0, count: e.ncols * slots) }
        var rd = Reader(r.data, from: e.body.lowerBound, to: e.body.upperBound)
        for c in 0..<e.ncols {
            try decodeColumn(&rd, &cols, at: c * slots, n: slots, &u)
        }
    }
}

// ---------------------------------------------------------------- paths

func tierDir(_ root: String, _ tier: String) -> String { joinPath(root, tier) }

func chunkName(_ start: Int64) -> String { "\(start).vch" }

/// Parse "<start>.vch".
func parseChunkName(_ name: String) -> Int64? {
    guard name.hasSuffix(".vch") else { return nil }
    return Int64(name.dropLast(4))
}

/// Sorted chunk start times in a tier directory.
func listChunks(_ dir: String) -> [Int64] {
    listDir(dir).compactMap(parseChunkName).sorted()
}

func readChunk(_ dir: String, _ start: Int64) throws -> [UInt8] {
    try readFile(joinPath(dir, chunkName(start)), max: 256 << 20)
}

// ---------------------------------------------------------------- batch

/// Deferred durable writes, for import-host-telemetry (docs/FORMAT.md,
/// "Durability of import-host-telemetry"; store.zig Batch). A chunk written
/// through a batch goes to its temp file .tmp-<name> with no sync and is not
/// renamed; reads of it through the batch (`path`) see the temp file.
/// `flush` full-syncs every pending temp file once, then renames the
/// rollup-tier files and full-syncs their directories, then renames the raw
/// chunks and full-syncs the raw directory. `discard` (without a flush)
/// deletes the pending temp files.
final class Batch {
    /// Import flushes, at a whole raw hour or a whole source file, once this
    /// many files are pending: about ten days of raw hours with their rollups.
    static let limit = 256
    let root: String
    private(set) var pending: [(dir: String, name: String)] = []

    init(_ root: String) { self.root = root }

    private func tmp(_ dir: String, _ name: String) -> String { joinPath(dir, ".tmp-" + name) }

    private func find(_ dir: String, _ name: String) -> Bool { pending.contains { $0.dir == dir && $0.name == name } }

    /// The file to read for dir/name: its pending temp file, or itself.
    func path(_ dir: String, _ name: String) -> String { find(dir, name) ? tmp(dir, name) : joinPath(dir, name) }

    func write(_ dir: String, _ name: String, _ data: [UInt8]) throws {
        if !find(dir, name) { pending.append((dir, name)) }
        let fd = open(tmp(dir, name), O_WRONLY | O_CREAT | O_TRUNC | O_CLOEXEC, 0o600)
        if fd < 0 { throw VError.last }
        let ok = writeAll(fd, data)
        let e = errno
        close(fd)
        if !ok { throw VError.errno(e) }
    }

    func flush() throws {
        if pending.isEmpty { return }
        let rawDir = tierDir(root, "raw")
        for p in pending {
            let fd = open(tmp(p.dir, p.name), O_RDONLY | O_CLOEXEC)
            if fd < 0 { throw VError.last }
            let rc = fsyncFull(fd)
            let e = errno
            close(fd)
            if rc != 0 { throw VError.errno(e) }
        }
        fsyncDir(root) // tier directories this import created
        for raw in [false, true] {
            for p in pending where (p.dir == rawDir) == raw {
                if rename(tmp(p.dir, p.name), joinPath(p.dir, p.name)) != 0 { throw VError.last }
            }
            for (i, p) in pending.enumerated() where (p.dir == rawDir) == raw {
                if !pending[..<i].contains(where: { $0.dir == p.dir }) { fsyncDir(p.dir) }
            }
        }
        pending.removeAll()
    }

    func discard() {
        for p in pending { unlink(tmp(p.dir, p.name)) }
        pending.removeAll()
    }
}

private func writeChunk(_ batch: Batch?, _ dir: String, _ name: String, _ data: [UInt8]) throws {
    if let b = batch { try b.write(dir, name, data) } else { try writeAtomic(dir, name, data) }
}

/// Move an unreadable chunk aside (name.bad) instead of overwriting it.
func preserveCorrupt(_ dir: String, _ start: Int64) {
    rename(joinPath(dir, chunkName(start)), joinPath(dir, "\(start).vch.bad"))
}

// ---------------------------------------------------------------- rollups

/// One raw series as input to rollups (slots at the raw interval).
struct RawSeries {
    var name: String
    var scale: UInt32
    var vals: [Int64]
}

/// round(v * to / from), saturating: a corrupt chunk with scale 0 must not
/// crash the daemon (Zig panics here, see docs/COMPARISON.md).
func rescale(_ v: Int64, _ from: UInt32, _ to: UInt32) -> Int64 {
    if from == to { return v }
    return sat64((Double(v) * Double(to) / Double(from)).rounded())
}

/// Read the existing rollup chunk at `cstart`, if valid; a corrupt or
/// mismatched one is moved aside.
private func oldRollup(_ dir: String, _ tier: Tier, _ cstart: Int64, _ batch: Batch?) -> ChunkReader? {
    let read = { () throws -> [UInt8] in
        if let b = batch { return try readFile(b.path(dir, chunkName(cstart)), max: 256 << 20) }
        return try readChunk(dir, cstart)
    }
    guard let data = try? read() else { return nil }
    if let o = try? ChunkReader(data), o.slots == tier.slots, o.interval == tier.interval, o.start == cstart, o.kind == .rollup {
        return o
    }
    preserveCorrupt(dir, cstart)
    return nil
}

/// Merge buckets computed from a raw window into the rollup chunk for `tier`
/// and rewrite that chunk atomically. Existing series keep their file order
/// and scale; new series are appended in `raw` order.
func rollupInto(_ scratch: Scratch, _ root: String, _ tier: Tier, _ rawStart: Int64, _ rawInterval: UInt32, _ raw: [RawSeries], _ batch: Batch? = nil) throws {
    let dir = tierDir(root, tier.name)
    try mkdirp(dir)
    let cstart = tier.chunkStart(rawStart)
    let slots = Int(tier.slots)
    var w = ChunkWriter(.rollup, start: cstart, interval: tier.interval, slots: UInt32(slots))
    var cols = [Int64](repeating: MISSING, count: 4 * slots)
    var u: [UInt64] = []
    var used = [Bool](repeating: false, count: raw.count)
    if var o = oldRollup(dir, tier, cstart, batch) {
        while let e = try? o.next() {
            if (try? o.decode(e, &cols, &u)) == nil { continue }
            if let i = raw.indices.first(where: { !used[$0] && raw[$0].name == e.name }) {
                used[i] = true
                bucketize(&cols, slots, cstart, tier.interval, raw[i].vals, rawStart, rawInterval, e.scale, raw[i].scale)
            }
            try w.addSeries(scratch, e.name, e.scale, cols, slots: slots)
        }
    }
    for (i, rs) in raw.enumerated() {
        if used[i] || rs.vals.allSatisfy({ $0 == MISSING }) { continue }
        for j in 0..<cols.count { cols[j] = MISSING }
        bucketize(&cols, slots, cstart, tier.interval, rs.vals, rawStart, rawInterval, rs.scale, rs.scale)
        try w.addSeries(scratch, rs.name, rs.scale, cols, slots: slots)
    }
    try writeChunk(batch, dir, chunkName(cstart), w.finish())
}

/// Overwrite the buckets covered by the raw window with n/min/avg/max of the
/// raw values (avg rounded half up: floor((2*sum + n) / 2n)).
private func bucketize(_ cols: inout [Int64], _ slotsN: Int, _ cstart: Int64, _ interval: UInt32, _ vals: [Int64],
                       _ rawStart: Int64, _ rawInterval: UInt32, _ toScale: UInt32, _ fromScale: UInt32) {
    let slots = Int64(slotsN)
    let iv = Int64(interval)
    let riv = Int64(rawInterval)
    var i = 0
    while i < vals.count {
        let t = rawStart + Int64(i) * riv
        let b = divFloor(t - cstart, iv)
        let bEndT = cstart + (b + 1) * iv
        var n: Int64 = 0
        var lo = Int64.max, hi = Int64.min
        var sum: Int64 = 0
        var sumHi: Int64 = 0 // overflow guard: values are i32-range, so Int64 is enough in practice
        while i < vals.count && rawStart + Int64(i) * riv < bEndT {
            let v = vals[i]
            i += 1
            if v == MISSING { continue }
            n += 1
            lo = min(lo, v)
            hi = max(hi, v)
            let (s, o) = sum.addingReportingOverflow(v)
            sum = s
            if o { sumHi += v < 0 ? -1 : 1 }
        }
        if b < 0 || b >= slots || n == 0 { continue }
        let bi = Int(b)
        let avg: Int64
        if sumHi == 0, let s2 = Optional(sum.multipliedReportingOverflow(by: 2)), !s2.overflow {
            avg = divFloor(s2.partialValue + n, 2 * n)
        } else {
            avg = sat64((Double(sum) + Double(sumHi) * 18446744073709551616.0) / Double(n)) // unreachable for i32 data
        }
        cols[COL_N * slotsN + bi] = n
        cols[COL_MIN * slotsN + bi] = rescale(lo, fromScale, toScale)
        cols[COL_AVG * slotsN + bi] = rescale(avg, fromScale, toScale)
        cols[COL_MAX * slotsN + bi] = rescale(hi, fromScale, toScale)
    }
}

/// Pre-aggregated buckets for one series (e.g. imported rollups); buckets
/// with n <= 0 are absent.
struct BucketSeries {
    var name: String
    var scale: UInt32
    var start: Int64
    var interval: UInt32
    var n: [Int64]
    var min: [Int64]
    var avg: [Int64]
    var max: [Int64]
}

/// Merge pre-aggregated buckets into the `tier` chunk(s) they fall in:
/// n summed, n-weighted avg, min of mins, max of maxes. Tier buckets that
/// receive input are replaced, others kept.
func mergeBuckets(_ scratch: Scratch, _ root: String, _ tier: Tier, _ input: [BucketSeries], _ batch: Batch? = nil) throws {
    let dir = tierDir(root, tier.name)
    try mkdirp(dir)
    var lo = Int64.max, hi = Int64.min
    for bs in input where !bs.n.isEmpty && bs.start > -SANE_TIME && bs.start < SANE_TIME {
        lo = min(lo, tier.chunkStart(bs.start))
        hi = max(hi, tier.chunkStart(bs.start + Int64(bs.n.count - 1) * Int64(bs.interval)))
    }
    if lo > hi { return }
    let slots = Int(tier.slots)
    var cols = [Int64](repeating: MISSING, count: 4 * slots)
    var sums = [Double](repeating: 0, count: slots)
    var hit = [Bool](repeating: false, count: slots)
    var u: [UInt64] = []
    var cstart = lo
    while cstart <= hi {
        var w = ChunkWriter(.rollup, start: cstart, interval: tier.interval, slots: UInt32(slots))
        var used = [Bool](repeating: false, count: input.count)
        var any = false
        if var o = oldRollup(dir, tier, cstart, batch) {
            while let e = try? o.next() {
                if (try? o.decode(e, &cols, &u)) == nil { continue }
                for (i, bs) in input.enumerated() where !used[i] && bs.name == e.name {
                    used[i] = true
                    _ = combine(&cols, slots, &sums, &hit, cstart, tier.interval, bs, e.scale)
                }
                try w.addSeries(scratch, e.name, e.scale, cols, slots: slots)
                any = true
            }
        }
        for (i, bs) in input.enumerated() where !used[i] {
            for j in 0..<cols.count { cols[j] = MISSING }
            if !combine(&cols, slots, &sums, &hit, cstart, tier.interval, bs, bs.scale) { continue }
            try w.addSeries(scratch, bs.name, bs.scale, cols, slots: slots)
            any = true
        }
        if any { try writeChunk(batch, dir, chunkName(cstart), w.finish()) }
        cstart += Int64(tier.chunkSecs)
    }
}

/// Fold `bs` into the rollup columns of the chunk at `cstart`, replacing every
/// bucket it has data for; returns whether any bucket received data.
private func combine(_ cols: inout [Int64], _ slots: Int, _ sums: inout [Double], _ hit: inout [Bool], _ cstart: Int64,
                     _ interval: UInt32, _ bs: BucketSeries, _ toScale: UInt32) -> Bool {
    let cend = cstart + Int64(slots) * Int64(interval)
    for j in 0..<slots {
        sums[j] = 0
        hit[j] = false
    }
    var touched = false
    for (i, n) in bs.n.enumerated() {
        if n <= 0 { continue }
        let t = bs.start + Int64(i) * Int64(bs.interval)
        if t < cstart || t >= cend { continue }
        let b = Int(divFloor(t - cstart, Int64(interval)))
        if !hit[b] {
            hit[b] = true
            cols[COL_N * slots + b] = 0
            cols[COL_MIN * slots + b] = Int64.max
            cols[COL_MAX * slots + b] = Int64.min
        }
        let (s, o) = cols[COL_N * slots + b].addingReportingOverflow(n)
        cols[COL_N * slots + b] = o ? Int64.max : s
        let mn = rescale(bs.min[i], bs.scale, toScale)
        let mx = rescale(bs.max[i], bs.scale, toScale)
        cols[COL_MIN * slots + b] = Swift.min(cols[COL_MIN * slots + b], mn)
        cols[COL_MAX * slots + b] = Swift.max(cols[COL_MAX * slots + b], mx)
        sums[b] += Double(rescale(bs.avg[i], bs.scale, toScale)) * Double(n)
        touched = true
    }
    for b in 0..<slots where hit[b] {
        cols[COL_AVG * slots + b] = sat64((sums[b] / Double(cols[COL_N * slots + b])).rounded())
    }
    return touched
}

// ---------------------------------------------------------------- retention

/// Delete chunks whose whole span is older than now - retention. Returns count removed.
@discardableResult
func applyRetention(_ root: String, _ tier: Tier, _ now: Int64) -> Int {
    let dir = tierDir(root, tier.name)
    var removed = 0
    for s in listChunks(dir) where s &+ Int64(tier.chunkSecs) <= now &- tier.retention {
        _ = removeFile(joinPath(dir, chunkName(s)))
        removed += 1
    }
    return removed
}

// ---------------------------------------------------------------- queries

struct Agg {
    var n: Int64 = 0
    var min = Int64.max
    var max = Int64.min
    var sum: Double = 0

    @inline(__always) mutating func addRaw(_ v: Int64) {
        n += 1
        min = Swift.min(min, v)
        max = Swift.max(max, v)
        sum += Double(v)
    }

    @inline(__always) mutating func addRollup(_ k: Int64, _ lo: Int64, _ mean: Int64, _ hi: Int64) {
        let (s, o) = n.addingReportingOverflow(k)
        n = o ? Int64.max : s
        min = Swift.min(min, lo)
        max = Swift.max(max, hi)
        sum += Double(mean) * Double(k)
    }

    var avg: Double? { n == 0 ? nil : sum / Double(n) }
}

struct SeriesResult {
    var name: String
    /// 0 until the first data is seen (then the first source's scale)
    var scale: UInt32
    var aggs: [Agg]
}

struct QueryResult {
    var start: Int64
    var step: UInt32
    var nb: Int
    var tier: String
    var series: [SeriesResult]

    init(_ names: [String], _ start: Int64, _ end: Int64, _ step: UInt32, _ tier: String) {
        let step = max(step, 1)
        let span = max(end &- start, 0)
        nb = Int(span / Int64(step) + (span % Int64(step) != 0 ? 1 : 0))
        self.start = start
        self.step = step
        self.tier = tier
        let nb = self.nb
        series = names.map { SeriesResult(name: $0, scale: 0, aggs: [Agg](repeating: Agg(), count: nb)) }
    }

    func find(_ name: String) -> SeriesResult? { series.first { $0.name == name } }

    var end: Int64 { start + Int64(nb) * Int64(step) }

    /// Add raw slots (e.g. the in-memory open chunk) into the buckets.
    mutating func addRawSlots(_ si: Int, _ start: Int64, _ interval: UInt32, _ vals: [Int32], _ scale: UInt32) {
        let rstart = self.start, step = Int64(self.step), nb = Int64(self.nb)
        if series[si].scale == 0 { series[si].scale = scale }
        let to = series[si].scale
        for (i, v) in vals.enumerated() {
            if v == Int32.min { continue }
            let t = start + Int64(i) * Int64(interval)
            if t < rstart { continue }
            let b = divFloor(t - rstart, step)
            if b >= nb { continue }
            series[si].aggs[Int(b)].addRaw(rescale(Int64(v), scale, to))
        }
    }
}

/// The coarsest tier with slot interval <= step that still retains `start`;
/// else the finest tier that does.
func pickTier(_ tiers: Tiers, _ start: Int64, _ step: UInt32, _ now: Int64) -> Tier {
    let all = tiers.all
    if let t = all.reversed().first(where: { $0.interval <= step && start >= now &- $0.retention }) { return t }
    return all.first(where: { start >= now &- $0.retention }) ?? tiers.m15
}

/// Chunk starts are trusted only within +-2^62: a CRC-valid chunk with an
/// absurd start would otherwise overflow time arithmetic (Zig panics).
let SANE_TIME: Int64 = 1 << 62

/// Fill `res` from the chunk files of `tier` under root.
func queryFiles(_ root: String, _ tier: Tier, _ res: inout QueryResult) {
    let dir = tierDir(root, tier.name)
    let end = res.end
    var cols: [Int64] = []
    var u: [UInt64] = []
    var index: [String: Int] = [:]
    for (i, s) in res.series.enumerated() where index[s.name] == nil { index[s.name] = i }
    for s in listChunks(dir) {
        if s >= end || s &+ Int64(tier.chunkSecs) <= res.start { continue }
        guard let data = try? readChunk(dir, s), var cr = try? ChunkReader(data) else { continue }
        if cr.start > SANE_TIME || cr.start < -SANE_TIME { continue }
        let slots = Int(cr.slots)
        while let e = try? cr.next() {
            guard let si = index[e.name] else { continue }
            if (try? cr.decode(e, &cols, &u)) == nil { continue }
            if res.series[si].scale == 0 { res.series[si].scale = e.scale }
            let to = res.series[si].scale
            let step = Int64(res.step)
            for i in 0..<slots {
                let t = cr.start + Int64(i) * Int64(cr.interval)
                if t < res.start || t >= end { continue }
                let b = Int((t - res.start) / step)
                if cr.kind == .raw {
                    let v = cols[i]
                    if v != MISSING { res.series[si].aggs[b].addRaw(rescale(v, e.scale, to)) }
                } else {
                    let n = cols[COL_N * slots + i]
                    if n == MISSING || n <= 0 { continue }
                    res.series[si].aggs[b].addRollup(n, rescale(cols[COL_MIN * slots + i], e.scale, to),
                                                     rescale(cols[COL_AVG * slots + i], e.scale, to),
                                                     rescale(cols[COL_MAX * slots + i], e.scale, to))
                }
            }
        }
    }
}

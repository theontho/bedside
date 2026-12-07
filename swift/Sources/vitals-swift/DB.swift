// Live time-series database: the open raw chunk in memory, an append-only WAL
// for crash safety, hourly sealing into chunk files, rollups and retention.

@inline(__always) private func clampI32(_ v: Int64) -> Int64 {
    min(max(v, Int64(Int32.min) + 1), Int64(Int32.max))
}

final class DB {
    let root: String
    let tiers: Tiers
    let interval: UInt32
    var openStart: Int64 = 0
    let slots: UInt32
    /// Per registry id: open-chunk column (allocated on first value).
    var cols: [[Int32]?] = []
    let scratch = Scratch()
    var walFd: Int32 = -1
    var walBuf: [UInt8] = []
    var walDefined = 0
    var walPrev: [Int64] = []
    var lastSyncNs: UInt64 = 0
    var syncEveryNs: UInt64 = 5_000_000_000
    var walBytes: UInt64 = 0
    /// Unix time of the last sample appended.
    var lastT: Int64 = 0
    var sealed: UInt64 = 0
    var quiet = false
    private var rec: [UInt8] = []

    init(_ root: String, _ tiers: Tiers) throws {
        try mkdirp(root)
        try mkdirp(joinPath(root, "raw"))
        self.root = root
        self.tiers = tiers
        interval = tiers.raw.interval
        slots = tiers.raw.slots
    }

    deinit {
        if walFd >= 0 { closeFd(walFd) }
    }

    var walPath: String { joinPath(root, "wal") }

    // ------------------------------------------------------------ open chunk

    private func put(_ id: Int, _ slot: Int, _ v: Int64) {
        if cols.count <= id { cols.append(contentsOf: repeatElement(nil, count: id + 1 - cols.count)) }
        if cols[id] == nil { cols[id] = [Int32](repeating: NONE32, count: Int(slots)) }
        cols[id]![slot] = Int32(clampI32(v))
    }

    /// Value of series `id` at the slot for time t, or MISSING.
    func valueAt(_ id: Int, _ t: Int64) -> Int64 {
        guard id < cols.count, let c = cols[id], t >= openStart else { return MISSING }
        let slot = Int((t - openStart) / Int64(interval))
        guard slot < c.count, c[slot] != NONE32 else { return MISSING }
        return Int64(c[slot])
    }

    private func clearOpen() {
        for i in cols.indices { cols[i] = nil }
    }

    // ------------------------------------------------------------ WAL

    private func walRecord(_ payload: [UInt8]) {
        walBuf.u32le(UInt32(payload.count))
        walBuf.u32le(crc32(payload))
        walBuf.append(contentsOf: payload)
    }

    private func walHeader() {
        var p: [UInt8] = [UInt8(ascii: "H")]
        p.i64le(openStart)
        p.u32le(interval)
        walRecord(p)
        walDefined = 0
        walPrev.removeAll()
    }

    private func walSample(_ reg: Registry, _ slot: Int, _ vals: [Int64]) {
        // definitions for new series first
        while walDefined < vals.count {
            let id = walDefined
            let s = reg[id]
            rec.removeAll(keepingCapacity: true)
            rec.append(UInt8(ascii: "D"))
            rec.varint(id)
            rec.varint(UInt64(s.scale))
            rec.vstr(s.name)
            walRecord(rec)
            walDefined += 1
            walPrev.append(0)
        }
        rec.removeAll(keepingCapacity: true)
        rec.append(UInt8(ascii: "S"))
        rec.varint(slot)
        rec.varint(vals.count)
        for (i, v) in vals.enumerated() {
            if v == MISSING {
                rec.varint(0)
            } else {
                let cv = clampI32(v)
                rec.varint(zigzag(cv - walPrev[i]) + 1)
                walPrev[i] = cv
            }
        }
        walRecord(rec)
    }

    /// Write buffered WAL records and fsync.
    func sync() {
        if walBuf.isEmpty || walFd < 0 { return }
        if !writeAll(walFd, walBuf) {
            elog("WAL write failed: \(VError.last)")
            return
        }
        #if os(Linux)
        fdatasync(walFd)
        #else
        fsync(walFd)
        #endif
        walBytes += UInt64(walBuf.count)
        walBuf.removeAll(keepingCapacity: true)
    }

    private func walReset() throws {
        if walFd >= 0 { closeFd(walFd) }
        walFd = open(walPath, O_WRONLY | O_APPEND | O_CREAT | O_TRUNC | O_CLOEXEC, 0o600)
        if walFd < 0 { throw VError.last }
        walBuf.removeAll(keepingCapacity: true)
        walBytes = 0
        walHeader()
    }

    /// Recover the open chunk from the WAL (tolerating a torn tail), then start
    /// a fresh WAL. A stale chunk (not the current hour) is sealed right away.
    func recover(_ reg: Registry, _ now: Int64) throws {
        let data: [UInt8]
        do {
            data = try readFile(walPath, max: 1 << 30)
        } catch let e as VError where e == VError.notFound {
            openStart = tiers.raw.chunkStart(now)
            try walReset()
            return
        }
        let res = replay(reg, data)
        if res.ok {
            let chunk = joinPath(joinPath(root, "raw"), chunkName(openStart))
            if fileExists(chunk) {
                // sealed but not truncated before a crash: the chunk file is complete
                clearOpen()
                openStart = tiers.raw.chunkStart(now)
            } else if openStart &+ Int64(tiers.raw.chunkSecs) <= now {
                try sealOpen(reg)
                openStart = tiers.raw.chunkStart(now)
            }
            if res.torn && !quiet { elog("WAL: dropped torn tail after \(res.samples) samples") }
        } else {
            clearOpen()
            openStart = tiers.raw.chunkStart(now)
        }
        // rewrite the WAL with the recovered open chunk under current ids
        try walReset()
        rewriteWal(reg)
        sync()
    }

    private func replay(_ reg: Registry, _ data: [UInt8]) -> (ok: Bool, torn: Bool, samples: Int) {
        var r = Reader(data)
        var map: [Int] = [] // wal id -> registry id
        var prev: [Int64] = []
        var haveHeader = false
        var samples = 0
        while r.rest > 0 {
            if r.rest < 8 { return (haveHeader, true, samples) }
            let len = Int(try! r.u32le())
            let crc = try! r.u32le()
            if len > r.rest { return (haveHeader, true, samples) }
            let range = try! r.take(len)
            if len == 0 || crc32(data[range]) != crc { return (haveHeader, true, samples) }
            var pr = Reader(data, from: range.lowerBound, to: range.upperBound)
            switch try! pr.byte() {
            case UInt8(ascii: "H"):
                guard let start = try? pr.i64le(), let iv = try? pr.u32le() else { return (false, true, 0) }
                if iv != interval { return (false, false, 0) }
                // an absurd start would overflow slot arithmetic later
                if start > SANE_TIME || start < -SANE_TIME { return (false, false, 0) }
                openStart = start
                haveHeader = true
            case UInt8(ascii: "D"):
                guard let id = try? pr.varint(), let scale = try? pr.varint(), let name = try? pr.vstring() else { return (haveHeader, false, samples) }
                if id != UInt64(map.count) { return (haveHeader, false, samples) }
                map.append(reg.add(name, UInt32(min(max(scale, 1), 1 << 30))))
                prev.append(0)
                continue
            case UInt8(ascii: "S"):
                if !haveHeader { return (haveHeader, false, samples) }
                guard let slot = try? pr.varint(), let n = try? pr.varint() else { return (haveHeader, false, samples) }
                if slot >= UInt64(slots) || n > UInt64(map.count) { return (haveHeader, false, samples) }
                for i in 0..<Int(n) {
                    guard let x = try? pr.varint() else { break }
                    if x == 0 { continue }
                    // wrapping: a CRC-valid but nonsensical record must not abort recovery
                    prev[i] = prev[i] &+ unzigzag(x - 1)
                    put(map[i], Int(slot), prev[i])
                }
                samples += 1
                lastT = openStart + Int64(slot) * Int64(interval)
                continue
            default:
                return (haveHeader, false, samples)
            }
        }
        return (haveHeader, false, samples)
    }

    private func rewriteWal(_ reg: Registry) {
        let nreg = reg.count
        var vals = [Int64](repeating: MISSING, count: nreg)
        for slot in 0..<Int(slots) {
            var any = false
            for id in 0..<nreg {
                vals[id] = MISSING
                if id < cols.count, let c = cols[id], c[slot] != NONE32 {
                    vals[id] = Int64(c[slot])
                    any = true
                }
            }
            if any { walSample(reg, slot, vals) }
        }
    }

    // ------------------------------------------------------------ append / seal

    /// Append a sample (values indexed by registry id) at unix time t.
    func append(_ reg: Registry, _ t: Int64, _ vals: [Int64]) throws {
        if walFd < 0 { try recover(reg, t) }
        if t < openStart { return } // clock went backwards; drop
        if t >= openStart + Int64(tiers.raw.chunkSecs) {
            try sealOpen(reg)
            openStart = tiers.raw.chunkStart(t)
            try walReset()
        }
        let slot = Int((t - openStart) / Int64(interval))
        for (id, v) in vals.enumerated() where v != MISSING { put(id, slot, v) }
        walSample(reg, slot, vals)
        lastT = t
        let mono = monoNs()
        if mono &- lastSyncNs >= syncEveryNs {
            sync()
            lastSyncNs = mono
        }
    }

    /// Encode the open chunk to raw/<start>.vch, update rollups, apply retention.
    func sealOpen(_ reg: Registry) throws {
        if cols.allSatisfy({ $0 == nil }) { return }
        var w = ChunkWriter(.raw, start: openStart, interval: interval, slots: slots)
        var raws: [RawSeries] = []
        for (id, c) in cols.enumerated() {
            guard let c = c, id < reg.count else { continue }
            let v64 = c.map { $0 == NONE32 ? MISSING : Int64($0) }
            let s = reg[id]
            try w.addSeries(scratch, s.name, s.scale, v64, slots: Int(slots))
            raws.append(RawSeries(name: s.name, scale: s.scale, vals: v64))
        }
        try writeAtomic(joinPath(root, "raw"), chunkName(openStart), w.finish())
        for tier in tiers.rollups {
            do {
                try rollupInto(scratch, root, tier, openStart, interval, raws)
            } catch {
                elog("rollup \(tier.name) failed: \(error)")
            }
        }
        clearOpen()
        sealed += 1
        retention(now())
    }

    func retention(_ now: Int64) {
        for t in tiers.all { applyRetention(root, t, now) }
    }

    /// Flush (the open chunk stays in the WAL for the next start).
    func close() { sync() }

    // ------------------------------------------------------------ queries

    /// Range query across files of the chosen tier plus the open chunk.
    func query(_ reg: Registry, _ names: [String], _ start: Int64, _ end: Int64, _ step: UInt32) -> QueryResult {
        let tier = pickTier(tiers, start, step, now())
        var res = QueryResult(names, start, end, step, tier.name)
        queryFiles(root, tier, &res)
        // neither the raw nor the rollup files hold the open hour
        for si in res.series.indices {
            guard let id = reg.find(res.series[si].name), id < cols.count, let c = cols[id] else { continue }
            res.addRawSlots(si, openStart, interval, c, reg[id].scale)
        }
        return res
    }
}

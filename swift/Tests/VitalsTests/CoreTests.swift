import XCTest
@testable import vitals_swift

/// A fresh directory under $TMPDIR for one test.
func tmpRoot(_ tag: String) -> String {
    let base = getenvStr("TMPDIR") ?? "/tmp"
    let dir = joinPath(base, "vitals-swift-test-\(tag)-\(getpid())-\(nowNs())")
    try? mkdirp(dir)
    return dir
}

final class CodecTests: XCTestCase {
    func testZigzag() {
        for c: Int64 in [0, 1, -1, 2, -2, .max, .min + 1, .min] { XCTAssertEqual(c, unzigzag(zigzag(c))) }
        XCTAssertEqual(zigzag(-1), 1)
        XCTAssertEqual(zigzag(1), 2)
    }

    func testVarint() throws {
        var b: [UInt8] = []
        let cases: [UInt64] = [0, 1, 127, 128, 300, 1 << 35, .max]
        for c in cases { b.varint(c) }
        var r = Reader(b)
        for c in cases { XCTAssertEqual(c, try r.varint()) }
        XCTAssertThrowsError(try r.varint())
    }

    func testSimple8b() throws {
        var rng = Rng(1)
        let vals: [UInt64] = (0..<1000).map { i in i % 97 < 50 ? 0 : rng.next() >> (4 + rng.below(60)) }
        var b: [UInt8] = []
        let n = simple8bEncode(&b, vals)
        var out = [UInt64](repeating: 0, count: 1000)
        var r = Reader(b)
        try simple8bDecode(&r, n, &out, at: 0, count: 1000)
        XCTAssertEqual(vals, out)
    }

    @discardableResult
    func roundTrip(_ c: [Int64]) throws -> Int {
        let s = Scratch()
        var out: [UInt8] = []
        try encodeColumn(s, &out, c)
        var r = Reader(out)
        var back = [Int64](repeating: 0, count: c.count)
        var u: [UInt64] = []
        try decodeColumn(&r, &back, at: 0, n: c.count, &u)
        XCTAssertEqual(c, back)
        XCTAssertEqual(r.pos, out.count)
        return out.count
    }

    func testColumnModes() throws {
        XCTAssertLessThan(try roundTrip([Int64](repeating: 42, count: 3600)), 10)
        XCTAssertLessThan(try roundTrip([Int64](repeating: MISSING, count: 3600)), 6)
        XCTAssertLessThan(try roundTrip((0..<3600).map { Int64($0) * 7 + 1000 }), 150)
        try roundTrip((0..<3600).map { $0 % 600 < 30 ? MISSING : Int64($0 % 17) })
        try roundTrip([5])
        try roundTrip([5, -9])
        try roundTrip([MISSING, 3])
        try roundTrip([Int64(Int32.max), Int64(Int32.min), 0, Int64(Int32.max)])
    }

    func testColumnFuzz() throws {
        var rng = Rng(0xC0FFEE)
        for _ in 0..<400 {
            let n = 1 + Int(rng.below(4000))
            let style = rng.below(5)
            let amp = Int64(1) << Int64(rng.below(40))
            func range(_ lo: Int64, _ hi: Int64) -> Int64 { lo &+ Int64(bitPattern: rng.below(UInt64(bitPattern: hi &- lo) &+ 1)) }
            var x = range(-amp, amp)
            var c: [Int64] = []
            for _ in 0..<n {
                switch style {
                case 0: x = range(-amp, amp)
                case 1: x &+= range(-3, 3)
                case 2: x &+= 5
                case 3: x = rng.below(2) == 0 ? 0 : amp
                default: x = range(Int64(Int32.min), Int64(Int32.max))
                }
                c.append(rng.below(100) < 3 ? MISSING : x)
            }
            try roundTrip(c)
        }
    }

    func testDecodeGarbageNeverTraps() {
        var rng = Rng(7)
        var u: [UInt64] = []
        for _ in 0..<5000 {
            let bytes = (0..<Int(rng.below(256))).map { _ in UInt8(truncatingIfNeeded: rng.next()) }
            let m = 1 + Int(rng.below(500))
            var out = [Int64](repeating: 0, count: m)
            var r = Reader(bytes)
            _ = try? decodeColumn(&r, &out, at: 0, n: m, &u)
        }
    }
}

final class StoreTests: XCTestCase {
    func testChunkRoundTripAndCrc() throws {
        let s = Scratch()
        var w = ChunkWriter(.raw, start: 3600, interval: 1, slots: 3600)
        let a = (0..<3600).map { Int64($0 % 100) }
        var b = [Int64](repeating: MISSING, count: 3600)
        b[5] = -7
        try w.addSeries(s, "cpu", 10, a, slots: 3600)
        try w.addSeries(s, "n.eth0.rx", 1, b, slots: 3600)
        let data = w.finish()
        var cr = try ChunkReader(data)
        XCTAssertEqual(cr.nseries, 2)
        var out: [Int64] = []
        var u: [UInt64] = []
        let e1 = try XCTUnwrap(try cr.next())
        XCTAssertEqual(e1.name, "cpu")
        XCTAssertEqual(e1.scale, 10)
        try cr.decode(e1, &out, &u)
        XCTAssertEqual(Array(out.prefix(3600)), a)
        let e2 = try XCTUnwrap(try cr.next())
        try cr.decode(e2, &out, &u)
        XCTAssertEqual(Array(out.prefix(3600)), b)
        XCTAssertNil(try cr.next())
        var copy = data
        copy[40] ^= 0x10
        XCTAssertThrowsError(try ChunkReader(copy))
    }

    func testBatchChangesNothingUntilFlush() throws {
        let root = tmpRoot("batch")
        let ref = tmpRoot("batchref")
        defer { removeTree(root); removeTree(ref) }
        let s = Scratch()
        let tiers = Tiers()
        let day: Int64 = 1_796_515_200
        let raw = [RawSeries(name: "x", scale: 1, vals: (0..<3600).map { Int64($0) })]
        for k: Int64 in 0..<2 {
            try rollupInto(s, ref, tiers.m1, day + k * 3600, 1, raw)
            try rollupInto(s, ref, tiers.m15, day + k * 3600, 1, raw)
        }
        let final = joinPath(root, "1m/\(day).vch"), tmp = joinPath(root, "1m/.tmp-\(day).vch")
        // dropped without a flush: no chunk, no temp file left
        var b = Batch(root)
        try rollupInto(s, root, tiers.m1, day, 1, raw, b)
        XCTAssertFalse(fileExists(final))
        XCTAssertTrue(fileExists(tmp))
        b.discard()
        XCTAssertFalse(fileExists(tmp))
        b = Batch(root)
        for k: Int64 in 0..<2 {
            try rollupInto(s, root, tiers.m1, day + k * 3600, 1, raw, b)
            try rollupInto(s, root, tiers.m15, day + k * 3600, 1, raw, b)
        }
        XCTAssertEqual(b.pending.count, 2) // one file per tier, rewritten
        XCTAssertFalse(fileExists(final))
        try b.flush()
        XCTAssertEqual(b.pending.count, 0)
        for tier in [tiers.m1, tiers.m15] {
            let cs = tier.chunkStart(day)
            XCTAssertEqual(try readChunk(tierDir(root, tier.name), cs), try readChunk(tierDir(ref, tier.name), cs))
        }
    }

    func testRollupsAndQuery() throws {
        let root = tmpRoot("rollup")
        defer { removeTree(root) }
        let s = Scratch()
        let tiers = Tiers()
        let day: Int64 = 1_796_515_200
        let ramp = (0..<3600).map { Int64($0) }
        try rollupInto(s, root, tiers.m1, day, 1, [RawSeries(name: "x", scale: 1, vals: ramp)])
        try rollupInto(s, root, tiers.m15, day, 1, [RawSeries(name: "x", scale: 1, vals: ramp)])
        let gap = (0..<3600).map { $0 < 600 ? MISSING : 50 }
        try rollupInto(s, root, tiers.m1, day + 3600, 1, [RawSeries(name: "x", scale: 1, vals: gap), RawSeries(name: "y", scale: 10, vals: gap)])
        var res = QueryResult(["x", "y", "z"], day, day + 7200, 60, "1m")
        queryFiles(root, tiers.m1, &res)
        let x = try XCTUnwrap(res.find("x"))
        XCTAssertEqual(x.aggs[0].n, 60)
        XCTAssertEqual(x.aggs[0].min, 0)
        XCTAssertEqual(x.aggs[0].max, 59)
        XCTAssertEqual(x.aggs[0].avg!, 29.5, accuracy: 0.51)
        XCTAssertEqual(x.aggs[60].n, 0)
        XCTAssertEqual(x.aggs[70].min, 50)
        let y = try XCTUnwrap(res.find("y"))
        XCTAssertEqual(y.scale, 10)
        XCTAssertEqual(y.aggs[0].n, 0)
        XCTAssertEqual(y.aggs[100].n, 60)
        XCTAssertEqual(res.find("z")!.aggs[0].n, 0)
        var r2 = QueryResult(["x"], day, day + 3600, 3600, "15m")
        queryFiles(root, tiers.m15, &r2)
        XCTAssertEqual(r2.series[0].aggs[0].n, 3600)
        XCTAssertEqual(r2.series[0].aggs[0].max, 3599)
        XCTAssertEqual(r2.series[0].aggs[0].avg!, 1799.5, accuracy: 0.6)
        var t2 = tiers.m1
        t2.retention = 86400
        XCTAssertEqual(applyRetention(root, t2, day + 86400 + 100), 0)
        XCTAssertEqual(applyRetention(root, t2, day + 2 * 86400 + 100), 1)
    }

    func testPickTier() {
        let t = Tiers()
        let now: Int64 = 1_800_000_000
        XCTAssertEqual(pickTier(t, now - 3600, 1, now).name, "raw")
        XCTAssertEqual(pickTier(t, now - 86400, 120, now).name, "1m")
        XCTAssertEqual(pickTier(t, now - 40 * 86400, 1, now).name, "1m")
        XCTAssertEqual(pickTier(t, now - 30 * 86400, 3600, now).name, "15m")
        // extreme inputs must not trap
        _ = pickTier(t, .min, .max, .max)
        _ = QueryResult(["a"], .min, .max, 1, "raw").nb
    }

    func testMergeBuckets() throws {
        let root = tmpRoot("merge")
        defer { removeTree(root) }
        let start: Int64 = 1_796_601_600
        var n = [Int64](repeating: 60, count: 30)
        n[5] = 0
        let bs = BucketSeries(name: "cpu", scale: 10, start: start, interval: 60, n: n,
                              min: (0..<30).map { Int64($0) }, avg: (0..<30).map { 10 + Int64($0) }, max: (0..<30).map { 100 + Int64($0) })
        try mergeBuckets(Scratch(), root, Tiers().m15, [bs])
        var res = QueryResult(["cpu"], start, start + 1800, 900, "15m")
        queryFiles(root, Tiers().m15, &res)
        let s = try XCTUnwrap(res.find("cpu"))
        XCTAssertEqual(s.aggs[0].n, 14 * 60)
        XCTAssertEqual(s.aggs[0].min, 0)
        XCTAssertEqual(s.aggs[0].max, 114)
        XCTAssertEqual(s.aggs[1].n, 15 * 60)
    }

    func testRescaleSaturates() {
        XCTAssertEqual(rescale(731, 10, 1), 73)
        XCTAssertEqual(rescale(.max, 1, 1000), .max)
        XCTAssertEqual(rescale(.min, 1, 1000), .min)
    }
}

final class DBTests: XCTestCase {
    func testAppendRecoverTornTailSeal() throws {
        let root = tmpRoot("db")
        defer { removeTree(root) }
        let hour: Int64 = 1_796_594_400
        do {
            let reg = Registry()
            let db = try DB(root, Tiers())
            db.quiet = true
            try db.recover(reg, hour + 10)
            _ = reg.add("cpu", 10)
            _ = reg.add("mem.used", 1)
            for t in (hour + 10)..<(hour + 110) { try db.append(reg, t, [(t % 7) * 10, 1000 + t % 3]) }
            db.sync()
            let fd = open(db.walPath, O_WRONLY | O_APPEND)
            _ = writeAll(fd, [50, 0, 0, 0, 1, 2] as [UInt8])
            closeFd(fd)
        }
        do {
            let reg = Registry()
            _ = reg.add("mem.used", 1)
            let db = try DB(root, Tiers())
            db.quiet = true
            try db.recover(reg, hour + 200)
            let cpu = try XCTUnwrap(reg.find("cpu"))
            let mem = try XCTUnwrap(reg.find("mem.used"))
            XCTAssertEqual(db.valueAt(cpu, hour + 50), ((hour + 50) % 7) * 10)
            XCTAssertEqual(db.valueAt(mem, hour + 109), 1000 + (hour + 109) % 3)
            XCTAssertEqual(db.valueAt(mem, hour + 110), MISSING)
            var vals: [Int64] = [5, MISSING]
            vals[mem] = 7
            vals[cpu] = 3
            try db.append(reg, hour + 200, vals)
            try db.append(reg, hour + 3605, vals)
            let q = db.query(reg, ["cpu", "mem.used"], hour, hour + 7200, 60)
            XCTAssertEqual(q.tier, "1m")
            XCTAssertEqual(q.find("cpu")!.aggs[1].n, 50)
            XCTAssertEqual(q.find("cpu")!.aggs[60].n, 1)
            let r = db.query(reg, ["cpu"], hour, hour + 7200, 1)
            XCTAssertEqual(r.tier, "raw")
            XCTAssertEqual(r.series[0].aggs[200].min, 3)
            db.close()
        }
        do {
            let reg = Registry()
            let db = try DB(root, Tiers())
            db.quiet = true
            try db.recover(reg, hour + 3700)
            XCTAssertEqual(db.valueAt(reg.find("cpu")!, hour + 3605), 3)
            db.sync()
        }
        do {
            let reg = Registry()
            let db = try DB(root, Tiers())
            db.quiet = true
            try db.recover(reg, hour + 4 * 3600)
            XCTAssertEqual(listChunks(tierDir(root, "raw")), [hour, hour + 3600])
        }
    }

    func testWalGarbageTolerated() throws {
        let root = tmpRoot("walfuzz")
        defer { removeTree(root) }
        var rng = Rng(99)
        for _ in 0..<50 {
            let reg = Registry()
            let db = try DB(root, Tiers())
            db.quiet = true
            let junk = (0..<Int(rng.below(300))).map { _ in UInt8(truncatingIfNeeded: rng.next()) }
            try writeAtomic(root, "wal", junk)
            try db.recover(reg, 1_796_594_400 + 5)
        }
    }

    func testWalOverflowingDeltas() throws {
        let root = tmpRoot("waloverflow")
        defer { removeTree(root) }
        let now: Int64 = 1_796_594_400 + 5
        var wal: [UInt8] = []
        func rec(_ p: [UInt8]) {
            wal.u32le(UInt32(p.count))
            wal.u32le(crc32(p))
            wal.append(contentsOf: p)
        }
        var p: [UInt8] = [UInt8(ascii: "H")]
        p.i64le(Tiers().raw.chunkStart(now))
        p.u32le(Tiers().raw.interval)
        rec(p)
        p = [UInt8(ascii: "D")]
        p.varint(0)
        p.varint(1)
        p.vstr("x")
        rec(p)
        for slot in 0..<3 {
            p = [UInt8(ascii: "S")]
            p.varint(UInt64(slot))
            p.varint(1)
            p.varint(UInt64.max - 1)
            rec(p)
        }
        try writeAtomic(root, "wal", wal)
        let db = try DB(root, Tiers())
        db.quiet = true
        try db.recover(Registry(), now)
        // a header far outside sane time is rejected, not trapped on
        wal = []
        p = [UInt8(ascii: "H")]
        p.i64le(.max - 5)
        p.u32le(1)
        rec(p)
        try writeAtomic(root, "wal", wal)
        let db2 = try DB(root, Tiers())
        db2.quiet = true
        try db2.recover(Registry(), now)
    }
}

final class MiscTests: XCTestCase {
    func testZigFloatFormatting() {
        let cases: [(Double, Int, String)] = [
            (1.25, 1, "1.3"), (1.45, 1, "1.5"), (42.5, 0, "43"), (0.5, 0, "1"), (0.04, 1, "0.0"), (9.96, 1, "10.0"),
            (99.5, 0, "100"), (0.0, 2, "0.00"), (-1.25, 1, "-1.3"), (1234.5678, 2, "1234.57"), (0.0005, 3, "0.001"), (3.0, 0, "3"),
            (1e-9, 2, "0.00"), (12345678.0, 0, "12345678"),
        ]
        for (v, p, want) in cases { XCTAssertEqual(zf(v, p), want, "\(v) .\(p)") }
        XCTAssertEqual(zf(0.1), "0.1")
        XCTAssertEqual(zf(25), "25")
    }

    func testConfigParse() throws {
        var cfg = Config()
        try applyConfig(&cfg, """
        # vitals config
        price_per_kwh = 0.55   # USD
        baseline_watts = 25
        style = "btop"
        mem_graphs = "split"
        [retention]
        raw = "14d"
        1m = 365
        [cache]
        ttl = "10m"
        [api]
        listen = ["100.64.0.1:7777", "127.0.0.1:7778"]
        [hosts]
        gpu-box = "100.64.0.1:7777"
        nas = "nas.example:7777"
        [plug]
        type = "shelly"
        url = "http://192.0.2.10"
        """)
        XCTAssertEqual(cfg.pricePerKwh, 0.55)
        XCTAssertEqual(cfg.baselineWatts, 25)
        XCTAssertEqual(cfg.style, "btop")
        XCTAssertEqual(cfg.memGraphs, "split")
        XCTAssertEqual(cfg.cacheTtl, 600)
        XCTAssertEqual(cfg.tiers.raw.retention, 14 * 86400)
        XCTAssertEqual(cfg.tiers.m1.retention, 365 * 86400)
        XCTAssertEqual(cfg.listen, ["100.64.0.1:7777", "127.0.0.1:7778"])
        XCTAssertEqual(cfg.hosts.count, 2)
        XCTAssertEqual(cfg.hosts[1].name, "nas")
        XCTAssertEqual(cfg.plug.kind, "shelly")
        var bad = Config()
        XCTAssertThrowsError(try applyConfig(&bad, "nonsense line"))
    }

    func testConfigNumbersSaturate() throws {
        var cfg = Config()
        try applyConfig(&cfg, "interval = 1e30\nfsync_seconds = nan\n[retention]\nraw = 999999999y\n1m = -106751991167300\n[plug]\nchannel = -3\ninterval = inf")
        XCTAssertEqual(cfg.interval, 3600)
        XCTAssertEqual(cfg.fsyncSeconds, 1)
        XCTAssertEqual(cfg.plug.channel, 0)
        XCTAssertEqual(cfg.plug.interval, .max)
        XCTAssertEqual(cfg.tiers.m1.retention, 0)
        XCTAssertThrowsError(try applyConfig(&cfg, "[retention]\nraw = 999999999999999999"))
        try applyConfig(&cfg, "interval = 2.5\nfsync_seconds = 1e10")
        XCTAssertEqual(cfg.interval, 2)
        XCTAssertEqual(cfg.fsyncSeconds, .max)
    }

    func testJson() throws {
        let j = try JSON.parse(#"{"a": [1, 2.5, "xé\n"], "b": true, "c": null}"#)
        XCTAssertEqual(j["a"]?.array?.count, 3)
        XCTAssertEqual(j["a"]?.array?[1].number, 2.5)
        XCTAssertEqual(j["a"]?.array?[2].string, "x\u{e9}\n")
        XCTAssertEqual(j["b"]?.bool, true)
        XCTAssertEqual(jsonQuote("a\"b\\\n"), #""a\"b\\\n""#)
        for bad in ["{", "[1,", "\"\\u12", "tru", "{\"a\" 1}", String(repeating: "[", count: 100_000)] {
            XCTAssertThrowsError(try JSON.parse(bad), bad.prefix(20).description)
        }
    }

    func testDurations() {
        XCTAssertEqual(parseDuration("90s"), 90)
        XCTAssertEqual(parseDuration("15m"), 900)
        XCTAssertEqual(parseDuration("2h"), 7200)
        XCTAssertEqual(parseDuration("30d"), 30 * 86400)
    }

    func testXzAndImportParse() throws {
        // xz of "hello hello hello\n" (python: lzma.compress(b"hello hello hello\n"))
        XCTAssertThrowsError(try xzDecode([0xFD, 0x37, 0x7A, 0x58, 0x5A, 0, 0, 1, 0, 0, 0, 0]))
        let archive = "#ht1 host=gpu-box os=Linux interval=1\n#meta {}\n#cols t,cpu/10,mused\n#rows 3\n1796600000,1,1\n455,,5\n20000,0,-100\n"
        let t = try parseTable(archive, true)
        XCTAssertEqual(t.host, "gpu-box")
        XCTAssertEqual(t.segments[0].rows, 3)
        XCTAssertEqual(t.segments[0].cols[0][2], 1_796_600_002)
        XCTAssertEqual(t.segments[0].cols[1][1], MISSING)
        XCTAssertEqual(t.segments[0].cols[1][2], 460)
        XCTAssertEqual(t.segments[0].cols[2][2], 19900)
        let csv = "#ht1 host=gpu-box\n#cols t,cpu/10,load1/100\n1796600000,455,120\n1796600001,,130\n1796600002,44"
        let c = try parseTable(csv, false)
        XCTAssertEqual(c.segments[0].rows, 2)
        XCTAssertEqual(c.segments[0].cols[1][1], MISSING)
        // overflowing deltas are rejected, not trapped on
        XCTAssertThrowsError(try parseTable("#cols t\n#rows 2\n9223372036854775807,1\n", true))
        XCTAssertThrowsError(try parseTable("#cols t,cpu/10\n#rows 2\n-9000000000000000000,1\n9000000000000000000,1\n", true))
        XCTAssertThrowsError(try parseTable("#cols t,cpu/10\n#rows 2\n,1\n1,1\n", true))
        XCTAssertThrowsError(try parseTable("#cols t,cpu/10\n9000000000000000000,5\n", false))
        XCTAssertEqual(monthName(.max), "9999-12")
        let io = try XCTUnwrap(mapName("st.iof"))
        XCTAssertEqual(io.name, "psi.io.f")
        XCTAssertEqual(htConvert(250, 1, io), 25)
        XCTAssertEqual(htConvert(731, 10, mapName("t.cpu")!), 73)
        XCTAssertEqual(mapName("cbusy")!.name, "ht.cbusy")
        XCTAssertNil(mapName("psi.cpu"))
        XCTAssertEqual(mapName("nic")!.name, "cpu.nice")
        XCTAssertEqual(htConvert(.max, 1, HTTarget(name: "x", scale: 1000)), .max)
    }
}

final class SigpipeTests: XCTestCase {
    /// Regression (Z1): the TUI died of SIGPIPE when the daemon closed first.
    func testSendToAClosedDaemonMarksTheConnectionLost() throws {
        signal(SIGPIPE, SIG_IGN)
        var fds: [Int32] = [0, 0]
        #if os(Linux)
        let stream = Int32(SOCK_STREAM.rawValue)
        #else
        let stream = SOCK_STREAM
        #endif
        XCTAssertEqual(socketpair(AF_UNIX, stream, 0, &fds), 0)
        close(fds[1])
        let cn = Conn(fd: fds[0])
        XCTAssertThrowsError(try cn.send([1, 0, 0, 0, 0x69]))
        XCTAssertTrue(cn.broken)
    }
}

final class ConfigErrorTests: XCTestCase {
    /// Regression (S1): a missing --config said FileNotFound; Zig says NotFound
    /// (and Access, or Sys for anything else, as its sys.readFileAlloc).
    func testConfigReadErrorsUseZigNames() {
        XCTAssertThrowsError(try loadConfig("/nonexistent/vitals/config.toml")) { e in
            XCTAssertEqual((e as? VError)?.name, "NotFound")
        }
        XCTAssertThrowsError(try loadConfig("/")) { e in
            XCTAssertEqual((e as? VError)?.name, "Sys")
        }
    }
}

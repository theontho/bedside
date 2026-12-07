import XCTest
@testable import vitals_swift

/// The Zig fix-up round 3 (parity/REPORT.md, "Fixes on branch zig-fixes3"),
/// copied: the same tests as the Zig twin's.
final class Fixes3Tests: XCTestCase {
    func testScanPeriodIs2sUpToAbout1000Processes4sAboveWithHysteresis() {
        let S = PROC_PERIOD_SMALL_NS, L = PROC_PERIOD_LARGE_NS
        XCTAssertEqual(nextProcPeriod(S, 0), S)
        XCTAssertEqual(nextProcPeriod(S, 1100), S)
        XCTAssertEqual(nextProcPeriod(S, 1101), L)
        XCTAssertEqual(nextProcPeriod(L, 1101), L)
        XCTAssertEqual(nextProcPeriod(L, 1000), L) // between: no flapping
        XCTAssertEqual(nextProcPeriod(L, 900), L)
        XCTAssertEqual(nextProcPeriod(L, 899), S)
        XCTAssertEqual(nextProcPeriod(S, 1000), S)
        var m = PowerMean()
        XCTAssertEqual(m.take(7), 7)
        XCTAssertNil(m.take(nil))
        m.add(10)
        m.add(nil)
        m.add(Double.nan)
        m.add(20)
        XCTAssertEqual(m.take(99), 15)
        XCTAssertEqual(m.take(99), 99) // cleared
    }

    func testPHeaderCarriesInterval() {
        let text = Array("sort=mem\nkeys=cpu,mem,disk,energy\nenergy=est\nprocs=412\nunreadable=3\nwindow=1.00\ninterval=4\nfuture=ignored\n\n".utf8)
        let (h, _) = parseProcs(text, 4)
        XCTAssertEqual(h.interval, 4)
        XCTAssertEqual(h.procs, 412)
        let (h2, _) = parseProcs(Array("sort=cpu\nwindow=1.00\n\n".utf8), 4)
        XCTAssertEqual(h2.interval, 0) // older daemon: not sent
    }

    func unhex(_ h: String) -> [UInt8] {
        let b = Array(h.utf8)
        return stride(from: 0, to: b.count, by: 2).map { UInt8(String(decoding: b[$0..<($0 + 2)], as: UTF8.self), radix: 16)! }
    }

    func testAnLZMAChunkWhoseRangeCoderDoesNotEndAtCode0IsCorrupt() throws {
        // python lzma.compress(text, check=CHECK_CRC32, preset=0): one LZMA
        // chunk, its data at bytes 30..85
        let text = "#ht1 host=t\n#cols t,cpu/10\n#rows 4\n1796600000,1\n1,2\n1,2\n1,2\n"
        let good = unhex("fd377a585a0000016922de36020021010c0000008f98419ce0003b00365d00119a0a8310454aa1c6894a9ec32ca1cf9deaf00d6fde5965c17fa6277bb7a101c430f4502c8490f15652b9a918490d41e0041d682000000000f115ef7e00014e3c27ab13619042990d010000000001595a")
        XCTAssertEqual(String(decoding: try xzDecode(good), as: UTF8.self), text)
        // the last data byte 0x00 -> 0x01: same text, but code != 0 at the end
        var bad = good
        bad[84] ^= 0x01
        XCTAssertThrowsError(try xzDecode(bad)) { XCTAssertEqual("\($0)", "\(VError("ReadFailed"))") }
        // every one of the 440 single-bit flips of the LZMA data is rejected
        for i in 30..<85 {
            for bit in 0..<8 {
                var y = good
                y[i] ^= UInt8(1) << UInt8(bit)
                if (try? xzDecode(y)) != nil { XCTFail("flip \(i).\(bit) decoded") }
            }
        }
    }

    #if os(Linux)
    private func put(_ dir: String, _ name: String, _ text: String) {
        try? mkdirp(dir)
        let fd = open(joinPath(dir, name), O_WRONLY | O_CREAT | O_TRUNC, 0o600)
        XCTAssertGreaterThanOrEqual(fd, 0)
        let b = Array(text.utf8)
        _ = b.withUnsafeBytes { write(fd, $0.baseAddress, $0.count) }
        close(fd)
    }

    private func fakeProc(_ root: String, _ pid: Int, _ ticks: UInt64, _ start: UInt64, _ rd: UInt64) {
        let dir = joinPath(root, "\(pid)")
        put(dir, "stat", "\(pid) (x y) S 1 1 1 0 -1 0 0 0 0 0 \(ticks) 0 0 0 20 0 1 0 \(start) 100 25 0\n")
        put(dir, "io", "rchar: 1\nread_bytes: \(rd)\nwrite_bytes: 0\n")
    }

    private func fakeStatOnly(_ root: String, _ pid: Int) {
        put(joinPath(root, "\(pid)"), "stat", "\(pid) (idle) S 1 1 1 0 -1 0 0 0 0 0 5 0 0 0 20 0 1 0 \(pid) 100 25 0\n")
    }

    func testLinuxFakeProcRootPeriodFollowsTheProcessCountRatesOverElapsedTime() throws {
        let root = tmpRoot("fakeproc-period")
        defer { removeTree(root) }
        fakeProc(root, 100, 1000, 77, 0)
        fakeProc(root, 200, 500, 88, 0)
        // 1,148 idle processes: 1,150 in all
        for i in 0..<1148 { fakeStatOnly(root, 1000 + i) }
        let s = ProcScanner(root: root)
        let ms: UInt64 = 1_000_000
        XCTAssertEqual(s.periodNs, PROC_PERIOD_SMALL_NS)
        s.scan(1000 * ms, 10)
        XCTAssertEqual(s.list.count, 1150)
        // above 1,100: 4 s, but the scan after a first reading comes at 2 s
        XCTAssertEqual(s.periodNs, PROC_PERIOD_LARGE_NS)
        XCTAssertEqual(s.periodNow, PROC_PERIOD_SMALL_NS)
        XCTAssertTrue(!s.due(2900 * ms, 0) && s.due(3000 * ms, 0))
        s.scan(3000 * ms, 10)
        XCTAssertEqual(s.periodNow, PROC_PERIOD_LARGE_NS)
        XCTAssertTrue(!s.due(6900 * ms, 0) && s.due(6900 * ms, 100 * ms) && s.due(7000 * ms, 0))
        var b: [UInt8] = []
        s.write(&b, key: .cpu, n: 1, args: false)
        let (hdr, _) = parseProcs(b, 1)
        XCTAssertEqual(hdr.interval, 4)
        XCTAssertEqual(hdr.procs, 1150)

        // 100 runs 200 ticks and reads 8192 bytes in 4 s; 200 runs 200 ticks
        // too; package power over the window is 12 W: rates are per second of
        // the 4 s, not of 2 s
        fakeProc(root, 100, 1200, 77, 8192)
        fakeProc(root, 200, 700, 88, 0)
        s.scan(7000 * ms, 12)
        let p = try XCTUnwrap(s.list.first { $0.pid == 100 })
        XCTAssertEqual(s.windowS, 4, accuracy: 1e-9)
        XCTAssertEqual(try XCTUnwrap(p.cpu), 50, accuracy: 0.001)
        XCTAssertEqual(p.rd, 2048)
        XCTAssertEqual(try XCTUnwrap(p.watts), 6, accuracy: 0.001) // half the ticks
        XCTAssertEqual(try XCTUnwrap(s.list.first { $0.pid == 200 }?.watts), 6, accuracy: 0.001)
        XCTAssertEqual(s.list.first { $0.pid == 1000 }?.cpu, 0)

        // down to 950 (between the thresholds): stays at 4 s
        for i in 948..<1148 { removeTree(joinPath(root, "\(1000 + i)")) }
        s.scan(11000 * ms, 10)
        XCTAssertEqual(s.list.count, 950)
        XCTAssertEqual(s.periodNs, PROC_PERIOD_LARGE_NS)
        // below 900: back to 2 s
        for i in 848..<948 { removeTree(joinPath(root, "\(1000 + i)")) }
        s.scan(15000 * ms, 10)
        XCTAssertEqual(s.list.count, 850)
        XCTAssertEqual(s.periodNs, PROC_PERIOD_SMALL_NS)
        // up to 1,050 (between): stays at 2 s
        for i in 848..<1048 { fakeStatOnly(root, 1000 + i) }
        s.scan(17000 * ms, 10)
        XCTAssertEqual(s.list.count, 1050)
        XCTAssertEqual(s.periodNs, PROC_PERIOD_SMALL_NS)
        // a pause keeps the period (it follows the host) but needs a new window
        s.reset()
        XCTAssertTrue(s.due(17001 * ms, 0))
        XCTAssertEqual(s.periodNow, PROC_PERIOD_SMALL_NS)
    }
    #endif
}

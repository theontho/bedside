import XCTest
@testable import vitals_swift

/// The Zig fix-up round 2 (parity/REPORT.md, "Fixes on branch zig-fixes2"),
/// copied: the same tests as the Zig twin's.
final class Fixes2Tests: XCTestCase {
    func testFmtCutKeepsWhatFitsAndEndsACutTextWithAnEllipsis() {
        XCTAssertEqual(fmtCut("abc 12", 10), "abc 12")
        XCTAssertEqual(fmtCut("0123456789", 10), "0123456789") // exactly full
        XCTAssertEqual(fmtCut("0123456789a", 10), "0123456\u{2026}")
        // never inside a character: "é" (2 bytes) would straddle byte 7
        XCTAssertEqual(fmtCut("abcdef\u{e9}\u{e9}\u{e9}", 10), "abcdef\u{2026}")
        XCTAssertEqual(fmtCut("\u{20ac}\u{20ac}\u{20ac}\u{20ac}", 10), "\u{20ac}\u{20ac}\u{2026}")
        XCTAssertEqual(fmtCut("abc", 2), "a")
    }

    func testAStatusMessageTooLongForItsBufferIsCutWithAnEllipsis() {
        // as the Zig TUI's 512-byte status buffer (Z6/RC2 there)
        let st = fakeState(false)
        let addr = "/private/var/folders/xy/" + String(repeating: "d", count: 120) + "/T/vitals-parity/host-unknown/vitals.sock"
        st.status = "cannot connect to nope (\(addr)); retrying in 1s (r now)"
        XCTAssertTrue(st.status.hasPrefix("cannot connect to nope (/private"))
        XCTAssertTrue(st.status.hasSuffix("retrying in 1s (r now)")) // 191 bytes: fits
        st.status = "cannot connect to " + String(repeating: "\u{20ac}", count: 300)
        let n = st.status.utf8.count
        XCTAssertTrue(n <= statusMax && n > statusMax - 6)
        XCTAssertTrue(st.status.hasSuffix("\u{20ac}\u{2026}"))
    }

    func testFleetTopProcessNameIsCutTo32BytesOnACharacterBoundary() {
        // regression (RC1): Zig's 32-byte top_name overran for 20 × "Ä";
        // here the name was cut to 32 characters only (up to 128 bytes)
        let f = Fleet([Host(name: "local", addr: "/x")])
        let h = f.hosts[0]
        let r = { (s: String, n: Int) in String(repeating: s, count: n) }
        let cases: [(String, String)] = [
            (r("\u{c4}", 20), r("\u{c4}", 16)), // 2-byte: 32 bytes exactly
            (r("\u{20ac}", 20), r("\u{20ac}", 10)), // 3-byte: 30, not 33
            (r("\u{1f600}", 9), r("\u{1f600}", 8)), // 4-byte: 32
            (r("a", 40), r("a", 32)),
            (r("x", 31) + "\u{c4}", r("x", 31)), // a character straddling byte 32
            ("short \u{c4}", "short \u{c4}"),
        ]
        for (name, want) in cases {
            onTop(h, Array("sort=cpu\n\n1\troot\t50\t\t\t\t\t\t\t\(name)\t\n".utf8))
            XCTAssertEqual(h.topName, want)
        }
    }

    func testFleetDuplicateHostsDoNotDependOnWhichInfoFrameArrivesFirst() {
        // regression (RC3, Zig): the later entry's info arriving first left
        // both shown; a hidden host also drops its reconnect
        let hs = [Host(name: "local", addr: "/x"), Host(name: "mac", addr: "/y"), Host(name: "other", addr: "/z")]
        let names = ["host=MacBookPro\n", "host=MacBookPro\n", "host=gpu-box\n"]
        for order in [[0, 1, 2], [1, 0, 2], [2, 1, 0], [1, 2, 0]] {
            let f = Fleet(hs)
            var peers: [Int32] = []
            for h in f.hosts {
                var fds: [Int32] = [0, 0]
                XCTAssertEqual(socketpair(AF_UNIX, SOCK_STREAM_, 0, &fds), 0)
                h.established(fds[0])
                peers.append(fds[1])
            }
            defer { for p in peers { close(p) } }
            f.hosts[1].reconnectAtNs = 1
            for i in order {
                f.hosts[i].info.setText(names[i])
                f.markDups()
            }
            XCTAssertTrue(!f.hosts[0].dup && f.hosts[1].dup && !f.hosts[2].dup, "\(order)")
            XCTAssertTrue(f.hosts[1].conn == nil && f.hosts[1].reconnectAtNs == 0)
            XCTAssertTrue(f.hosts[0].conn != nil && f.hosts[2].conn != nil)
        }
    }

    func testLeavingTheBtopViewStopsTheProcessAndSensorRequests() {
        // regression (Zig): want_procs was reset only when the btop view
        // drew, so after `b` (classic) or `j` (jobs) the TUI kept asking
        let st = fakeState(true)
        let s = Screen()
        s.resize(200, 55)
        st.draw(s)
        XCTAssertTrue(st.pv.wantProcs && st.pv.wantSensors)
        st.style = .classic
        st.draw(s)
        XCTAssertFalse(st.pv.wantProcs || st.pv.wantSensors)
        // the sort keys do nothing in the classic view
        let key = st.pv.key
        _ = keys(st, "m")
        XCTAssertEqual(st.pv.key, key)
        st.style = .btop
        st.draw(s)
        XCTAssertTrue(st.pv.wantProcs)
        st.showJobs = true
        st.draw(s)
        XCTAssertFalse(st.pv.wantProcs || st.pv.wantSensors)
        st.showJobs = false
        // `o` hides the boxes
        st.panelsFlip = true
        st.draw(s)
        XCTAssertFalse(st.pv.wantProcs || st.pv.wantSensors)
        st.panelsFlip = false
        st.draw(s)
        XCTAssertTrue(st.pv.wantProcs)
        // too small to draw anything
        s.resize(10, 1)
        st.draw(s)
        XCTAssertFalse(st.pv.wantProcs || st.pv.wantSensors)
    }

    func testProcessBoxBelow35ColumnsTheHeaderLinesUpWithTheRows() {
        // regression (Zig, copied here): without the pid column the header
        // drew its titles from x = 0 and then wrote "Program" over them
        let st = fakeState(true)
        let s = Screen()
        for w in [22, 28, 30, 34, 36, 40, 60] {
            s.resize(w, 12)
            s.clear()
            procBox(st, s, Rect(x: 0, y: 0, w: w, h: 12))
            let ascii = { (y: Int) -> [UInt8] in s.back[(y * s.w)..<((y + 1) * s.w)].map { $0.ch.isASCII ? UInt8($0.ch.value) : UInt8(ascii: "?") } }
            let head = ascii(1), first = ascii(2)
            func find(_ hay: [UInt8], _ needle: String) -> Int? {
                let n = Array(needle.utf8)
                if hay.count < n.count { return nil }
                return (0...(hay.count - n.count)).first { Array(hay[$0..<($0 + n.count)]) == n }
            }
            // fakeState's first row: cpu 99.5, name sshd-session
            XCTAssertNotNil(find(head, "Cpu%"), "width \(w)")
            XCTAssertEqual(find(head, "Cpu%"), find(first, "99.5"), "width \(w)")
            XCTAssertNotNil(find(head, "Program"), "width \(w)")
            XCTAssertEqual(find(head, "Program"), find(first, "sshd-session"), "width \(w)")
        }
    }
    func unhex(_ h: String) -> [UInt8] {
        let b = Array(h.utf8)
        return stride(from: 0, to: b.count, by: 2).map { UInt8(String(decoding: b[$0..<($0 + 2)], as: UTF8.self), radix: 16)! }
    }

    func testSha256KnownValues() {
        XCTAssertEqual(Array(sha256(Array("abc".utf8)[...]).prefix(4)), [0xba, 0x78, 0x16, 0xbf])
        XCTAssertEqual(Array(sha256([][...]).suffix(4)), [0x78, 0x52, 0xb8, 0x55])
        XCTAssertEqual(Array(sha256([UInt8](repeating: 97, count: 1000)[...]).prefix(4)), [0x41, 0xed, 0xec, 0xe4])
    }

    func testXzBlockChecksIndexAndFooterAreVerifiedAnyCutIsAnError() throws {
        // as the Zig twin: SHA-256 was not checked here, trailing bytes and a
        // second stream were read, and errors are named as Zig names them
        let text = "#ht1 host=t\n#cols t,cpu/10\n#rows 2\n1796600000,1\n1,2\n"
        // python lzma (preset 0: one stored LZMA2 chunk, so a flipped data byte
        // still decodes) and `xz -0 --block-size=20` (three blocks with sizes)
        let crc32 = unhex("fd377a585a0000016922de36020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00c5ce86fe00014834938492399042990d010000000001595a")
        let crc64 = unhex("fd377a585a000004e6d6b446020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a0024ee4bd575fd57cf00014c349741fe5d1fb6f37d010000000004595a")
        let sha = unhex("fd377a585a00000ae1fb0ca1020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00e3255f241603f5ab22c31c19e6df8378469f924aa5d522ca8636ab701fd3238e000164343defa300189b4b9a01000000000a595a")
        let none = unhex("fd377a585a000000ff12d941020021010c0000008f98419c0100332368743120686f73743d740a23636f6c7320742c6370752f31300a23726f777320320a313739363630303030302c310a312c320a00000144349fcb279506729e7a010000000000595a")
        let multi = unhex("fd377a585a0000016922de3602c0181421010c004b1b06240100132368743120686f73743d740a23636f6c7320742c009265731d02c0181421010c004b1b06240100136370752f31300a23726f777320320a3137393636001d99075002c0100c21010c006545c59801000b30303030302c310a312c320a008ea8777d000328142814200c1997cec83e300d8b020000000001595a")
        let all = [crc32, crc64, sha, none, multi]
        func dec(_ b: [UInt8]) -> String? { (try? xzDecode(b)).map { String(decoding: $0, as: UTF8.self) } }
        func err(_ b: [UInt8]) -> String? {
            do { _ = try xzDecode(b); return nil } catch { return "\(error)" }
        }
        for x in all {
            XCTAssertEqual(dec(x), text)
            // bytes after the footer are ignored (a second stream included)
            XCTAssertEqual(dec(x + Array("\u{0}\u{0}\u{0}\u{0}junk".utf8)), text)
            XCTAssertEqual(dec(x + x), text)
            // every cut is an error
            for n in 0..<x.count where dec(Array(x[0..<n])) != nil { XCTFail("cut at \(n) of \(x.count) decoded") }
        }
        // the single-block CRC32 archive cut in its check field
        XCTAssertEqual(err(Array(crc32[0..<(12 + 12 + 3 + 52 + 1 + 2)])), "ReadFailed")
        // a data byte changed ("1,2" -> "1,3"): the check rejects it
        for x in [crc32, crc64, sha, multi] {
            var bad = x
            let pat = Array("1,2\n".utf8)
            let at = (0...(bad.count - 4)).last { Array(bad[$0..<($0 + 4)]) == pat }!
            bad[at + 2] = UInt8(ascii: "3")
            XCTAssertEqual(err(bad), "ReadFailed")
        }
        for (xi, x) in all.enumerated() {
            for i in 12..<x.count {
                // a flipped bit anywhere after the stream header is caught (a
                // block with check none relies on the index's sizes and CRC)
                var bad = x
                bad[i] ^= 0x10
                if let got = dec(bad), got != text, xi != 3 { XCTFail("flip at \(i) decoded wrong text") }
            }
        }
        // the stream header keeps Zig's error names
        XCTAssertEqual(err(Array("not xz at all".utf8)), "NotXzStream")
        XCTAssertEqual(err(Array(crc32[0..<8])), "EndOfStream")
        var hb = crc32
        hb[7] = 4
        XCTAssertEqual(err(hb), "WrongChecksum")
    }

    func testIntegersAndTheirErrorsAreReadAsZigReadsThem() {
        func e(_ s: String) -> String {
            do { return String(try zigInt(Substring(s).utf8, Int64.min, Int64.max)) } catch { return "\(error)" }
        }
        XCTAssertEqual(e("12"), "12")
        XCTAssertEqual(e("+1_000"), "1000")
        XCTAssertEqual(e("-9223372036854775808"), "-9223372036854775808")
        XCTAssertEqual(e("9223372036854775808"), "Overflow")
        XCTAssertEqual(e("99999999999999999999x"), "Overflow")
        XCTAssertEqual(e("1x"), "InvalidCharacter")
        XCTAssertEqual(e("_1"), "InvalidCharacter")
        XCTAssertEqual(e(""), "InvalidCharacter")
        XCTAssertEqual(e("-"), "InvalidCharacter")
        func pe(_ t: String) -> String {
            do { _ = try parseTable(t, true); return "ok" } catch { return "\(error)" }
        }
        XCTAssertEqual(pe("#cols t,x\n#rows 1\n1\n1x\n"), "InvalidCharacter")
        XCTAssertEqual(pe("#cols t,x\n#rows 1a\n"), "InvalidCharacter")
        XCTAssertEqual(pe("#cols t,x\n#rows -1\n"), "Overflow")
        XCTAssertEqual(pe("#cols t,x\nrows 1\n"), "Corrupt")
        // lines end at "\n" only, as Zig splits them: "\r\n" too
        XCTAssertEqual(pe("#cols t,x\r\n#rows 1\r\n1\r\n2\r\n"), "InvalidCharacter")
    }

    func testCsvRowsMemoryGrowsLinearlyWithTheRowCount() throws {
        for rows in [500, 1000, 2000] {
            var text = "#ht1 host=t\n#cols t,cpu/10,load1/100,mused,mfree,t.cpu/10\n"
            for i in 0..<rows { text += "\(1796600000 + i),\(i % 1000),\(i % 300),\(i),\(i * 2),\(400 + i % 90)\n" }
            let t = try parseTable(text, false)
            XCTAssertEqual(t.segments[0].rows, rows)
            XCTAssertEqual(t.segments[0].cols[0][rows - 1], Int64(1796600000 + rows - 1))
            XCTAssertEqual(t.segments[0].cols[3][rows - 1], Int64(rows - 1))
            XCTAssertLessThanOrEqual(t.segments[0].cols.reduce(0) { $0 + $1.capacity }, 6 * rows * 2)
        }
    }
}

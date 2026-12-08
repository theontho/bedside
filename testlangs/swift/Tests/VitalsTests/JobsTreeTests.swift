import XCTest
@testable import vitals_swift

/// Process tree accounting for macOS jobs (JobsTree.swift), as the Zig test.
final class JobsTreeTests: XCTestCase {
    func testReapedChildrenAreCountedOnceEscapedOnesStop() {
        var u: [Int32: ProcUsage] = [:]
        let read: (Int32) -> ProcUsage? = { u[$0] }
        func sorted(_ p: [ProcEntry]) -> [ProcEntry] {
            var p = p
            sortProcEntries(&p)
            return p
        }
        let tr = ProcTree()
        // root 10 -> child 11 -> grandchild 12; 99 is unrelated
        let p1 = sorted([ProcEntry(pid: 99, ppid: 1, startUs: 1), ProcEntry(pid: 10, ppid: 1, startUs: 5),
                         ProcEntry(pid: 11, ppid: 10, startUs: 6), ProcEntry(pid: 12, ppid: 11, startUs: 7)])
        u[99] = ProcUsage(u: 1000)
        u[10] = ProcUsage(u: 100, mem: 1)
        u[11] = ProcUsage(u: 200, s: 20, rd: 5, mem: 2)
        u[12] = ProcUsage(u: 300, e: 7, mem: 4, hasE: true)
        XCTAssertTrue(tr.sample(p1, 10, 5, read))
        XCTAssertEqual(tr.u, 600)
        XCTAssertEqual(tr.mem, 7)
        XCTAssertTrue(tr.hasE)
        // 12 runs on to 350 and is reaped by 11 (child time 350); 11 adds 10
        let p2 = sorted([ProcEntry(pid: 99, ppid: 1, startUs: 1), ProcEntry(pid: 10, ppid: 1, startUs: 5),
                         ProcEntry(pid: 11, ppid: 10, startUs: 6)])
        u[11] = ProcUsage(u: 210, s: 20, cu: 350, rd: 9, mem: 2)
        XCTAssertTrue(tr.sample(p2, 10, 5, read))
        XCTAssertEqual(tr.u, 660)
        XCTAssertEqual(tr.rd, 9)
        XCTAssertEqual(tr.e, 7)
        // 11 exits (reaped by 10 with child time 210+350), unseen child 13 of
        // 10 lived and was reaped in between (child time +40)
        let p3 = sorted([ProcEntry(pid: 10, ppid: 1, startUs: 5), ProcEntry(pid: 14, ppid: 1, startUs: 9)])
        u[10] = ProcUsage(u: 100, cu: 210 + 350 + 40, mem: 1)
        XCTAssertTrue(tr.sample(p3, 10, 5, read))
        XCTAssertEqual(tr.u, 700)
        XCTAssertEqual(tr.s, 20)
        // a pid reused by another process: the root is gone
        XCTAssertFalse(tr.sample([ProcEntry(pid: 10, ppid: 1, startUs: 50)], 10, 5, read))
        XCTAssertFalse(tr.sample([], 10, 5, read))
    }
}

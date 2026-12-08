// Process trees of agent-coord leases (macOS job tracking; port of the Tree in
// jobs.zig). The walk is portable so the tests run everywhere.
//
// CPU is exact for processes reaped inside the tree: a vanished member's last
// counted time becomes a credit of its parent that offsets the jump of the
// parent's child time when it reaps it. Disk bytes and energy are own counters
// only: a child's activity after its last sample (and all of a child that
// lived less than one 2 s tick) is not counted. Processes that leave the tree
// (reparented to launchd) stop counting.

/// One process of the system process table (macOS KERN_PROC_ALL).
struct ProcEntry {
    var pid: Int32
    var ppid: Int32
    var startUs: UInt64
}

/// Cumulative counters of one process (proc_pid_rusage): CPU in ns (own and of
/// its reaped children), disk bytes, energy nJ, and its footprint now.
struct ProcUsage {
    var u: UInt64 = 0, s: UInt64 = 0, cu: UInt64 = 0, cs: UInt64 = 0
    var rd: UInt64 = 0, wr: UInt64 = 0, e: UInt64 = 0, mem: UInt64 = 0
    var hasE = false
}

let TREE_MAX_MEMBERS = 4096

/// By ppid, then pid.
func sortProcEntries(_ p: inout [ProcEntry]) {
    p.sort { $0.ppid != $1.ppid ? $0.ppid < $1.ppid : $0.pid < $1.pid }
}

@inline(__always) private func addu(_ a: UInt64, _ b: UInt64) -> UInt64 {
    let (r, o) = a.addingReportingOverflow(b)
    return o ? UInt64.max : r
}

@inline(__always) private func subs0(_ a: UInt64, _ b: UInt64) -> UInt64 { a > b ? a - b : 0 }

/// A lease's process tree: its members at the last tick and monotonic totals.
final class ProcTree {
    private struct Member {
        var pid: Int32, ppid: Int32, startUs: UInt64
        var use = ProcUsage()
        /// CPU already counted for vanished children that the parent's reaped
        /// child time has not absorbed yet
        var credU: UInt64 = 0, credS: UInt64 = 0
        var readOk = false
    }

    private var members: [Member] = []
    private var next: [Member] = []
    private(set) var u: UInt64 = 0, s: UInt64 = 0, rd: UInt64 = 0, wr: UInt64 = 0, e: UInt64 = 0, mem: UInt64 = 0
    private(set) var hasE = false

    func clear() { members.removeAll(keepingCapacity: true) }

    private static func byPid(_ list: [Member], _ pid: Int32) -> Int? {
        var lo = 0, hi = list.count
        while lo < hi {
            let mid = (lo + hi) / 2
            if list[mid].pid < pid { lo = mid + 1 } else { hi = mid }
        }
        return lo < list.count && list[lo].pid == pid ? lo : nil
    }

    private static func findIn(_ list: [Member], _ pid: Int32, _ startUs: UInt64) -> Int? {
        guard let i = byPid(list, pid), list[i].startUs == startUs else { return nil }
        return i
    }

    /// Walk the tree of root in procs (sorted by ppid, then pid) and add what
    /// its members used since the last call. False: the root is gone (or its
    /// pid now names another process).
    func sample(_ procs: [ProcEntry], _ root: Int32, _ rootStartUs: UInt64, _ read: (Int32) -> ProcUsage?) -> Bool {
        guard let ri = procs.firstIndex(where: { $0.pid == root }), procs[ri].startUs == rootStartUs else { return false }
        next.removeAll(keepingCapacity: true)
        next.append(Member(pid: procs[ri].pid, ppid: procs[ri].ppid, startUs: procs[ri].startUs))
        // breadth of the walk: members are appended in visit order
        var k = 0
        walk: while k < next.count {
            let pid = next[k].pid
            k += 1
            var lo = 0, hi = procs.count
            while lo < hi {
                let mid = (lo + hi) / 2
                if procs[mid].ppid < pid { lo = mid + 1 } else { hi = mid }
            }
            var i = lo
            while i < procs.count && procs[i].ppid == pid {
                let c = procs[i]
                i += 1
                if c.pid == pid || c.pid <= 0 { continue }
                if next.count >= TREE_MAX_MEMBERS { continue walk }
                next.append(Member(pid: c.pid, ppid: c.ppid, startUs: c.startUs))
            }
        }
        next.sort { $0.pid < $1.pid }
        for i in next.indices {
            if let x = read(next[i].pid) {
                next[i].use = x
                next[i].readOk = true
            }
        }
        for i in next.indices where !next[i].readOk {
            // unreadable now: keep the last counters
            if let o = Self.findIn(members, next[i].pid, next[i].startUs) {
                next[i].use = members[o].use
                next[i].use.mem = 0
            }
        }
        // members that vanished: their counted CPU goes to the parent's credit
        for o in members where Self.findIn(next, o.pid, o.startUs) == nil {
            if let p = Self.byPid(next, o.ppid) {
                next[p].credU = addu(next[p].credU, addu(addu(o.use.u, o.use.cu), o.credU))
                next[p].credS = addu(next[p].credS, addu(addu(o.use.s, o.use.cs), o.credS))
            }
        }
        var totalMem: UInt64 = 0
        var anyE = false
        for i in next.indices {
            let o = Self.findIn(members, next[i].pid, next[i].startUs).map { members[$0] }
                ?? Member(pid: 0, ppid: 0, startUs: 0)
            var m = next[i]
            var dcu = subs0(m.use.cu, o.use.cu)
            var cred = addu(o.credU, m.credU)
            var take = min(dcu, cred)
            dcu -= take
            m.credU = cred - take
            u = addu(u, addu(subs0(m.use.u, o.use.u), dcu))
            var dcs = subs0(m.use.cs, o.use.cs)
            cred = addu(o.credS, m.credS)
            take = min(dcs, cred)
            dcs -= take
            m.credS = cred - take
            s = addu(s, addu(subs0(m.use.s, o.use.s), dcs))
            rd = addu(rd, subs0(m.use.rd, o.use.rd))
            wr = addu(wr, subs0(m.use.wr, o.use.wr))
            e = addu(e, subs0(m.use.e, o.use.e))
            if m.readOk { totalMem = addu(totalMem, m.use.mem) }
            anyE = anyE || m.use.hasE
            next[i] = m
        }
        mem = totalMem
        hasE = anyE
        swap(&members, &next)
        return true
    }
}

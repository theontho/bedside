"""Process trees of agent-coord leases (macOS job tracking; port of the Tree
in jobs.zig). The walk is portable so the tests run everywhere.

CPU is exact for processes reaped inside the tree: a vanished member's last
counted time becomes a credit of its parent that offsets the jump of the
parent's child time when it reaps it. Disk bytes and energy are own counters
only: a child's activity after its last sample (and all of a child that lived
less than one 2 s tick) is not counted. Processes that leave the tree
(reparented to launchd) stop counting.

The process table is a list of (ppid, pid, start_us) tuples sorted as tuples
(by ppid, then pid); a process's counters are a ProcUsage."""
from __future__ import annotations

import bisect
from typing import Callable

TREE_MAX_MEMBERS = 4096
U64_MAX = (1 << 64) - 1


class ProcUsage:
    """Cumulative counters of one process (proc_pid_rusage): CPU in ns (own
    and of its reaped children), disk bytes, energy nJ, and its footprint."""

    __slots__ = ("u", "s", "cu", "cs", "rd", "wr", "e", "mem", "has_e")

    def __init__(self, u: int = 0, s: int = 0, cu: int = 0, cs: int = 0, rd: int = 0, wr: int = 0, e: int = 0,
                 mem: int = 0, has_e: bool = False) -> None:
        self.u, self.s, self.cu, self.cs, self.rd, self.wr, self.e, self.mem = u, s, cu, cs, rd, wr, e, mem
        self.has_e = has_e


_ZERO = ProcUsage()


class _Member:
    __slots__ = ("ppid", "start_us", "use", "cred_u", "cred_s", "read_ok")

    def __init__(self, ppid: int, start_us: int) -> None:
        self.ppid = ppid
        self.start_us = start_us
        self.use = _ZERO
        # CPU already counted for vanished children that the parent's reaped
        # child time has not absorbed yet
        self.cred_u = 0
        self.cred_s = 0
        self.read_ok = False


def _add(a: int, b: int) -> int:
    return min(a + b, U64_MAX)


class ProcTree:
    """A lease's process tree: its members at the last tick and monotonic totals."""

    def __init__(self) -> None:
        self.members: dict[int, _Member] = {}
        self.u = self.s = self.rd = self.wr = self.e = self.mem = 0
        self.has_e = False

    def clear(self) -> None:
        self.members = {}

    def sample(self, procs: list[tuple[int, int, int]], root: int, root_start_us: int,
               read: Callable[[int], ProcUsage | None]) -> bool:
        """Walk the tree of root in procs and add what its members used since
        the last call. False: the root is gone (or its pid now names another
        process)."""
        rs = None
        for ppid, pid, st in procs:
            if pid == root:
                rs = (ppid, st)
                break
        if rs is None or rs[1] != root_start_us:
            return False
        nxt: dict[int, _Member] = {root: _Member(rs[0], rs[1])}
        order = [root]
        # breadth of the walk: members are appended in visit order
        k = 0
        n = len(procs)
        while k < len(order):
            pid = order[k]
            k += 1
            i = bisect.bisect_left(procs, (pid,))
            while i < n and procs[i][0] == pid:
                c = procs[i]
                i += 1
                if c[1] == pid or c[1] <= 0:
                    continue
                if len(order) >= TREE_MAX_MEMBERS:
                    break
                if c[1] not in nxt:
                    order.append(c[1])
                nxt[c[1]] = _Member(c[0], c[2])
        old = self.members
        for pid, m in nxt.items():
            u = read(pid)
            if u is not None:
                m.use = u
                m.read_ok = True
            else:
                # unreadable now: keep the last counters
                o = old.get(pid)
                if o is not None and o.start_us == m.start_us:
                    ou = o.use
                    m.use = ProcUsage(ou.u, ou.s, ou.cu, ou.cs, ou.rd, ou.wr, ou.e, 0, ou.has_e)
        # members that vanished: their counted CPU goes to the parent's credit
        for pid, o in old.items():
            m = nxt.get(pid)
            if m is not None and m.start_us == o.start_us:
                continue
            p = nxt.get(o.ppid)
            if p is not None:
                p.cred_u = _add(p.cred_u, _add(_add(o.use.u, o.use.cu), o.cred_u))
                p.cred_s = _add(p.cred_s, _add(_add(o.use.s, o.use.cs), o.cred_s))
        total_mem = 0
        any_e = False
        for pid, m in nxt.items():
            o = old.get(pid)
            if o is not None and o.start_us != m.start_us:
                o = None
            ou = o.use if o is not None else _ZERO
            mu = m.use
            dcu = max(mu.cu - ou.cu, 0)
            cred = _add(o.cred_u if o is not None else 0, m.cred_u)
            take = min(dcu, cred)
            dcu -= take
            m.cred_u = cred - take
            self.u = _add(self.u, _add(max(mu.u - ou.u, 0), dcu))
            dcs = max(mu.cs - ou.cs, 0)
            cred = _add(o.cred_s if o is not None else 0, m.cred_s)
            take = min(dcs, cred)
            dcs -= take
            m.cred_s = cred - take
            self.s = _add(self.s, _add(max(mu.s - ou.s, 0), dcs))
            self.rd = _add(self.rd, max(mu.rd - ou.rd, 0))
            self.wr = _add(self.wr, max(mu.wr - ou.wr, 0))
            self.e = _add(self.e, max(mu.e - ou.e, 0))
            if m.read_ok:
                total_mem = _add(total_mem, mu.mem)
            any_e = any_e or mu.has_e
        self.mem = total_mem
        self.has_e = any_e
        self.members = nxt
        return True

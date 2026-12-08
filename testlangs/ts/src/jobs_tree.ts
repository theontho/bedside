// Process trees of agent-coord leases (macOS job tracking; port of the Tree in
// testlangs/zig/src/jobs.zig). The walk is portable so the tests run everywhere.
//
// CPU is exact for processes reaped inside the tree: a vanished member's last
// counted time becomes a credit of its parent that offsets the jump of the
// parent's child time when it reaps it. Disk bytes and energy are own counters
// only: a child's activity after its last sample (and all of a child that
// lived less than one 2 s tick) is not counted. Processes that leave the tree
// (reparented to launchd) stop counting. Counters are numbers (exact below
// 2^53: about 104 days of CPU time in ns).

/** One process of the system process table (macOS KERN_PROC_ALL). */
export interface ProcEntry {
  pid: number;
  ppid: number;
  start_us: number;
}

/** Cumulative counters of one process (proc_pid_rusage): CPU in ns (own and of
 * its reaped children), disk bytes, energy nJ, and its footprint now. */
export interface ProcUsage {
  u: number;
  s: number;
  cu: number;
  cs: number;
  rd: number;
  wr: number;
  e: number;
  mem: number;
  has_e: boolean;
}

export const TREE_MAX_MEMBERS = 4096;
const ZERO: ProcUsage = { u: 0, s: 0, cu: 0, cs: 0, rd: 0, wr: 0, e: 0, mem: 0, has_e: false };

export function usage(p: Partial<ProcUsage>): ProcUsage {
  return { ...ZERO, ...p };
}

/** By ppid, then pid. */
export function sortProcEntries(p: ProcEntry[]): void {
  p.sort((a, b) => (a.ppid !== b.ppid ? a.ppid - b.ppid : a.pid - b.pid));
}

interface Member {
  pid: number;
  ppid: number;
  start_us: number;
  use: ProcUsage;
  // CPU already counted for vanished children that the parent's reaped child
  // time has not absorbed yet
  cred_u: number;
  cred_s: number;
  read_ok: boolean;
}

const sub0 = (a: number, b: number) => (a > b ? a - b : 0);

function byPid(list: Member[], pid: number): Member | null {
  let lo = 0;
  let hi = list.length;
  while (lo < hi) {
    const mid = (lo + hi) >> 1;
    if (list[mid]!.pid < pid) lo = mid + 1;
    else hi = mid;
  }
  return lo < list.length && list[lo]!.pid === pid ? list[lo]! : null;
}

function findIn(list: Member[], pid: number, start: number): Member | null {
  const m = byPid(list, pid);
  return m && m.start_us === start ? m : null;
}

/** A lease's process tree: its members at the last tick and monotonic totals. */
export class ProcTree {
  private members: Member[] = [];
  u = 0;
  s = 0;
  rd = 0;
  wr = 0;
  e = 0;
  mem = 0;
  has_e = false;

  clear(): void {
    this.members = [];
  }

  /** Walk the tree of root in procs (sorted by ppid, then pid) and add what its
   * members used since the last call. False: the root is gone (or its pid now
   * names another process). */
  sample(procs: ProcEntry[], root: number, rootStartUs: number, read: (pid: number) => ProcUsage | null): boolean {
    const re = procs.find((p) => p.pid === root);
    if (!re || re.start_us !== rootStartUs) return false;
    const next: Member[] = [{ pid: re.pid, ppid: re.ppid, start_us: re.start_us, use: ZERO, cred_u: 0, cred_s: 0, read_ok: false }];
    // breadth of the walk: members are appended in visit order
    walk: for (let k = 0; k < next.length; k++) {
      const pid = next[k]!.pid;
      let lo = 0;
      let hi = procs.length;
      while (lo < hi) {
        const mid = (lo + hi) >> 1;
        if (procs[mid]!.ppid < pid) lo = mid + 1;
        else hi = mid;
      }
      for (let i = lo; i < procs.length && procs[i]!.ppid === pid; i++) {
        const c = procs[i]!;
        if (c.pid === pid || c.pid <= 0) continue;
        if (next.length >= TREE_MAX_MEMBERS) continue walk;
        next.push({ pid: c.pid, ppid: c.ppid, start_us: c.start_us, use: ZERO, cred_u: 0, cred_s: 0, read_ok: false });
      }
    }
    next.sort((a, b) => a.pid - b.pid);
    for (const m of next) {
      const u = read(m.pid);
      if (u) {
        m.use = u;
        m.read_ok = true;
      }
    }
    const old = this.members;
    for (const m of next) {
      if (m.read_ok) continue;
      // unreadable now: keep the last counters
      const o = findIn(old, m.pid, m.start_us);
      if (o) m.use = { ...o.use, mem: 0 };
    }
    // members that vanished: their counted CPU goes to the parent's credit
    for (const o of old) {
      if (findIn(next, o.pid, o.start_us)) continue;
      const p = byPid(next, o.ppid);
      if (p) {
        p.cred_u += o.use.u + o.use.cu + o.cred_u;
        p.cred_s += o.use.s + o.use.cs + o.cred_s;
      }
    }
    let totalMem = 0;
    let anyE = false;
    for (const m of next) {
      const o = findIn(old, m.pid, m.start_us);
      const ou = o ? o.use : ZERO;
      let dcu = sub0(m.use.cu, ou.cu);
      let cred = (o ? o.cred_u : 0) + m.cred_u;
      let take = Math.min(dcu, cred);
      dcu -= take;
      m.cred_u = cred - take;
      this.u += sub0(m.use.u, ou.u) + dcu;
      let dcs = sub0(m.use.cs, ou.cs);
      cred = (o ? o.cred_s : 0) + m.cred_s;
      take = Math.min(dcs, cred);
      dcs -= take;
      m.cred_s = cred - take;
      this.s += sub0(m.use.s, ou.s) + dcs;
      this.rd += sub0(m.use.rd, ou.rd);
      this.wr += sub0(m.use.wr, ou.wr);
      this.e += sub0(m.use.e, ou.e);
      if (m.read_ok) totalMem += m.use.mem;
      anyE = anyE || m.use.has_e;
    }
    this.mem = totalMem;
    this.has_e = anyE;
    this.members = next;
    return true;
  }
}

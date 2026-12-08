## Process trees of agent-coord leases (macOS job tracking; port of the Tree
## in jobs.zig). The walk is portable so the tests run everywhere.
##
## CPU is exact for processes reaped inside the tree: a vanished member's last
## counted time becomes a credit of its parent that offsets the jump of the
## parent's child time when it reaps it. Disk bytes and energy are own
## counters only: a child's activity after its last sample (and all of a
## child that lived less than one 2 s tick) is not counted. Processes that
## leave the tree (reparented to launchd) stop counting.

import std/algorithm

type
  ProcEntry* = object
    ## One process of the system process table (macOS KERN_PROC_ALL).
    pid*, ppid*: int32
    startUs*: uint64

  ProcUsage* = object
    ## Cumulative counters of one process (proc_pid_rusage): CPU in ns (own
    ## and of its reaped children), disk bytes, energy nJ, and its footprint.
    u*, s*, cu*, cs*, rd*, wr*, e*, mem*: uint64
    hasE*: bool

  TreeMember = object
    pid, ppid: int32
    startUs: uint64
    use: ProcUsage
    credU, credS: uint64   ## CPU counted for vanished children not yet absorbed by reaped child time
    readOk: bool

  ProcTree* = ref object
    ## A lease's process tree: its members at the last tick and monotonic totals.
    members, next: seq[TreeMember]
    u*, s*, rd*, wr*, e*, mem*: uint64
    hasE*: bool

const treeMaxMembers* = 4096

proc sortProcEntries*(p: var seq[ProcEntry]) =
  ## By ppid, then pid.
  p.sort(proc(a, b: ProcEntry): int =
    if a.ppid != b.ppid: cmp(a.ppid, b.ppid) else: cmp(a.pid, b.pid))

proc clear*(tr: ProcTree) = tr.members.setLen(0)

proc addu(a, b: uint64): uint64 =
  if a + b < a: high(uint64) else: a + b

proc subs0(a, b: uint64): uint64 =
  if a > b: a - b else: 0

proc byPid(list: seq[TreeMember], pid: int32): int =
  var lo = 0
  var hi = list.len
  while lo < hi:
    let mid = (lo + hi) div 2
    if list[mid].pid < pid: lo = mid + 1 else: hi = mid
  if lo < list.len and list[lo].pid == pid: lo else: -1

proc findIn(list: seq[TreeMember], pid: int32, startUs: uint64): int =
  let i = byPid(list, pid)
  if i >= 0 and list[i].startUs == startUs: i else: -1

proc sample*(tr: ProcTree, procs: seq[ProcEntry], root: int32, rootStartUs: uint64,
             read: proc(pid: int32, u: var ProcUsage): bool): bool =
  ## Walk the tree of root in procs (sorted by ppid, then pid) and add what
  ## its members used since the last call. False: the root is gone (or its pid
  ## now names another process).
  var ri = -1
  for i, p in procs:
    if p.pid == root:
      ri = i
      break
  if ri < 0 or procs[ri].startUs != rootStartUs: return false
  tr.next.setLen(0)
  tr.next.add TreeMember(pid: procs[ri].pid, ppid: procs[ri].ppid, startUs: procs[ri].startUs)
  # breadth of the walk: members are appended in visit order
  var k = 0
  while k < tr.next.len:
    let pid = tr.next[k].pid
    var lo = 0
    var hi = procs.len
    while lo < hi:
      let mid = (lo + hi) div 2
      if procs[mid].ppid < pid: lo = mid + 1 else: hi = mid
    var i = lo
    while i < procs.len and procs[i].ppid == pid:
      let c = procs[i]
      inc i
      if c.pid == pid or c.pid <= 0: continue
      if tr.next.len >= treeMaxMembers: break
      tr.next.add TreeMember(pid: c.pid, ppid: c.ppid, startUs: c.startUs)
    inc k
  tr.next.sort(proc(a, b: TreeMember): int = cmp(a.pid, b.pid))
  for m in tr.next.mitems:
    var u: ProcUsage
    if read(m.pid, u):
      m.use = u
      m.readOk = true
  for m in tr.next.mitems:
    if m.readOk: continue
    # unreadable now: keep the last counters
    let o = findIn(tr.members, m.pid, m.startUs)
    if o >= 0:
      m.use = tr.members[o].use
      m.use.mem = 0
  # members that vanished: their counted CPU goes to the parent's credit
  for o in tr.members:
    if findIn(tr.next, o.pid, o.startUs) >= 0: continue
    let p = byPid(tr.next, o.ppid)
    if p >= 0:
      tr.next[p].credU = addu(tr.next[p].credU, addu(addu(o.use.u, o.use.cu), o.credU))
      tr.next[p].credS = addu(tr.next[p].credS, addu(addu(o.use.s, o.use.cs), o.credS))
  var totalMem = 0'u64
  var anyE = false
  for m in tr.next.mitems:
    var o: TreeMember
    let oi = findIn(tr.members, m.pid, m.startUs)
    if oi >= 0: o = tr.members[oi]
    var dcu = subs0(m.use.cu, o.use.cu)
    var cred = addu(o.credU, m.credU)
    var take = min(dcu, cred)
    dcu -= take
    m.credU = cred - take
    tr.u = addu(tr.u, addu(subs0(m.use.u, o.use.u), dcu))
    var dcs = subs0(m.use.cs, o.use.cs)
    cred = addu(o.credS, m.credS)
    take = min(dcs, cred)
    dcs -= take
    m.credS = cred - take
    tr.s = addu(tr.s, addu(subs0(m.use.s, o.use.s), dcs))
    tr.rd = addu(tr.rd, subs0(m.use.rd, o.use.rd))
    tr.wr = addu(tr.wr, subs0(m.use.wr, o.use.wr))
    tr.e = addu(tr.e, subs0(m.use.e, o.use.e))
    if m.readOk: totalMem = addu(totalMem, m.use.mem)
    anyE = anyE or m.use.hasE
  tr.mem = totalMem
  tr.hasE = anyE
  swap(tr.members, tr.next)
  true

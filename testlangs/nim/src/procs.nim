## Per-process statistics for the process panel (live only, never stored).
## A port of procs.zig.
##
## The daemon scans processes only while a client asks for them (a `p`
## request in the last 10 s); otherwise this costs nothing. A scan reads, per
## process, CPU time, memory, disk bytes and (macOS) energy; rates are deltas
## against the previous scan. Names, users and command lines are looked up
## only for the rows sent. See docs/PROTOCOL.md (`p` / `P`) for the format.
##
## - Linux: /proc/<pid>/stat for every process (CPU, RSS); /proc/<pid>/io
##   (disk) only for processes of the daemon's user; no per-process network;
##   energy is an estimate: CPU package power split by CPU time share ("est").
## - macOS: proc_pid_rusage for processes of the daemon's user only (others
##   are counted as unreadable): CPU time, phys_footprint, disk bytes and
##   ri_energy_nj. Network per process comes from /usr/bin/nettop, run once
##   per refresh while a client sorts by network.

import std/[posix, strutils, tables, algorithm, math, parseutils]
import sys
when isMacos:
  import darwin

const
  keyNames* = ["cpu", "mem", "disk", "net", "energy"]
  keyCpu* = 0
  keyMem* = 1
  keyDisk* = 2
  keyNet* = 3
  keyEnergy* = 4

proc keyName*(k: int): string = (if k >= 0 and k < keyNames.len: keyNames[k] else: "cpu")

proc keyFromName*(s: string): int =
  ## Index of a sort key name, or -1.
  for i, n in keyNames:
    if n == s: return i
  -1

type
  Proc* = object
    ## One process in a scan. Rates are NaN when unknown (first scan, or not
    ## readable for this process); mem < 0 when unknown.
    pid*: int32
    cpu*: float32      ## % of one core
    mem*: float64      ## bytes (Linux RSS, macOS phys_footprint), -1 unknown
    rd*, wr*: float64  ## disk bytes/s
    rx*, tx*: float64  ## network bytes/s
    watts*: float32
    name*: string

proc newProc(pid: int32): Proc =
  Proc(pid: pid, cpu: NaN, mem: -1, rd: NaN, wr: NaN, rx: NaN, tx: NaN, watts: NaN)

proc setName(p: var Proc, s: openArray[char]) =
  var t = newString(s.len)
  for i, ch in s: t[i] = ch
  p.name = utf8Prefix(t, 32)

proc rank*(p: Proc, k: int): float64 =
  ## The value a sort key ranks by (higher first); -1 when unknown.
  case k
  of keyMem: (if p.mem >= 0: p.mem else: -1.0)
  of keyDisk: (if p.rd.isNaN and p.wr.isNaN: -1.0 else: (if p.rd.isNaN: 0.0 else: p.rd) + (if p.wr.isNaN: 0.0 else: p.wr))
  of keyNet: (if p.rx.isNaN and p.tx.isNaN: -1.0 else: (if p.rx.isNaN: 0.0 else: p.rx) + (if p.tx.isNaN: 0.0 else: p.tx))
  of keyEnergy: (if p.watts.isNaN: -1.0 else: float64(p.watts))
  else: (if p.cpu.isNaN: -1.0 else: float64(p.cpu))

proc topN*(list: openArray[Proc], k, n: int): seq[int] =
  ## Indices of the `n` highest-ranked processes for `k` (ties: lower pid).
  result = newSeq[int](list.len)
  var ranks = newSeq[float64](list.len)
  var pids = newSeq[int32](list.len)
  for i in 0 ..< list.len:
    result[i] = i
    ranks[i] = list[i].rank(k)
    pids[i] = list[i].pid
  result.sort(proc (a, b: int): int =
    if ranks[a] != ranks[b]: return (if ranks[a] > ranks[b]: -1 else: 1)
    cmp(pids[a], pids[b]))
  result.setLen(min(n, result.len))

# ---------------------------------------------------------------- parsers

type
  StatFields* = object
    comm*: string
    state*: char
    ppid*: int32
    ticks*: uint64    ## utime + stime
    threads*: uint32
    start*: uint64    ## starttime, clock ticks after boot
    rssPages*: uint64

proc pu64(s: string): uint64 =
  if s.len == 0: return 0
  for ch in s:
    if ch notin {'0'..'9'}: return 0
  try: uint64(parseBiggestUInt(s)) except ValueError: 0

proc parseStat*(text: openArray[char], st: var StatFields): bool =
  ## Parse /proc/<pid>/stat. The command name may hold spaces and
  ## parentheses, so the fields start after the last ')'.
  var open = -1
  for i in 0 ..< text.len:
    if text[i] == '(':
      open = i
      break
  var close = -1
  for i in countdown(text.len - 1, 0):
    if text[i] == ')':
      close = i
      break
  if open < 0 or close < 0 or close < open or close + 2 > text.len: return false
  var f: array[22, string]
  var n = 0
  var i = close + 1
  while n < f.len and i < text.len:
    while i < text.len and text[i] in {' ', '\n'}: inc i
    if i >= text.len: break
    var j = i
    while j < text.len and text[j] notin {' ', '\n'}: inc j
    f[n] = newString(j - i)
    for k in i ..< j: f[n][k - i] = text[k]
    inc n
    i = j
  if n < 22: return false
  st.comm = newString(close - open - 1)
  for k in open + 1 ..< close: st.comm[k - open - 1] = text[k]
  st.state = if f[0].len > 0: f[0][0] else: '?'
  st.ppid = 0
  try:
    let v = parseBiggestInt(f[1])
    if v >= int64(low(int32)) and v <= int64(high(int32)): st.ppid = int32(v)
  except ValueError: discard
  st.ticks = satAddU(pu64(f[11]), pu64(f[12]))
  st.threads = uint32(min(pu64(f[17]), uint64(high(uint32))))
  st.start = pu64(f[19])
  st.rssPages = pu64(f[21])
  true

proc parseIo*(text: string, rd, wr: var uint64): bool =
  ## read_bytes and write_bytes from /proc/<pid>/io (storage I/O, not cache).
  var got: array[2, bool]
  var vals: array[2, uint64]
  const keys = ["read_bytes:", "write_bytes:"]
  for line in text.split('\n'):
    for i, k in keys:
      if line.startsWith(k):
        let t = line[k.len .. ^1].strip(chars = {' ', '\t'})
        got[i] = false
        if t.len > 0:
          var ok = true
          for ch in t:
            if ch notin {'0'..'9'}: ok = false
          if ok:
            try:
              vals[i] = uint64(parseBiggestUInt(t))
              got[i] = true
            except ValueError: discard
  if got[0] and got[1]:
    rd = vals[0]
    wr = vals[1]
    return true
  false

proc parseStatusUid*(text: string, uid: var uint32): bool =
  ## Real uid from /proc/<pid>/status ("Uid:\treal\teffective...").
  for line in text.split('\n'):
    if not line.startsWith("Uid:"): continue
    let rest = line[4 .. ^1].strip(chars = {' ', '\t'}, trailing = false)
    var e = 0
    while e < rest.len and rest[e] notin {' ', '\t'}: inc e
    let t = rest[0 ..< e]
    if t.len == 0: return false
    for ch in t:
      if ch notin {'0'..'9'}: return false
    try:
      let v = parseBiggestUInt(t)
      if v > uint64(high(uint32)): return false
      uid = uint32(v)
      return true
    except ValueError: return false
  false

proc cmdline*(raw: string, cap: int): string =
  ## /proc/<pid>/cmdline (NUL-separated) as one line, tabs and controls
  ## replaced, cut at `cap` bytes.
  var e = raw.len
  while e > 0 and raw[e - 1] == '\0': dec e
  let n = min(e, cap)
  result = newString(n)
  for i in 0 ..< n:
    let ch = raw[i]
    result[i] = if ord(ch) < 0x20 or ord(ch) == 0x7f: ' ' else: ch

proc procArgs2*(raw: openArray[char], cap: int): string =
  ## macOS KERN_PROCARGS2 buffer: i32 argc, exec path, NULs, argc strings.
  ## Returns the arguments joined by spaces (at most `cap` bytes).
  if raw.len < 4: return ""
  let argc = cast[int32](uint32(ord(raw[0])) or (uint32(ord(raw[1])) shl 8) or (uint32(ord(raw[2])) shl 16) or
                         (uint32(ord(raw[3])) shl 24))
  var i = 4
  while i < raw.len and raw[i] != '\0': inc i   # exec path
  while i < raw.len and raw[i] == '\0': inc i   # padding
  var k = 0'i32
  while k < argc and i < raw.len and result.len < cap:
    if k > 0: result.add ' '
    while i < raw.len and raw[i] != '\0' and result.len < cap:
      let ch = raw[i]
      result.add(if ord(ch) < 0x20 or ord(ch) == 0x7f: ' ' else: ch)
      inc i
    inc i
    inc k

proc parseNettopLine*(line: string, pid: var int32, rx, tx: var uint64): bool =
  ## One line of `nettop -P -L 1 -x -J bytes_in,bytes_out`: "name.pid,in,out,".
  let f = line.split(',')
  if f.len < 3: return false
  let dot = f[0].rfind('.')
  if dot < 0: return false
  proc num(s: string, v: var uint64): bool =
    if s.len == 0: return false
    for ch in s:
      if ch notin {'0'..'9'}: return false
    try:
      v = uint64(parseBiggestUInt(s))
      true
    except ValueError: false
  let ps = f[0][dot + 1 .. ^1]
  var p: uint64
  var neg = false
  var pp = ps
  if pp.len > 0 and (pp[0] == '-' or pp[0] == '+'):
    neg = pp[0] == '-'
    pp = pp[1 .. ^1]
  if not num(pp, p) or p > uint64(high(int32)) + (if neg: 1'u64 else: 0'u64): return false
  pid = if neg: int32(-int64(p)) else: int32(p)
  num(f[1], rx) and num(f[2], tx)

# ---------------------------------------------------------------- wire format

type
  Header* = object
    sort*: int
    keys*: array[5, bool]
    energyEst*: bool
    procs*: int
    unreadable*: int
    window*: float64
    interval*: float64   ## seconds between the daemon's scans (0: not sent, an older daemon)

  Row* = object
    pid*: int32
    user*: string
    cpu*, mem*, rd*, wr*, rx*, tx*, watts*: float64   ## NaN when absent
    name*, args*: string

proc rank*(r: Row, k: int): float64 =
  case k
  of keyMem: (if r.mem.isNaN: -1.0 else: r.mem)
  of keyDisk: (if r.rd.isNaN and r.wr.isNaN: -1.0 else: (if r.rd.isNaN: 0.0 else: r.rd) + (if r.wr.isNaN: 0.0 else: r.wr))
  of keyNet: (if r.rx.isNaN and r.tx.isNaN: -1.0 else: (if r.rx.isNaN: 0.0 else: r.rx) + (if r.tx.isNaN: 0.0 else: r.tx))
  of keyEnergy: (if r.watts.isNaN: -1.0 else: r.watts)
  else: (if r.cpu.isNaN: -1.0 else: r.cpu)

proc parseFloatZ*(s: string, v: var float64): bool =
  ## Zig std.fmt.parseFloat: decimal or "inf"/"nan" forms, no surrounding space.
  if s.len == 0: return false
  for ch in s:
    if ch in {' ', '\t', '\n', '\r'}: return false
  var x: float64
  let n = parseutils.parseFloat(s, x)
  if n != s.len: return false
  v = x
  true

proc optNum(s: string): float64 =
  if s.len == 0 or s == "-": return NaN
  var v: float64
  if not parseFloatZ(s, v): return NaN
  if v.isNaN or classify(v) in {fcInf, fcNegInf}: return NaN
  v

proc parseUsize(s: string): int =
  if s.len == 0: return 0
  for ch in s:
    if ch notin {'0'..'9'}: return 0
  try:
    let v = parseBiggestUInt(s)
    if v > uint64(high(int)): 0 else: int(v)
  except ValueError: 0

proc parse*(text: string, hdr: var Header, rows: var seq[Row], maxRows: int) =
  ## Parse a `P` payload: header lines (key=value) up to an empty line, then
  ## one tab-separated row per process. Unknown header keys and extra columns
  ## are ignored.
  hdr = Header()
  rows.setLen(0)
  var lines = text.split('\n')
  var li = 0
  while li < lines.len:
    let line = lines[li]
    inc li
    if line.len == 0: break
    let eq = line.find('=')
    if eq < 0: continue
    let k = line[0 ..< eq]
    let v = line[eq + 1 .. ^1]
    case k
    of "sort": hdr.sort = max(keyFromName(v), 0)
    of "keys":
      for name in v.split(','):
        let kk = keyFromName(name)
        if kk >= 0: hdr.keys[kk] = true
    of "energy": hdr.energyEst = v == "est"
    of "procs": hdr.procs = parseUsize(v)
    of "unreadable": hdr.unreadable = parseUsize(v)
    of "window":
      let w = optNum(v)
      hdr.window = if w.isNaN: 0 else: w
    of "interval":
      let w = optNum(v)
      hdr.interval = if w.isNaN: 0 else: w
    else: discard
  while li < lines.len:
    let line = lines[li]
    inc li
    if rows.len == maxRows: break
    if line.len == 0: continue
    let f = line.split('\t')
    var r = Row()
    let ps = f[0]
    var ok = ps.len > 0
    var neg = false
    var digits = ps
    if ok and (ps[0] == '-' or ps[0] == '+'):
      neg = ps[0] == '-'
      digits = ps[1 .. ^1]
    if digits.len == 0: ok = false
    for ch in digits:
      if ch notin {'0'..'9'}: ok = false
    if not ok: continue
    try:
      let v = parseBiggestUInt(digits)
      if (not neg and v > uint64(high(int32))) or (neg and v > uint64(high(int32)) + 1): continue
      r.pid = if neg: int32(-int64(v)) else: int32(v)
    except ValueError: continue
    template at(i: int): string = (if i < f.len: f[i] else: "")
    r.user = at(1)
    r.cpu = optNum(at(2))
    r.mem = optNum(at(3))
    r.rd = optNum(at(4))
    r.wr = optNum(at(5))
    r.rx = optNum(at(6))
    r.tx = optNum(at(7))
    r.watts = optNum(at(8))
    r.name = at(9)
    r.args = at(10)
    rows.add r

proc field(outp: var string, s: string) =
  for ch in s: outp.add(if ch == '\t' or ch == '\n' or ch == '\r': ' ' else: ch)

proc num(outp: var string, v: float64, prec: int) =
  if v.isNaN or classify(v) in {fcInf, fcNegInf}:
    outp.add '-'
    return
  outp.add zfmt(v, prec)

proc writeRow*(outp: var string, p: Proc, user, args: string) =
  ## Write one row (see parse for the column order).
  outp.add $p.pid & "\t"
  field(outp, user)
  outp.add '\t'
  num(outp, float64(p.cpu), 1)
  outp.add '\t'
  num(outp, (if p.mem >= 0: p.mem else: NaN), 0)
  outp.add '\t'
  num(outp, p.rd, 0)
  outp.add '\t'
  num(outp, p.wr, 0)
  outp.add '\t'
  num(outp, p.rx, 0)
  outp.add '\t'
  num(outp, p.tx, 0)
  outp.add '\t'
  num(outp, float64(p.watts), 3)
  outp.add '\t'
  field(outp, p.name)
  outp.add '\t'
  field(outp, args)
  outp.add '\n'

# ---------------------------------------------------------------- scanner

# ---------------------------------------------------------------- scan period

const
  ## How often to scan while a client wants process data. A scan costs about
  ## the same per process (mostly the kernel generating /proc/<pid>/stat),
  ## so a host with many processes scans half as often: every 2 s up to
  ## about 1,000 processes, every 4 s above. The choice is made from the last
  ## scan's count (processes seen, unreadable ones included) with hysteresis
  ## so it does not flap: 2 s -> 4 s above `largeAbove`, 4 s -> 2 s below
  ## `smallBelow`. Rates are always over the actual time between scans.
  periodSmallNs* = 2_000_000_000'u64
  periodLargeNs* = 4_000_000_000'u64
  largeAbove* = 1100
  smallBelow* = 900

proc nextPeriod*(cur: uint64, procs: int): uint64 =
  ## The period after a scan that saw `procs` processes, from the current one.
  if cur == periodLargeNs:
    return (if procs < smallBelow: periodSmallNs else: periodLargeNs)
  if procs > largeAbove: periodLargeNs else: periodSmallNs

type
  PowerMean* = object
    ## The mean CPU package power over a scan window, for the Linux energy
    ## split: add each sample taken since the last scan, take the mean at the
    ## next one, so a 4 s window splits 4 s of power, not the last second's.
    sum: float64
    n: uint32

proc add*(m: var PowerMean, w: float64, has: bool) =
  if not has or w.isNaN or w == Inf or w == NegInf: return
  m.sum += w
  inc m.n

proc take*(m: var PowerMean, fallback: float64, fhas: bool, w: var float64): bool =
  ## The mean since the last take (`fallback` when nothing was added); clears.
  if m.n > 0:
    w = m.sum / float64(m.n)
    result = true
  else:
    w = fallback
    result = fhas
  m = PowerMean()

type
  Prev = object
    start: uint64
    cpu: uint64           ## Linux clock ticks; macOS ns
    rd, wr: uint64
    hasIo: bool
    energy: uint64
    hasEnergy: bool
    ioDenied: bool
    statFd: cint          ## Linux: /proc/<pid>/stat kept open (-1: none)

  Scanner* = ref object
    list*: seq[Proc]
    prev, next: Table[int32, Prev]
    lastNs*: uint64
    windowS*: float64
    unreadable*: int
    periodNs*: uint64    ## scan period chosen from the last scan's process count (nextPeriod)
    root: string         ## Linux: the proc root ("/proc"; a fake one in tests)
    users: Table[uint32, string]
    energyEst*: bool
    procFd: cint
    page: uint64
    openFds*: int
    fdBudget*: int
    pids: seq[cint]
    tbNum, tbDen: uint64
    netUntilNs, netLastNs: uint64
    netPrev: Table[int32, (uint64, uint64)]
    netRates: Table[int32, (float64, float64)]
    netOk: bool
    argsBuf: string
    v6Ok: bool
    readBuf: string

var O_DIRECTORY {.importc, header: "<fcntl.h>".}: cint

proc openat(dirfd: cint, path: cstring, flags: cint): cint {.importc, header: "<fcntl.h>", varargs.}

proc newScanner*(root = "/proc"): Scanner =
  result = Scanner(energyEst: isLinux, procFd: -1, page: 4096, tbNum: 1, tbDen: 1, periodNs: periodSmallNs, root: root)
  result.readBuf = newString(1024)
  when isLinux:
    result.procFd = posix.open(cstring(root), O_RDONLY or O_DIRECTORY or O_CLOEXEC)
    let ps = sysconf(SC_PAGESIZE)
    if ps > 0: result.page = uint64(ps)
    # room for a stat fd per process: raise the soft limit toward the hard
    # one, and leave 512 for clients and collectors
    var rl: RLimit
    if getrlimit(RLIMIT_NOFILE, rl) == 0:
      let want = min(uint64(rl.rlim_max), 16384'u64)
      if uint64(rl.rlim_cur) < want:
        rl.rlim_cur = typeof(rl.rlim_cur)(want)
        discard setrlimit(RLIMIT_NOFILE, rl)
        discard getrlimit(RLIMIT_NOFILE, rl)
      let cur = min(uint64(rl.rlim_cur), 16384'u64)
      result.fdBudget = int(if cur > 512: cur - 512 else: 0)
  when isMacos:
    var tb: TimebaseInfo
    if mach_timebase_info(addr tb) == 0 and tb.denom > 0:
      result.tbNum = tb.numer
      result.tbDen = tb.denom
    result.netOk = access("/usr/bin/nettop", X_OK) == 0

proc closeFds(s: Scanner, m: var Table[int32, Prev]) =
  for v in m.mvalues:
    if v.statFd >= 0:
      discard posix.close(v.statFd)
      v.statFd = -1
      if s.openFds > 0: dec s.openFds

proc close*(s: Scanner) =
  s.closeFds(s.prev)
  s.closeFds(s.next)
  if s.procFd >= 0:
    discard posix.close(s.procFd)
    s.procFd = -1

proc reset*(s: Scanner) =
  ## Forget previous readings (a scan after a long pause would average rates
  ## over the whole pause). The period is kept: it follows the host's
  ## process count, not the client.
  s.closeFds(s.prev)
  s.prev.clear()
  s.lastNs = 0
  s.windowS = 0

proc periodNow*(s: Scanner): uint64 =
  ## Time from the last scan to the next one. A scan without rates (the
  ## first after a pause) is followed by one at the short period, so a
  ## client that just opened the box sees rates as soon as on a small host.
  if s.windowS == 0: periodSmallNs else: s.periodNs

proc due*(s: Scanner, now, slack: uint64): bool =
  ## A scan is due at `now` (`slack`: how early a periodic caller may be).
  s.lastNs == 0 or now - min(now, s.lastNs) + slack >= s.periodNow()

proc keys*(s: Scanner): array[5, bool] =
  ## Sort keys this host can answer.
  result = [true, true, true, true, true]
  result[keyNet] = isMacos and s.netOk

proc keysText*(s: Scanner): string =
  for i, on in s.keys():
    if on:
      if result.len > 0: result.add ','
      result.add keyNames[i]

proc readAt(dirfd: cint, path: string, cap: int, outp: var string): bool =
  if dirfd < 0 or path.len == 0: return false
  let fd = openat(dirfd, path.cstring, O_RDONLY or O_CLOEXEC)
  if fd < 0: return false
  defer: discard posix.close(fd)
  outp.setLen(cap)
  let n = preadAll(fd, outp)
  if n < 0: return false
  outp.setLen(n)
  true

proc scanLinux(s: Scanner, dt: float64, cpuW: float64, hasW: bool) =
  if s.procFd < 0: return
  let dir = opendir(cstring(s.root))
  if dir == nil: return
  defer: discard closedir(dir)
  var totalDticks = 0'u64
  var st: StatFields
  var ioText: string
  while true:
    let e = readdir(dir)
    if e == nil: break
    let name = $cast[cstring](addr e.d_name[0])
    if name.len == 0 or name[0] notin {'0'..'9'}: continue
    var pid: int32
    try:
      let v = parseBiggestInt(name)
      if v < 0 or v > int64(high(int32)): continue
      pid = int32(v)
    except ValueError: continue
    # the stat fd kept from the last scan (a read fails once its process is
    # gone, even if the pid was reused), else open it
    var fd: cint = -1
    var n = -1
    s.readBuf.setLen(1024)
    s.prev.withValue(pid, o):
      if o.statFd >= 0:
        fd = o.statFd
        o.statFd = -1
        n = preadAll(fd, s.readBuf)
        if n < 0:
          discard posix.close(fd)
          if s.openFds > 0: dec s.openFds
          fd = -1
    if n < 0:
      fd = openat(s.procFd, cstring(name & "/stat"), O_RDONLY or O_CLOEXEC)
      if fd < 0: continue
      n = preadAll(fd, s.readBuf)
      if n < 0 or s.openFds >= s.fdBudget:
        discard posix.close(fd)
        fd = -1
      else: inc s.openFds
      if n < 0: continue
    if not parseStat(s.readBuf.toOpenArray(0, n - 1), st):
      if fd >= 0:
        discard posix.close(fd)
        if s.openFds > 0: dec s.openFds
      continue
    var p = newProc(pid)
    p.mem = float64(st.rssPages * s.page)
    p.setName(st.comm)
    let hasOld = s.prev.hasKey(pid)
    let old = if hasOld: s.prev[pid] else: Prev()
    let same = hasOld and old.start == st.start
    var np = Prev(start: st.start, cpu: st.ticks, statFd: fd)
    if same and dt > 0:
      let dtk = if st.ticks > old.cpu: st.ticks - old.cpu else: 0'u64
      totalDticks += dtk
      p.cpu = float32(float64(dtk) / 100.0 / dt * 100)
    # storage I/O: readable for our own processes only; a denied process is
    # not retried. A process that used no CPU since the last scan (it cannot
    # have issued I/O) keeps its counters
    let idle = same and st.ticks == old.cpu and not old.ioDenied
    if idle:
      np.rd = old.rd
      np.wr = old.wr
      np.hasIo = old.hasIo
      np.ioDenied = old.ioDenied
      if dt > 0 and np.hasIo:
        p.rd = 0
        p.wr = 0
    elif not (same and old.ioDenied):
      if readAt(s.procFd, name & "/io", 512, ioText):
        var r, w: uint64
        if parseIo(ioText, r, w):
          np.rd = r
          np.wr = w
          np.hasIo = true
          if same and dt > 0 and old.hasIo:
            p.rd = float64(if r > old.rd: r - old.rd else: 0'u64) / dt
            p.wr = float64(if w > old.wr: w - old.wr else: 0'u64) / dt
      else: np.ioDenied = true
    else: np.ioDenied = true
    s.next[pid] = np
    s.list.add p
  # energy estimate: package power split by each process's CPU time
  if hasW and totalDticks > 0 and dt > 0:
    for p in s.list.mitems:
      if s.prev.hasKey(p.pid) and s.next.hasKey(p.pid):
        let old = s.prev[p.pid]
        let cur = s.next[p.pid]
        if old.start == cur.start:
          let share = float64(if cur.cpu > old.cpu: cur.cpu - old.cpu else: 0'u64) / float64(totalDticks)
          p.watts = float32(share * cpuW)

when isMacos:
  proc scanMac(s: Scanner, dt: float64) =
    let np0 = listAllPids(s.pids)
    var ri: RusageV6
    for i in 0 ..< np0:
      let pid = s.pids[i]
      if pid <= 0: continue
      var energyOk = true
      if proc_pid_rusage(pid, 6, addr ri) != 0:
        energyOk = false
        # macOS before 14 has no v6: v4 lacks ri_energy_nj. Once v6 worked,
        # a failure means no access: skip the second call.
        if s.v6Ok or proc_pid_rusage(pid, 4, addr ri) != 0:
          inc s.unreadable
          continue
      if energyOk: s.v6Ok = true
      let cpuNs = satAddU(ri.f[0], ri.f[1]) * s.tbNum div s.tbDen
      var energy = 0'u64
      var hasE = false
      if energyOk and ri.f[40] > 0:
        energy = ri.f[40]
        hasE = true
      elif ri.f[31] > 0:
        energy = ri.f[31]
        hasE = true
      var p = newProc(int32(pid))
      p.mem = float64(ri.f[7])
      let np = Prev(start: ri.f[8], cpu: cpuNs, rd: ri.f[16], wr: ri.f[17], hasIo: true, energy: energy,
                    hasEnergy: hasE, statFd: -1)
      if s.prev.hasKey(int32(pid)):
        let old = s.prev[int32(pid)]
        if old.start == np.start and dt > 0:
          p.cpu = float32(float64(if cpuNs > old.cpu: cpuNs - old.cpu else: 0'u64) / 1e9 / dt * 100)
          let ord0 = if old.hasIo: old.rd else: 0'u64
          let owr0 = if old.hasIo: old.wr else: 0'u64
          p.rd = float64(if np.rd > ord0: np.rd - ord0 else: 0'u64) / dt
          p.wr = float64(if np.wr > owr0: np.wr - owr0 else: 0'u64) / dt
          if hasE and old.hasEnergy:
            p.watts = float32(float64(if energy > old.energy: energy - old.energy else: 0'u64) / 1e9 / dt)
      s.next[int32(pid)] = np
      s.list.add p

proc runCapture(argv: openArray[string], ms: uint64, outp: var string): bool =
  ## Run a program (no shell) and collect its stdout, waiting at most `ms`.
  var p: array[2, cint]
  if pipe(p) != 0: return false
  let pid = fork()
  if pid < 0:
    discard posix.close(p[0])
    discard posix.close(p[1])
    return false
  if pid == 0:
    discard dup2(p[1], 1)
    let devnull = posix.open("/dev/null", O_RDWR)
    if devnull >= 0:
      discard dup2(devnull, 0)
      discard dup2(devnull, 2)
    var av = allocCStringArray(argv)
    var envp = allocCStringArray([])
    discard execve(av[0], av, envp)
    exitnow(127)
  discard posix.close(p[1])
  defer: discard posix.close(p[0])
  let deadline = monoNs() + ms * 1_000_000
  var buf = newString(8192)
  while true:
    let now = monoNs()
    if now >= deadline: break
    var pfd = [TPollfd(fd: p[0], events: POLLIN, revents: 0)]
    if poll(addr pfd[0], 1, cint((deadline - now) div 1_000_000 + 1)) <= 0: break
    let n = read(p[0], addr buf[0], buf.len)
    if n <= 0: break
    outp.addBytes buf.toOpenArray(0, n - 1)
    if outp.len > 4 shl 20: break
  var st: cint
  if waitpid(pid, st, WNOHANG) == 0:
    discard kill(pid, SIGKILL)
    discard waitpid(pid, st, 0)
  true

proc sampleNet(s: Scanner, now: uint64) =
  ## Per-process network bytes from one run of nettop (macOS). Its counters
  ## are per open socket, so a closed socket lowers a total: such deltas
  ## count as 0.
  if not isMacos or not s.netOk: return
  let dt = if s.netLastNs > 0: float64(now - s.netLastNs) / 1e9 else: 0.0
  s.netLastNs = now
  var outp: string
  if not runCapture(["/usr/bin/nettop", "-P", "-L", "1", "-x", "-n", "-J", "bytes_in,bytes_out"], 1500, outp): return
  var cur: Table[int32, (uint64, uint64)]
  s.netRates.clear()
  for line in outp.split('\n'):
    var pid: int32
    var rx, tx: uint64
    if not parseNettopLine(line, pid, rx, tx): continue
    cur[pid] = (rx, tx)
    if dt > 0 and s.netPrev.hasKey(pid):
      let p = s.netPrev[pid]
      s.netRates[pid] = (float64(if rx > p[0]: rx - p[0] else: 0'u64) / dt,
                         float64(if tx > p[1]: tx - p[1] else: 0'u64) / dt)
  s.netPrev = cur

proc wantNet*(s: Scanner, now: uint64) =
  ## Keep network sampling on while a client sorts by network.
  if not isMacos or not s.netOk: return
  let was = now < s.netUntilNs
  s.netUntilNs = now + 10_000_000_000'u64
  if not was:
    s.netLastNs = 0
    s.sampleNet(now)

proc scan*(s: Scanner, now: uint64, cpuW: float64, hasW: bool) =
  ## Read every process; rates are against the previous scan. `cpuW` is the
  ## CPU package power for the Linux energy estimate (hasW false: none).
  let dt = if s.lastNs > 0 and now > s.lastNs: float64(now - s.lastNs) / 1e9 else: 0.0
  s.list.setLen(0)
  s.next.clear()
  s.unreadable = 0
  when isLinux: s.scanLinux(dt, cpuW, hasW)
  elif isMacos: s.scanMac(dt)
  s.closeFds(s.prev)   # processes that are gone
  swap(s.prev, s.next)
  s.windowS = dt
  s.lastNs = now
  s.periodNs = nextPeriod(s.periodNs, s.list.len + s.unreadable)
  if isMacos and now < s.netUntilNs and now - min(now, s.netLastNs) >= 4_900_000_000'u64: s.sampleNet(now)
  if isMacos and s.netRates.len > 0 and now < s.netUntilNs:
    for p in s.list.mitems:
      if s.netRates.hasKey(p.pid):
        let r = s.netRates[p.pid]
        p.rx = r[0]
        p.tx = r[1]

proc userName(s: Scanner, uid: uint32): string =
  ## uid -> user name, cached (getpwuid once per uid).
  if s.users.hasKey(uid): return s.users[uid]
  let pw = getpwuid(Uid(uid))
  result = if pw != nil and pw.pw_name != nil: utf8Prefix($pw.pw_name, 23) else: $uid
  s.users[uid] = result

proc write*(s: Scanner, outp: var string, key, n: int, args: bool) =
  ## Answer: header, then the top `n` rows for `key`.
  outp.add "sort=" & keyName(key) & "\nkeys=" & s.keysText() & "\nenergy=" &
    (if s.energyEst: "est" else: "measured") & "\nprocs=" & $(s.list.len + s.unreadable) & "\nunreadable=" &
    $s.unreadable & "\nwindow=" & zfmt(s.windowS, 2) &
    "\ninterval=" & $(s.periodNs div 1_000_000_000'u64) & "\n\n"
  let top = topN(s.list, key, min(n, 500))
  var t: string
  for i in top:
    var user = ""
    var a = ""
    when isLinux:
      if readAt(s.procFd, $s.list[i].pid & "/status", 2048, t):
        var uid: uint32
        if parseStatusUid(t, uid): user = s.userName(uid)
      if args:
        if readAt(s.procFd, $s.list[i].pid & "/cmdline", 512, t): a = cmdline(t, 512)
    elif isMacos:
      var nb: array[64, char]
      let k = proc_name(cint(s.list[i].pid), addr nb[0], uint32(nb.len))
      if k > 0: s.list[i].setName(nb.toOpenArray(0, int(k) - 1))
      var si: BsdShortInfo
      if proc_pidinfo(cint(s.list[i].pid), 13, 0, addr si, cint(sizeof(si))) == cint(sizeof(si)):
        user = s.userName(si.uid)
        if s.list[i].name.len == 0:
          var e = 0
          while e < si.comm.len and si.comm[e] != '\0': inc e
          s.list[i].setName(si.comm.toOpenArray(0, e - 1))
      if args:
        # the argument area includes the environment: it can be far over a
        # page, and a short buffer fails the call
        if s.argsBuf.len == 0: s.argsBuf = newString(256 * 1024)
        var len = csize_t(s.argsBuf.len)
        var mib = [cint(1), cint(49), cint(s.list[i].pid)]   # CTL_KERN, KERN_PROCARGS2
        if sysctl(addr mib[0], 3, addr s.argsBuf[0], addr len, nil, 0) == 0:
          a = procArgs2(s.argsBuf.toOpenArray(0, int(len) - 1), 512)
    writeRow(outp, s.list[i], user, a)

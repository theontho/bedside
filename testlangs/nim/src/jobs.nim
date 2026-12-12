## Per-job tracking for agent-coord leases (port of jobs.zig).
##
## Linux (cgroup v2), every 2 s: discover agent-coord job cgroups under the
## user manager (`agent-coord-<lease>-<pid>.scope` and the leases'
## `run_unit`/`unit` services), map them to lease id, label and requester
## from agent-coord's state.json (read-only), and sample cpu.stat,
## memory.current/peak, io.stat, pressure and NVML per-process VRAM/SM.
##
## macOS (no cgroups), every 2 s: read state.json when it changed, take one
## process table snapshot (sysctl KERN_PROC_ALL) and walk each lease's
## process tree from its pid (jobs_tree.nim), summing proc_pid_rusage: CPU
## time (own plus reaped children), phys_footprint, disk bytes and
## ri_energy_nj. Pressure and GPU fields are unavailable there (null in the
## JSON).
##
## Series go to jobs/<day>.vjs in 5-minute blocks; a summary line goes to
## jobs/<YYYY-MM>.jsonl when the job ends. See docs/FORMAT.md ("Job files").
##
## The job files (readJobSeries, appendSummaries, monthName) work on every
## platform; the tracker runs on Linux and macOS (newTracker is nil
## elsewhere). Fixes over Zig (as in the C port): names are kept whole (Zig
## cuts them at 96 bytes), untrusted times from files (lease grant, block
## starts, live.state, .vjs names) must be sane before any arithmetic,
## oversized scales are skipped, and monthName clamps to year 9999 (Zig
## 783f5bc overflowed a u16 year on a far-future 'j' `since`; fixed in Zig
## e778660, whose sorted summary order this file also follows).

import std/[json, options, math, strutils, algorithm]
import sys, codec, store, parse, config, collect, series, jobs_tree
when not isWindows:
  import std/posix
when isLinux:
  import nvml
when isMacos:
  import darwin

const
  interval* = 2'u32
  blockSlots* = 150'u32         ## 5 minutes per block
  gpuEvery = 10'i64
  maxJobs = 64
  seriesNames* = ["cpu", "cpu.sys", "mem", "io.r", "io.w", "psi.cpu", "psi.mem", "psi.io", "vram", "sm", "w"]
  seriesScales* = [100'u32, 100, 1, 1, 1, 1, 1, 1, 1, 1, 10]
  NS = seriesNames.len
  sCpu = 0
  sCpuSys = 1
  sMem = 2
  sIoR = 3
  sIoW = 4
  sPsiCpu = 5
  sVram = 8
  sSm = 9
  sW = 10
  nSpark = 60
  none32 = low(int32)

type
  Lease* = object
    id*, agent*, label*, repo*, runUnit*, unit*, locks*: string
    cores*, mem*, granted*: float64
    gpuLock*: bool
    pid*: int64   ## macOS: root of the job's process tree (0: none)

  Job = ref object
    lease: Lease
    unit: string
    fds: array[8, cint]   ## cpu.stat memory.current memory.peak io.stat cpu/mem/io.pressure cgroup.procs
    start, seenStart, lastSeen: int64
    # previous counters
    prevCpu: Option[CpuStat]
    prevIo: Option[array[2, uint64]]
    prevPsi: array[3, Option[uint64]]
    prevNs: uint64
    # last absolute readings (kept after the cgroup disappears)
    cpu: CpuStat
    io: array[2, uint64]
    psiUs: array[3, uint64]
    psiBase: array[3, Option[uint64]]
    cpuBase: Option[CpuStat]
    ioBase: Option[array[2, uint64]]
    memPeak: uint64
    memSum: float64
    memN: uint64
    coresMax: float64
    hist: array[256, uint32]   ## cores in 0.25 steps
    vramPeak: uint64
    smSum: float64
    smN: uint64
    gpuActiveS, eCpuJ, eGpuJ: float64
    # GPU readings of the current tick
    vramNow: uint64
    smNow: float64
    smSeen: bool
    cpuDeltaUs: float64
    # current block
    blockStart: int64
    blk: array[NS, array[int(blockSlots), int32]]
    blockUsed: bool
    # last values for the live view
    last: array[NS, int64]
    spark: array[nSpark, float32]   ## cores, last 2 minutes
    sparkHead: int
    alive: bool
    # macOS: the lease's process tree
    tree: ProcTree
    treeRoot: int32
    treeStart: uint64             ## the root's start time (µs), 0 until seen
    lifeBase: array[2, uint64]    ## tree CPU (ns) from before the grant
    prevE: Option[uint64]         ## energy counter (nJ) at the previous tick

  Tracker* = ref object
    cfg: Config
    jobs: seq[Job]
    leases: seq[Lease]
    stateMtime: int64
    stateCheckedNs: uint64
    # accumulated machine energy since the last job tick
    accBusyUs, accPkgJ: float64
    accPkgKnown: bool
    accGpuJ: array[8, float64]
    lastTick, lastGpuQuery, lastPersist, lastRetention: int64
    jobsDir*: string
    scratch: Scratch
    when isLinux:
      procsBuf: seq[ProcessInfo]
      putilBuf: seq[ProcessUtil]
    when isMacos:
      raw: seq[byte]
      procs: seq[ProcEntry]   ## sorted by ppid, then pid
      tbNum, tbDen: uint64
      v6Ok: bool
    restored: bool

# ---------------------------------------------------------------- profiling

var profNs*: array[8, uint64]   ## per-phase thread CPU time for `bench-jobs`
const profNames* = ["leases", "discover", "cgroups", "nvml", "files", "other", "nv.procs", "nv.util"]

proc cpuNs(): uint64 =
  when isWindows:
    monoNs()
  else:
    var ts: Timespec
    discard clock_gettime(CLOCK_THREAD_CPUTIME_ID, ts)
    uint64(ts.tv_sec) * 1_000_000_000'u64 + uint64(ts.tv_nsec)

proc mark(slot: int, t: var uint64) =
  let n = cpuNs()
  profNs[slot] += n - t
  t = n

# ---------------------------------------------------------------- JSON helpers

proc jsonStr*(b: var string, s: string) =
  b.add '"'
  for ch in s:
    case ch
    of '"': b.add "\\\""
    of '\\': b.add "\\\\"
    of '\n': b.add "\\n"
    of '\r': b.add "\\r"
    of '\t': b.add "\\t"
    of '\0'..'\x08', '\x0b', '\x0c', '\x0e'..'\x1f':
      const hex = "0123456789abcdef"
      b.add "\\u00"
      b.add hex[ord(ch) shr 4]
      b.add hex[ord(ch) and 15]
    else: b.add ch
  b.add '"'

proc kvRaw(b: var string, key, val: string) =
  ## Zig formats into a 128-byte buffer and writes "0" when it overflows.
  b.add ','
  jsonStr(b, key)
  b.add ':'
  b.add(if val.len > 128: "0" else: val)

proc kvI(b: var string, key: string, v: int64) = kvRaw(b, key, $v)
proc kvU(b: var string, key: string, v: uint64) = kvRaw(b, key, $v)
proc kvF(b: var string, key: string, prec: int, v: float64) = kvRaw(b, key, zfmt(v, prec))

proc leasesSlice*(data: string): Option[(int, int)] =
  ## Bounds [a, b) of the top-level "leases": [...] array of agent-coord's state.json.
  const key = "\"leases\""
  let at = data.find(key)
  if at < 0: return
  var i = at + key.len
  while i < data.len and data[i] != '[':
    if data[i] notin {' ', ':', '\n', '\t', '\r'}: return
    inc i
  let start = i
  var depth = 0
  var inStr = false
  while i < data.len:
    let ch = data[i]
    if inStr:
      if ch == '\\': inc i
      elif ch == '"': inStr = false
      inc i
      continue
    case ch
    of '"': inStr = true
    of '[', '{': inc depth
    of ']', '}':
      dec depth
      if depth == 0: return some((start, i + 1))
    else: discard
    inc i

proc nestingOk(s: string, limit: int): bool =
  ## std/json recurses per nesting level: refuse absurd depth before parsing.
  var depth = 0
  var inStr = false
  var i = 0
  while i < s.len:
    let ch = s[i]
    if inStr:
      if ch == '\\': inc i
      elif ch == '"': inStr = false
    elif ch == '"': inStr = true
    elif ch in {'[', '{'}:
      inc depth
      if depth > limit: return false
    elif ch in {']', '}'}: dec depth
    inc i
  true

const strMax = 255   ## Zig Str: NAME_MAX; text beyond it is cut on a UTF-8 boundary

proc jstr(o: JsonNode, k: string): string =
  let x = o.getOrDefault(k)
  if x != nil and x.kind == JString: utf8Prefix(x.getStr, strMax) else: ""

proc jnum(o: JsonNode, k: string): float64 =
  let x = o.getOrDefault(k)
  if x == nil: return 0
  case x.kind
  of JInt: float64(x.getBiggestInt)
  of JFloat: x.getFloat
  else: 0

proc parseLeases*(data: string, outp: var seq[Lease]): bool =
  ## The leases of a state.json text; false when it has none or is invalid.
  let sl = leasesSlice(data)
  if sl.isNone: return false
  let (a, b) = sl.get
  let text = data[a ..< b]
  if not nestingOk(text, 256): return false
  var v: JsonNode
  try:
    v = parseJson(text)
  except CatchableError:
    return false
  if v.kind != JArray: return false
  outp.setLen(0)
  for x in v.elems:
    if x.kind != JObject: continue
    var l = Lease(id: jstr(x, "id"), agent: jstr(x, "agent"), label: jstr(x, "label"), repo: jstr(x, "repo"),
                  runUnit: jstr(x, "run_unit"), unit: jstr(x, "unit"), cores: jnum(x, "cores"),
                  mem: jnum(x, "mem"), granted: jnum(x, "granted"))
    let pid = jnum(x, "pid")
    if pid >= 1 and pid <= float64(high(int32)): l.pid = int64(pid)
    let lk = x.getOrDefault("locks")
    if lk != nil and lk.kind == JArray:
      for item in lk.elems:
        if item.kind != JString: continue
        if item.getStr == "gpu": l.gpuLock = true
        # Zig joins them in a 96-byte buffer and stops at the first that overflows
        let piece = (if l.locks.len > 0: "," else: "") & item.getStr
        if l.locks.len + piece.len > 96: break
        l.locks.add piece
    if l.id.len > 0: outp.add l
  true

# ---------------------------------------------------------------- time helpers

proc civil(days: int64, y: var int64, m, d: var int) =
  ## Howard Hinnant's civil_from_days.
  let z = days + 719468
  let era = floorDiv64(z, 146097)
  let doe = z - era * 146097
  let yoe = (doe - doe div 1460 + doe div 36524 - doe div 146096) div 365
  let doy = doe - (365 * yoe + yoe div 4 - yoe div 100)
  let mp = (5 * doy + 2) div 153
  d = int(doy - (153 * mp + 2) div 5 + 1)
  m = int(if mp < 10: mp + 3 else: mp - 9)
  y = yoe + era * 400 + (if m <= 2: 1 else: 0)

proc monthName*(ts: int64): string =
  ## "YYYY-MM" (UTC) of a time, clamped to 1970-01 .. 9999-12.
  var y: int64
  var m, d: int
  # clamped to year 9999, as Zig since e778660 (its epoch helpers overflow)
  civil(floorDiv64(clamp(ts, 0'i64, 253_402_300_799'i64), 86400), y, m, d)
  result = $y
  while result.len < 4: result = "0" & result
  result.add '-'
  if m < 10: result.add '0'
  result.add $m

proc monthStart*(y, m: int64): int64 =
  ## Days from civil (Howard Hinnant), in seconds.
  let yy = if m <= 2: y - 1 else: y
  let era = floorDiv64(yy, 400)
  let yoe = yy - era * 400
  let mp = floorMod64(m + 9, 12)
  let doy = floorDiv64(153 * mp + 2, 5)
  let doe = yoe * 365 + floorDiv64(yoe, 4) - floorDiv64(yoe, 100) + doy
  (era * 146097 + doe - 719468) * 86400

proc grantTime*(granted: float64, now: int64): int64 =
  ## Unix time of a lease's grant (a float from state.json), or `now` when it
  ## is missing or not a plausible time.
  if not (granted > 0): return now
  let t = satI64(granted)
  if saneTime(t): t else: now

proc dayStart(ts: int64): int64 = ts - floorMod64(ts, 86400)

proc parseI64Name(s: string, v: var int64): bool =
  parseI64(s, Span(a: 0, b: s.len), v)

# ---------------------------------------------------------------- files

proc encodeBlock*(p: var string, scratch: var Scratch, lease, unit: string, start: int64,
                  blk: array[NS, array[int(blockSlots), int32]]): bool =
  p.addStrV(lease)
  p.addStrV(unit)
  p.addI64(start)
  p.addU32(interval)
  p.addU32(blockSlots)
  p.addVarint(uint64(NS))
  var v64: array[int(blockSlots), int64]
  for s in 0 ..< NS:
    p.addStrV(seriesNames[s])
    p.addVarint(uint64(seriesScales[s]))
    for i, x in blk[s]: v64[i] = if x == none32: MISSING else: int64(x)
    if not encodeColumn(scratch, p, v64): return false
  true

proc vjsFrame*(payload: string): string =
  ## u32 length, u32 CRC-32, payload (a .vjs record).
  result.addU32(uint32(payload.len))
  result.addU32(crc32(payload))
  result.add payload

iterator frames*(data: string): (int, int) =
  ## Payload bounds [a, b) of the CRC-valid records, stopping at the first bad one.
  var pos = 0
  while data.len - pos >= 8:
    let ln = rdLe32(data, pos)
    let crc = rdLe32(data, pos + 4)
    if uint64(ln) > uint64(data.len - pos - 8): break
    let a = pos + 8
    let b = a + int(ln)
    if crc32(data.toOpenArray(a, b - 1)) != crc: break
    yield (a, b)
    pos = b

proc readJobSeries*(dir, key: string, startHint: int64, res: var QResult): bool =
  ## Every block of job `key` (lease id or unit) from dir/*.vjs as a result at
  ## 2 s steps (at most ~4000 buckets).
  var days: seq[int64]
  for name in listDir(dir):
    if not name.endsWith(".vjs"): continue
    var d: int64
    if not parseI64Name(name[0 ..< name.len - 4], d) or not saneTime(d): continue
    if startHint > 0 and d + 86400 < startHint: continue
    days.add d
  days.sort()
  var lo = high(int64)
  var hi = low(int64)
  var blocks: seq[string]
  var data: string
  for d in days:
    if not readFileMax(dir & "/" & $d & ".vjs", 1 shl 30, data): continue
    for (a, b) in frames(data):
      var r = initReader(data.toOpenArray(a, b - 1))
      try:
        let lease = r.strV()
        let unit = r.strV()
        if lease != key and unit != key: continue
        let st = r.i64()
        if not saneTime(st): continue
        lo = min(lo, st)
        hi = max(hi, st + int64(blockSlots * interval))
        blocks.add data[a ..< b]
      except CorruptError:
        continue
  if startHint > 0 and saneTime(startHint):
    lo = min(lo, startHint - floorMod64(startHint, int64(interval)))
    hi = max(hi, nowS() + int64(interval))
  if lo > hi:
    lo = 0
    hi = int64(interval)
  # keep at most ~4000 buckets (Zig's u32 step cast panics on huge spans)
  var step = max(int64(interval), floorDiv64(hi - lo + 3999, 4000))
  if step > 4_000_000_000'i64:
    step = 4_000_000_000'i64
    lo = hi - step * 4000
  let aligned = step + floorMod64(int64(interval) - floorMod64(step, int64(interval)), int64(interval))
  res = newResult(seriesNames, lo, hi, uint32(aligned), "job")
  for i in 0 ..< NS: res.series[i].scale = seriesScales[i]
  var u: seq[uint64]
  var col: array[int(blockSlots), int64]
  for payload in blocks:
    var r = initReader(payload)
    try:
      discard r.strV()
      discard r.strV()
      let st = r.i64()
      let iv = r.u32()
      let n = r.u32()
      if n != blockSlots or iv != interval: continue
      let ns = r.varint()
      var k = 0'u64
      while k < ns:
        let name = r.strV()
        let scale = r.varint()
        decodeColumn(r, col, u)
        inc k
        if scale == 0 or scale > uint64(high(uint32)): continue
        for si, sn in seriesNames:
          if sn == name: res.addRawSlots(si, st, iv, col, uint32(scale))
    except CorruptError:
      continue
  true

proc appendSummaries*(dir: string, since: int64, outp: var string) =
  ## Append summary objects (comma-separated) ended at or after `since`, from
  ## dir/YYYY-MM.jsonl in name order (Zig 783f5bc used directory order; it
  ## sorts since e778660).
  let sinceMonth = monthName(since)
  var first = true
  var data: string
  var names = listDir(dir)
  names.sort()
  for name in names:
    if name.len != 13 or not name.endsWith(".jsonl"): continue
    if name[0 ..< 7] < sinceMonth: continue
    if not readFileMax(dir & "/" & name, 256 shl 20, data): continue
    var it = initTok(data)
    var line: Span
    while nextLine(data, it, line):
      if line.len < 2 or data[line.a] != '{' or data[line.b - 1] != '}': continue
      var e = -1
      const pat = "\"end\":"
      for i in line.a .. line.b - pat.len:
        if startsWith(data, Span(a: i, b: line.b), pat):
          e = i
          break
      if e < 0: continue
      var k = e + pat.len
      while k < line.b and data[k] in {'0'..'9', '-'}: inc k
      var en: int64
      if not parseI64(data, Span(a: e + pat.len, b: k), en): continue
      if en < since: continue
      if not first: outp.add ','
      first = false
      outp.add data[line.a ..< line.b]

# ---------------------------------------------------------------- job JSON

proc coresP95(j: Job): float64 =
  var n = 0'u64
  for x in j.hist: n += uint64(x)
  if n == 0: return 0
  let target = (n * 95 + 99) div 100
  var acc = 0'u64
  for i, x in j.hist:
    acc += uint64(x)
    if acc >= target: return float64(i) / 4
  j.coresMax

proc commonJson(b: var string, j: Job, now: int64) =
  b.add "{\"v\":1,\"lease\":"
  jsonStr(b, j.lease.id)
  b.add ",\"unit\":"
  jsonStr(b, j.unit)
  b.add ",\"label\":"
  jsonStr(b, j.lease.label)
  b.add ",\"as\":"
  jsonStr(b, j.lease.agent)
  b.add ",\"repo\":"
  jsonStr(b, j.lease.repo)
  b.add ",\"locks\":"
  jsonStr(b, j.lease.locks)
  kvI(b, "start", j.start)
  kvI(b, "wall", now - j.start)
  kvF(b, "res_cores", 2, j.lease.cores)
  kvF(b, "res_mem", 0, j.lease.mem)
  let base = if j.cpuBase.isSome: j.cpuBase.get else: j.cpu
  let userS = float64(subSat(j.cpu.userUs, base.userUs)) / 1e6
  let sysS = float64(subSat(j.cpu.systemUs, base.systemUs)) / 1e6
  # CPU time since the cgroup was created when we saw it from the start
  let totalUser = float64(j.cpu.userUs) / 1e6
  let totalSys = float64(j.cpu.systemUs) / 1e6
  kvF(b, "cpu_user_s", 1, totalUser)
  kvF(b, "cpu_sys_s", 1, totalSys)
  kvF(b, "cpu_seen_s", 1, userS + sysS)
  let wall = float64(max(now - j.start, 1))
  # without a grant time the cgroup may predate what we saw: use observed CPU only
  let avg = if j.lease.granted > 0: (totalUser + totalSys) / wall
            else: (userS + sysS) / float64(max(now - j.seenStart, 1))
  kvF(b, "cores_avg", 2, avg)
  kvF(b, "cores_p95", 2, coresP95(j))
  kvF(b, "cores_max", 2, j.coresMax)
  kvU(b, "mem_peak", j.memPeak)
  kvF(b, "mem_avg", 0, if j.memN > 0: j.memSum / float64(j.memN) else: 0)
  kvU(b, "io_r", j.io[0])
  kvU(b, "io_w", j.io[1])
  if j.tree != nil:
    # macOS process trees: no pressure, no per-process GPU
    b.add ",\"psi_cpu_s\":null,\"psi_mem_s\":null,\"psi_io_s\":null,\"vram_peak\":null,\"sm_avg\":null,\"gpu_active_s\":null"
  else:
    kvF(b, "psi_cpu_s", 1, float64(j.psiUs[0]) / 1e6)
    kvF(b, "psi_mem_s", 1, float64(j.psiUs[1]) / 1e6)
    kvF(b, "psi_io_s", 1, float64(j.psiUs[2]) / 1e6)
    kvU(b, "vram_peak", j.vramPeak)
    kvF(b, "sm_avg", 1, if j.smN > 0: j.smSum / float64(j.smN) else: 0)
    kvF(b, "gpu_active_s", 0, j.gpuActiveS)
  kvF(b, "e_cpu_wh", 3, j.eCpuJ / 3600)
  kvF(b, "e_gpu_wh", 3, j.eGpuJ / 3600)
  kvF(b, "e_wh", 3, (j.eCpuJ + j.eGpuJ) / 3600)

proc f32fmt*(x: float32, prec: int): string =
  ## Zig formats an f32 from its shortest f32 digits: find them, then format
  ## that decimal as f64.
  var v = float64(x)
  for p in 1 .. 9:
    let s = formatFloat(float64(x), ffScientific, p - 1)
    var y: float64
    try: y = parseFloat(s)
    except ValueError: continue
    if float32(y) == x:
      v = y
      break
  zfmt(v, prec)

proc liveJson(b: var string, j: Job, now: int64) =
  commonJson(b, j, now)
  b.add ",\"now\":{"
  var first = true
  for s in 0 ..< NS:
    if j.last[s] == MISSING: continue
    if not first: b.add ','
    first = false
    jsonStr(b, seriesNames[s])
    let t = ":" & zfmt(float64(j.last[s]) / float64(seriesScales[s]))
    b.add(if t.len > 64: "0" else: t)
  b.add "},\"spark\":["
  for i in 0 ..< nSpark:
    if i > 0: b.add ','
    let x = j.spark[(j.sparkHead + i) mod nSpark]
    if x.isNaN: b.add "null"
    else:
      let t = f32fmt(x, 2)
      b.add(if t.len > 32: "null" else: t)
  b.add "]}"

# ---------------------------------------------------------------- tracker

when not isWindows:
  proc openRead(p: string): cint = posix.open(p.cstring, O_RDONLY or O_CLOEXEC)

proc appendFile(path: string, data: string): bool =
  var fd = openWriteAppend(path)
  if not fileValid(fd): return false
  result = writeAllFile(fd, data)
  discard fsyncFile(fd)
  closeFile(fd)

proc clearBlock(j: Job, start: int64) =
  j.blockStart = start
  for col in j.blk.mitems:
    for x in col.mitems: x = none32
  j.blockUsed = false

proc closeJob(j: Job) =
  when not isWindows:
    for fd in j.fds.mitems:
      if fd >= 0: discard posix.close(fd)
      fd = -1

proc flushBlock(t: Tracker, j: Job) =
  ## Append the job's current block to jobs/<day>.vjs (framed, CRC-checked).
  if not j.blockUsed: return
  var p: string
  if not encodeBlock(p, t.scratch, j.lease.id, j.unit, j.blockStart, j.blk): return
  if appendFile(t.jobsDir & "/" & $dayStart(j.blockStart) & ".vjs", vjsFrame(p)): j.blockUsed = false

proc record(t: Tracker, j: Job, now: int64, s: int, v: int64) =
  if now >= j.blockStart + int64(blockSlots * interval):
    t.flushBlock(j)
    j.clearBlock(now - floorMod64(now, int64(interval)))
  if now < j.blockStart: return
  let slot = (now - j.blockStart) div int64(interval)
  if slot >= int64(blockSlots): return
  j.blk[s][int(slot)] = int32(clamp(v, int64(low(int32)) + 1, int64(high(int32))))
  j.blockUsed = true
  j.last[s] = v

proc persist(t: Tracker) =
  ## Persist live accumulators so a daemon restart keeps job energy and peaks.
  var b = ""
  for j in t.jobs:
    if not j.alive: continue
    let line = j.unit & " " & $j.start & " " & zfmt(j.eCpuJ, 3) & " " & zfmt(j.eGpuJ, 3) & " " &
      zfmt(j.coresMax, 3) & " " & $j.memPeak & " " & $j.vramPeak & " " & zfmt(j.smSum, 1) & " " & $j.smN &
      " " & zfmt(j.gpuActiveS, 1) & "\n"
    if line.len > 512: continue   # Zig's line buffer
    b.add line
  discard writeAtomic(t.jobsDir, "live.state", b)

proc tokF(s: string, t: var Tok): float64 =
  var f: Span
  if not nextTok(s, t, f, {' '}): return 0
  var x: float64
  if parseF64(s, f, x): x else: 0

proc tokU(s: string, t: var Tok): uint64 =
  var f: Span
  if not nextTok(s, t, f, {' '}): return 0
  var x: uint64
  if parseU64(s, f, x): x else: 0

proc restore(t: Tracker, j: Job) =
  var data: string
  if not readFileMax(t.jobsDir & "/live.state", 1 shl 20, data): return
  var it = initTok(data)
  var line: Span
  while nextLine(data, it, line):
    var f = initTok(line)
    var unit, st: Span
    if not nextTok(data, f, unit, {' '}) or not eq(data, unit, j.unit): continue
    var start: int64
    # Zig: a missing field reads as "0"; an unparsable one keeps the start
    if not nextTok(data, f, st, {' '}): j.start = 0
    elif parseI64(data, st, start) and saneTime(start): j.start = start
    j.eCpuJ = tokF(data, f)
    j.eGpuJ = tokF(data, f)
    j.coresMax = tokF(data, f)
    j.memPeak = tokU(data, f)
    j.vramPeak = tokU(data, f)
    j.smSum = tokF(data, f)
    j.smN = tokU(data, f)
    j.gpuActiveS = tokF(data, f)
    return

proc retention(t: Tracker, now: int64) =
  let cutoff = satSub(now, t.cfg.jobsRetention)
  var old: seq[string]
  for name in listDir(t.jobsDir):
    var isOld = false
    if name.endsWith(".vjs"):
      var s: int64
      if not parseI64Name(name[0 ..< name.len - 4], s) or not saneTime(s): continue
      isOld = s + 86400 < cutoff
    elif name.endsWith(".jsonl") and name.len == 13:
      # YYYY-MM.jsonl: drop when the whole month is past the cutoff
      var y, m: int64
      if not parseI64Name(name[0 ..< 4], y) or not parseI64Name(name[5 ..< 7], m): continue
      isOld = monthStart(if m == 12: y + 1 else: y, if m == 12: 1 else: m + 1) < cutoff
    if isOld and name.len < 64: old.add name
  for name in old: discard posixUnlink(t.jobsDir & "/" & name)

proc makeTracker(cfg: Config): Tracker =
  let dir = cfg.dataDir & "/jobs"
  if not mkdirp(dir): return nil
  result = Tracker(cfg: cfg, jobsDir: dir)
  when isLinux:
    result.procsBuf = newSeq[ProcessInfo](256)
    result.putilBuf = newSeq[ProcessUtil](256)
  when isMacos:
    result.tbNum = 1
    result.tbDen = 1
    var tb: TimebaseInfo
    if mach_timebase_info(addr tb) == 0 and tb.denom > 0:
      result.tbNum = uint64(tb.numer)
      result.tbDen = uint64(tb.denom)

proc newTracker*(cfg: Config, col: Collector): Tracker =
  ## The job tracker, or nil when unsupported (not Linux or macOS), disabled
  ## (cfg.jobs false) or its directory cannot be made.
  when not (isLinux or isMacos):
    nil
  else:
    if not cfg.jobs: return nil
    makeTracker(cfg)

proc close*(t: Tracker) =
  ## At daemon exit: persist accumulators, flush blocks and close cgroup files.
  if t == nil: return
  t.persist()
  for j in t.jobs:
    t.flushBlock(j)
    closeJob(j)
  t.jobs.setLen(0)

proc liveCount*(t: Tracker): int =
  if t == nil: return 0
  for j in t.jobs:
    if j.alive: inc result

when isLinux or isMacos:
  proc refreshLeases(t: Tracker, force: bool) =
    ## Re-read the leases from state.json if it changed (rate-limited).
    let nowNs = monoNs()
    if not force and nowNs - t.stateCheckedNs < 60'u64 * 1_000_000_000'u64: return
    t.stateCheckedNs = nowNs
    let path = t.cfg.agentCoordDir & "/state.json"
    let mt = mtimeNs(path)
    if mt == low(int64) or mt == t.stateMtime: return
    var data: string
    if not readFileMax(path, 64 shl 20, data): return
    var ls: seq[Lease]
    if not parseLeases(data, ls): return
    t.leases = ls
    t.stateMtime = mt

  proc findLease(t: Tracker, id: string): int =
    for i, l in t.leases:
      if l.id == id: return i
    -1

  proc findLeaseByUnit(t: Tracker, unit: string): int =
    for i, l in t.leases:
      if (l.runUnit.len > 0 and l.runUnit == unit) or (l.unit.len > 0 and l.unit == unit): return i
    -1

  proc findJob(t: Tracker, unit: string): Job =
    for j in t.jobs:
      if j.unit == unit: return j
    nil

  proc openFds(j: Job, cdir: string) =
    const files = ["cpu.stat", "memory.current", "memory.peak", "io.stat", "cpu.pressure", "memory.pressure",
                   "io.pressure", "cgroup.procs"]
    for i, f in files: j.fds[i] = openRead(cdir & "/" & f)

  proc addJob(t: Tracker, lease: Lease, unit, cdir: string, now: int64) =
    # a restarted managed unit keeps its lease: reuse the finished entry
    for j in t.jobs:
      if j.lease.id == lease.id and lease.id.len > 0:
        closeJob(j)
        j.unit = unit
        j.alive = true
        j.prevCpu = none(CpuStat)
        j.prevIo = none(array[2, uint64])
        j.prevPsi = [none(uint64), none(uint64), none(uint64)]
        j.cpuBase = none(CpuStat)
        j.ioBase = none(array[2, uint64])
        j.psiBase = [none(uint64), none(uint64), none(uint64)]
        openFds(j, cdir)
        return
    # granted comes from another program's file: only a sane time is used
    let j = Job(lease: lease, unit: unit, seenStart: now, lastSeen: now, alive: true,
                start: grantTime(lease.granted, now))
    for fd in j.fds.mitems: fd = -1
    for x in j.last.mitems: x = MISSING
    for x in j.spark.mitems: x = NaN.float32
    j.clearBlock(now - floorMod64(now, int64(interval)))
    openFds(j, cdir)
    t.jobs.add j
    t.restore(j)

  proc discover(t: Tracker, now: int64) =
    let root = t.cfg.cgroupRoot
    for slice in listDir(root):
      if not slice.endsWith(".slice"): continue
      let sdir = root & "/" & slice
      for unit in listDir(sdir):
        let isScope = unit.startsWith("agent-coord-L") and unit.endsWith(".scope")
        let isService = unit.endsWith(".service") and unit != "agent-coord.service"
        if not isScope and not isService: continue
        if unit.len > strMax: continue
        let known = t.findJob(unit)
        if known != nil:
          known.lastSeen = now
          continue
        var lease: Lease
        if isScope:
          let rest = unit["agent-coord-".len .. ^1]
          let dash = rest.find('-')
          let id = if dash >= 0: rest[0 ..< dash] else: rest
          var li = t.findLease(id)
          if li < 0:
            t.refreshLeases(true)
            li = t.findLease(id)
          lease = if li >= 0: t.leases[li] else: Lease(id: utf8Prefix(id, strMax))
        else:
          let li = t.findLeaseByUnit(unit)
          if li < 0: continue
          lease = t.leases[li]
        if t.jobs.len >= maxJobs: return
        t.addJob(lease, unit, sdir & "/" & unit, now)

  proc readJobFd(fd: cint, buf: var string): bool =
    if fd < 0: return false
    if buf.len < 4096: buf.setLen(4096)
    while true:
      let n = preadAll(fd, buf)
      if n < 0: return false
      if n < buf.len or buf.len >= 1 shl 20:
        buf.setLen(n)
        return true
      buf.setLen(buf.len * 2)

  proc recordCpu(t: Tracker, j: Job, now: int64, dt: float64, cs: CpuStat)
  proc recordMem(t: Tracker, j: Job, now: int64, v: uint64)
  proc recordIo(t: Tracker, j: Job, now: int64, dt: float64, io: array[2, uint64])

  proc sampleJob(t: Tracker, j: Job, nowNs: uint64) =
    var buf = newString(4096)
    let dt = if j.prevNs > 0: float64(nowNs - j.prevNs) / 1e9 else: 0.0
    j.cpuDeltaUs = 0
    let now = nowS()
    if not readJobFd(j.fds[0], buf):
      j.alive = false
      return
    j.lastSeen = now
    t.recordCpu(j, now, dt, parseCpuStat(buf))
    var v: uint64
    if readJobFd(j.fds[1], buf) and parseU64(buf, trim(buf, whole(buf), {' ', '\n'}), v):
      t.recordMem(j, now, v)
    if readJobFd(j.fds[2], buf) and parseU64(buf, trim(buf, whole(buf), {' ', '\n'}), v):
      j.memPeak = max(j.memPeak, v)
    if readJobFd(j.fds[3], buf):
      t.recordIo(j, now, dt, parseIoStat(buf))
    for k in 0 .. 2:
      if not readJobFd(j.fds[4 + k], buf): continue
      let ps = parsePressure(buf)
      if ps.someUs.isNone: continue
      let pv = ps.someUs.get
      if j.psiBase[k].isNone: j.psiBase[k] = some(pv)
      if j.prevPsi[k].isSome and dt > 0:
        t.record(j, now, sPsiCpu + k, f2i(min(100.0, float64(subSat(pv, j.prevPsi[k].get)) / (dt * 1e4))))
      j.prevPsi[k] = some(pv)
      j.psiUs[k] = pv
    j.prevNs = nowNs

  proc recordCpu(t: Tracker, j: Job, now: int64, dt: float64, cs: CpuStat) =
    ## Cumulative CPU of a job: the cpu and cpu.sys series, peaks, sparkline.
    if j.cpuBase.isNone: j.cpuBase = some(cs)
    if j.prevCpu.isSome and dt > 0:
      let p = j.prevCpu.get
      let d = float64(subSat(cs.usageUs, p.usageUs))
      j.cpuDeltaUs = d
      let cores = d / 1e6 / dt
      t.record(j, now, sCpu, f2i(cores * 100))
      t.record(j, now, sCpuSys, f2i(float64(subSat(cs.systemUs, p.systemUs)) / 1e6 / dt * 100))
      j.coresMax = max(j.coresMax, cores)
      let b = clampInt(min(255.0, round(cores * 4)), 255)
      j.hist[b] = j.hist[b] + 1
      j.spark[j.sparkHead] = float32(cores)
      j.sparkHead = (j.sparkHead + 1) mod nSpark
    j.prevCpu = some(cs)
    j.cpu = cs

  proc recordMem(t: Tracker, j: Job, now: int64, v: uint64) =
    ## Memory in use now (bytes): the mem series, average and peak.
    t.record(j, now, sMem, int64(v shr 20))
    j.memSum += float64(v)
    inc j.memN
    j.memPeak = max(j.memPeak, v)

  proc recordIo(t: Tracker, j: Job, now: int64, dt: float64, io: array[2, uint64]) =
    ## Cumulative disk bytes read and written: the io.r and io.w series.
    if j.ioBase.isNone: j.ioBase = some(io)
    if j.prevIo.isSome and dt > 0:
      let p = j.prevIo.get
      t.record(j, now, sIoR, f2i(sig(float64(subSat(io[0], p[0])) / 1024 / dt, 2)))
      t.record(j, now, sIoW, f2i(sig(float64(subSat(io[1], p[1])) / 1024 / dt, 2)))
    j.prevIo = some(io)
    j.io = io

  when isLinux:
    proc jobOfPid(t: Tracker, pid: uint32): int =
      var ok: bool
      let text = readSmallOpt("/proc/" & $pid & "/cgroup", ok)
      if not ok: return -1
      let cg = cgroupV2Path(text)
      if cg.isNone: return -1
      for i, j in t.jobs:
        if j.alive and j.unit in cg.get: return i
      -1

    proc sampleGpu(t: Tracker, col: Collector, now: int64) =
      ## Map NVML per-process VRAM and SM util to jobs via /proc/PID/cgroup.
      ## NVML per-process queries cost ~1.5 ms each, so they run every 10 s
      ## and the values are held in between (also skipped with no job running).
      let nv = col.nv
      if nv == nil: return
      var any = false
      for j in t.jobs: any = any or j.alive
      if any and now - t.lastGpuQuery >= gpuEvery:
        t.lastGpuQuery = now
        for j in t.jobs:
          j.vramNow = 0
          j.smNow = 0
          j.smSeen = false
        for d in 0 ..< nv.n:
          var pt = cpuNs()
          let np = nv.processes(d, t.procsBuf)
          mark(6, pt)
          for p in t.procsBuf.toOpenArray(0, np - 1):
            let ji = t.jobOfPid(uint32(p.pid))
            if ji < 0: continue
            if uint64(p.usedGpuMemory) < (1'u64 shl 50):
              t.jobs[ji].vramNow = addSatU(t.jobs[ji].vramNow, uint64(p.usedGpuMemory))
          mark(6, pt)
          let nu = nv.processUtil(d, t.putilBuf)
          mark(7, pt)
          # several samples per pid are possible: average them per pid
          for k in 0 ..< nu:
            let u = t.putilBuf[k]
            var dup = false
            for e in t.putilBuf.toOpenArray(0, k - 1): dup = dup or e.pid == u.pid
            if dup: continue
            var sum, cnt: float64
            for e in t.putilBuf.toOpenArray(k, nu - 1):
              if e.pid == u.pid:
                sum += float64(e.smUtil)
                cnt += 1
            let ji = t.jobOfPid(uint32(u.pid))
            if ji < 0: continue
            t.jobs[ji].smNow += sum / cnt
            t.jobs[ji].smSeen = true
        for j in t.jobs: j.smNow = min(j.smNow, 100)
      for j in t.jobs:
        if not j.alive: continue
        j.vramPeak = max(j.vramPeak, j.vramNow)
        if j.smSeen:
          j.smSum += j.smNow
          inc j.smN
          if j.smNow > 0: j.gpuActiveS += float64(interval)

  proc finish(t: Tracker, j: Job, now: int64) =
    t.flushBlock(j)
    closeJob(j)
    var b = ""
    commonJson(b, j, now)
    kvI(b, "end", now)
    b.add "}\n"
    discard appendFile(t.jobsDir & "/" & monthName(now) & ".jsonl", b)

when isMacos:
  # ---------------------------------------------------------------- macOS trees

  proc tableLoad(t: Tracker): bool =
    ## The process table: one KERN_PROC_ALL snapshot, sorted by ppid. struct
    ## kinfo_proc (LP64, arm64 and x86_64) is 648 bytes; kp_proc.p_starttime
    ## (timeval) at 0, p_pid at 40, kp_eproc.e_ppid at 560.
    const kp = 648
    t.procs.setLen(0)
    var mib = [cint(1), 14, 0]   # CTL_KERN, KERN_PROC, KERN_PROC_ALL
    for tries in 0 ..< 4:
      var need: csize_t = 0
      if t.raw.len < 64 * kp:
        if sysctl(addr mib[0], 3, nil, addr need, nil, 0) != 0: return false
        t.raw.setLen(int(need) + int(need) div 4 + 16 * kp)
      var n = csize_t(t.raw.len)
      if sysctl(addr mib[0], 3, addr t.raw[0], addr n, nil, 0) != 0:
        # ENOMEM: the table grew past the buffer
        need = 0
        if sysctl(addr mib[0], 3, nil, addr need, nil, 0) != 0: return false
        t.raw.setLen(max(int(need) + int(need) div 4, t.raw.len * 2))
        continue
      for i in 0 ..< int(n) div kp:
        var sec: int64
        var usec, pid, ppid: int32
        copyMem(addr sec, addr t.raw[i * kp], 8)
        copyMem(addr usec, addr t.raw[i * kp + 8], 4)
        copyMem(addr pid, addr t.raw[i * kp + 40], 4)
        copyMem(addr ppid, addr t.raw[i * kp + 560], 4)
        t.procs.add ProcEntry(pid: pid, ppid: ppid,
                              startUs: uint64(max(sec, 0)) * 1_000_000'u64 + uint64(max(usec, 0)))
      sortProcEntries(t.procs)
      return true
    false

  proc readUsage(t: Tracker, pid: int32, u: var ProcUsage): bool =
    ## proc_pid_rusage: v6 for energy, v4 before macOS 14.
    var ri: RusageV6
    var v6 = true
    if proc_pid_rusage(cint(pid), 6, addr ri) != 0:
      v6 = false
      if t.v6Ok or proc_pid_rusage(cint(pid), 4, addr ri) != 0: return false
    if v6: t.v6Ok = true
    let num = t.tbNum
    let den = t.tbDen
    proc ns(x: uint64): uint64 = (if x > high(uint64) div num: high(uint64) else: x * num) div den
    u = ProcUsage(u: ns(ri.f[0]), s: ns(ri.f[1]), cu: ns(ri.f[10]), cs: ns(ri.f[11]), rd: ri.f[16],
                  wr: ri.f[17], e: (if v6: ri.f[40] else: 0), mem: ri.f[7], hasE: v6)
    true

  proc jobOfLease(t: Tracker, id: string): Job =
    for j in t.jobs:
      if j.lease.id == id: return j
    nil

  proc treeUnit(l: Lease): string =
    if l.runUnit.len > 0: l.runUnit
    elif l.unit.len > 0: l.unit
    else: "pid-" & $l.pid

  proc sampleTree(t: Tracker, j: Job, now: int64, nowNs: uint64) =
    let tr = j.tree
    if j.treeStart == 0:
      for p in t.procs:
        if p.pid == j.treeRoot: j.treeStart = p.startUs
      if j.treeStart == 0:
        j.alive = false
        return
    let rd = proc(pid: int32, u: var ProcUsage): bool = t.readUsage(pid, u)
    if not tr.sample(t.procs, j.treeRoot, j.treeStart, rd):
      j.alive = false
      return
    j.lastSeen = now
    let dt = if j.prevNs > 0: float64(nowNs - j.prevNs) / 1e9 else: 0.0
    j.cpuDeltaUs = 0
    # a root older than the grant (hold --pid of a shell): its earlier CPU
    # time is not the job's
    if j.cpuBase.isNone:
      let rootS = float64(j.treeStart) / 1e6
      if j.lease.granted > 0 and rootS < j.lease.granted - 2: j.lifeBase = [tr.u, tr.s]
    var cs: CpuStat
    cs.userUs = subSat(tr.u, j.lifeBase[0]) div 1000
    cs.systemUs = subSat(tr.s, j.lifeBase[1]) div 1000
    cs.usageUs = cs.userUs + cs.systemUs
    t.recordCpu(j, now, dt, cs)
    t.recordMem(j, now, tr.mem)
    t.recordIo(j, now, dt, [tr.rd, tr.wr])
    if tr.hasE:
      if j.prevE.isSome and dt > 0:
        let ej = float64(subSat(tr.e, j.prevE.get)) / 1e9
        j.eCpuJ += ej
        t.record(j, now, sW, f2i(ej / dt * 10))
      j.prevE = some(tr.e)
    j.prevNs = nowNs

  proc tickTrees(t: Tracker, now: int64, pt: var uint64) =
    ## Leases with a pid become jobs; each job's process tree is walked in
    ## one process table snapshot.
    t.refreshLeases(true)
    mark(0, pt)
    for j in t.jobs: j.alive = false
    var wantNew = false
    for l in t.leases:
      if l.pid <= 0: continue
      let j = t.jobOfLease(l.id)
      if j == nil:
        wantNew = true
        continue
      if int64(j.treeRoot) != l.pid:
        # the lease's pid changed (a restarted unit or pidfile): follow the
        # new tree; the job's totals keep counting
        j.treeRoot = int32(l.pid)
        j.treeStart = 0
        j.tree.clear()
        j.unit = utf8Prefix(treeUnit(l), strMax)
      j.alive = true
    var any = wantNew
    for j in t.jobs: any = any or j.alive
    if not any or not t.tableLoad(): return
    mark(1, pt)
    # a lease becomes a job once its process is seen (a lease whose process
    # has ended is not tracked again)
    if wantNew:
      for l in t.leases:
        if l.pid <= 0 or t.jobOfLease(l.id) != nil: continue
        if t.jobs.len >= maxJobs: break
        var seen = false
        for p in t.procs: seen = seen or int64(p.pid) == l.pid
        if not seen: continue
        let j = Job(lease: l, unit: utf8Prefix(treeUnit(l), strMax), seenStart: now, lastSeen: now,
                    alive: true, start: grantTime(l.granted, now), tree: ProcTree(), treeRoot: int32(l.pid))
        for fd in j.fds.mitems: fd = -1
        for x in j.last.mitems: x = MISSING
        for x in j.spark.mitems: x = NaN.float32
        j.clearBlock(now - floorMod64(now, int64(interval)))
        t.jobs.add j
        t.restore(j)
    let nowNs = monoNs()
    for j in t.jobs:
      if j.alive: t.sampleTree(j, now, nowNs)
    mark(2, pt)

proc endTick(t: Tracker, now: int64, pt: var uint64)

proc tick*(t: Tracker, now: int64, col: Collector) =
  ## Called every daemon tick (1 s); samples jobs every 2 s.
  if t == nil: return
  when isMacos:
    if floorMod64(now, int64(interval)) != 0: return
    t.restored = true
    var ptm = cpuNs()
    t.tickTrees(now, ptm)
    t.endTick(now, ptm)
  else:
    let sh = col.shared
    t.accBusyUs += sh.busyUs
    if not sh.pkgW.isNaN:
      t.accPkgJ += sh.pkgW * sh.dtS
      t.accPkgKnown = true
    for i in 0 ..< min(8, sh.gpuW.len):
      if not sh.gpuW[i].isNaN: t.accGpuJ[i] += sh.gpuW[i] * sh.dtS
    if floorMod64(now, int64(interval)) != 0: return
    t.restored = true
    var pt = cpuNs()
    when isLinux:
      t.refreshLeases(false)
      mark(0, pt)
      t.discover(now)
      mark(1, pt)
      let nowNs = monoNs()
      # per-job cgroup counters
      var totalJobCpu = 0.0
      for j in t.jobs:
        if not j.alive: continue
        t.sampleJob(j, nowNs)
        totalJobCpu += j.cpuDeltaUs
      mark(2, pt)
      t.sampleGpu(col, now)
      mark(3, pt)
    else:
      let totalJobCpu = 0.0
    # energy apportioning
    let busy = max(t.accBusyUs, totalJobCpu)
    var smTotal = 0.0
    var lockHolders = 0
    for j in t.jobs:
      if not j.alive: continue
      if j.smSeen: smTotal += j.smNow
      if j.lease.gpuLock: inc lockHolders
    var gpuJ = 0.0
    for x in t.accGpuJ: gpuJ += x
    for j in t.jobs:
      if not j.alive: continue
      var ej = 0.0
      if t.accPkgKnown and busy > 0: ej = t.accPkgJ * (j.cpuDeltaUs / busy)
      var eg = 0.0
      if smTotal > 0: eg = gpuJ * (j.smNow / smTotal)
      elif lockHolders > 0 and j.lease.gpuLock: eg = gpuJ / float64(lockHolders)
      j.eCpuJ += ej
      j.eGpuJ += eg
      let w = (ej + eg) / float64(interval)
      t.record(j, now, sW, f2i(w * 10))
      if j.vramNow > 0 or j.smSeen:
        t.record(j, now, sVram, int64(j.vramNow shr 20))
        t.record(j, now, sSm, f2i(j.smNow))
    t.accBusyUs = 0
    t.accPkgJ = 0
    t.accPkgKnown = false
    for x in t.accGpuJ.mitems: x = 0
    t.endTick(now, pt)

proc endTick(t: Tracker, now: int64, pt: var uint64) =
  ## Drop finished jobs (summary line), persist and apply retention.
  # finished jobs: cgroup (or process tree) gone (swap-remove, as Zig, so
  # the order matches)
  var i = 0
  while i < t.jobs.len:
    let j = t.jobs[i]
    if not j.alive and now - j.lastSeen > 10:
      when isLinux or isMacos: t.finish(j, now)
      t.jobs.del(i)
    else:
      inc i
  mark(5, pt)
  if now - t.lastPersist >= 60:
    t.persist()
    t.lastPersist = now
  if now - t.lastRetention >= 86400:
    t.retention(now)
    t.lastRetention = now
  mark(4, pt)

proc writeJson*(t: Tracker, outp: var string, since: int64) =
  ## JSON for the 'j' request: live jobs plus summaries ended since `since`.
  let now = nowS()
  outp.add "{\"live\":["
  var first = true
  if t != nil:
    for j in t.jobs:
      if not j.alive: continue
      if not first: outp.add ','
      first = false
      liveJson(outp, j, now)
  outp.add "],\"done\":["
  if since > 0 and t != nil: appendSummaries(t.jobsDir, since, outp)
  if t == nil:
    outp.add "]}"
    return
  # agent-coord is optional: say whether its state file exists
  let found = fileSize(t.cfg.agentCoordDir & "/state.json") >= 0
  outp.add(if found: "],\"agent_coord\":true}" else: "],\"agent_coord\":false}")

proc series*(t: Tracker, key: string, res: var QResult): bool =
  ## Series of one job (by lease id or unit) as a query result.
  if t == nil: return false
  var live: Job = nil
  for j in t.jobs:
    if j.lease.id == key or j.unit == key: live = j
  if not readJobSeries(t.jobsDir, key, if live != nil: live.start else: 0, res): return false
  if live != nil and live.blockUsed:
    var v64: array[int(blockSlots), int64]
    for s in 0 ..< NS:
      for i, x in live.blk[s]: v64[i] = if x == none32: MISSING else: int64(x)
      res.addRawSlots(s, live.blockStart, interval, v64, seriesScales[s])
  true

proc benchJobs*(cfg: Config, n0: int) =
  ## `bench-jobs`: CPU per job-tracker tick, by phase (job files go to --data).
  let n = max(n0, 1)
  let reg = newRegistry()
  let col = newCollector(reg)
  var s: Sample
  let tr = makeTracker(cfg)
  if tr == nil:
    eprint("vitals: cannot create " & cfg.dataDir & "/jobs\n")
    col.close()
    return
  var t = nowS()
  t -= floorMod64(t, 2)
  for _ in 0 ..< 2:
    s.reset(reg.count, nowS())
    col.sample(s)
    tr.tick(t, col)
    t += 2
    sleepMs(1000)
  for x in profNs.mitems: x = 0
  for _ in 0 ..< n:
    sleepMs(2000)
    s.reset(reg.count, nowS())
    col.sample(s)
    tr.tick(t, col)
    t += 2
  var o = ""
  var total = 0'u64
  for i, name in profNames:
    o.add name & ": " & $(profNs[i] div uint64(n) div 1000) & " us/tick\n"
    total += profNs[i]
  o.add "total: " & $(total div uint64(n) div 1000) & " us/tick (" & $tr.jobs.len & " jobs)\n"
  outWrite(o)
  outFlush()
  tr.close()
  col.close()

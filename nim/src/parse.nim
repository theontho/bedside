## Parsers for /proc and /sys text (port of parse.zig), plus `agentKind` and
## `cleanCpuName`, which both collectors use. Platform neutral and
## allocation-light: text is walked with index cursors (`Tok`, `Span`) rather
## than split into strings. Every parser accepts arbitrary bytes without
## raising (see tests/test_parse.nim, which fuzzes them).

import std/[options, math, parseutils]
import sys

type
  Span* = object
    ## A slice [a, b) of some text.
    a*, b*: int

  Tok* = object
    ## Cursor for `nextLine` / `nextField` over [pos, stop).
    pos*, stop*: int
    done*: bool

proc len*(s: Span): int {.inline.} = s.b - s.a

proc str*(text: openArray[char], s: Span): string =
  result = newString(s.len)
  for i in 0 ..< s.len: result[i] = text[s.a + i]

proc eq*(text: openArray[char], s: Span, lit: string): bool =
  if s.len != lit.len: return false
  for i in 0 ..< lit.len:
    if text[s.a + i] != lit[i]: return false
  true

proc startsWith*(text: openArray[char], s: Span, lit: string): bool =
  if s.len < lit.len: return false
  for i in 0 ..< lit.len:
    if text[s.a + i] != lit[i]: return false
  true

proc endsWith*(text: openArray[char], s: Span, lit: string): bool =
  if s.len < lit.len: return false
  let o = s.b - lit.len
  for i in 0 ..< lit.len:
    if text[o + i] != lit[i]: return false
  true

proc indexOf*(text: openArray[char], s: Span, ch: char): int =
  ## Absolute index of the first `ch` in s, or -1.
  for i in s.a ..< s.b:
    if text[i] == ch: return i
  -1

proc trim*(text: openArray[char], s: Span, chars: set[char] = {' ', '\t', '\r', '\n'}): Span =
  var a = s.a
  var b = s.b
  while a < b and text[a] in chars: inc a
  while b > a and text[b - 1] in chars: dec b
  Span(a: a, b: b)

proc whole*(text: openArray[char]): Span {.inline.} = Span(a: 0, b: text.len)

proc initTok*(s: Span): Tok {.inline.} = Tok(pos: s.a, stop: s.b)
proc initTok*(text: openArray[char]): Tok {.inline.} = Tok(pos: 0, stop: text.len)

proc nextLine*(text: openArray[char], t: var Tok, line: var Span): bool =
  ## Zig's splitScalar('\n'): every segment, including a trailing empty one.
  if t.done: return false
  var i = t.pos
  while i < t.stop and text[i] != '\n': inc i
  line = Span(a: t.pos, b: i)
  if i >= t.stop: t.done = true
  else: t.pos = i + 1
  true

proc nextTok*(text: openArray[char], t: var Tok, f: var Span, seps: set[char]): bool =
  ## Zig's tokenizeAny: non-empty runs between separators.
  var i = t.pos
  while i < t.stop and text[i] in seps: inc i
  if i >= t.stop:
    t.pos = t.stop
    return false
  let a = i
  while i < t.stop and text[i] notin seps: inc i
  f = Span(a: a, b: i)
  t.pos = i
  true

proc nextField*(text: openArray[char], t: var Tok, f: var Span): bool {.inline.} =
  ## Whitespace-separated fields (space and tab), as parse.zig's `fields`.
  nextTok(text, t, f, {' ', '\t'})

# ---------------------------------------------------------------- numbers

proc parseU64*(text: openArray[char], s: Span, v: var uint64): bool =
  ## Decimal u64 (optional '+'); false when empty, invalid or overflowing.
  var i = s.a
  if i < s.b and text[i] == '+': inc i
  if i >= s.b: return false
  var acc = 0'u64
  while i < s.b:
    let c = text[i]
    if c notin {'0'..'9'}: return false
    let d = uint64(ord(c) - ord('0'))
    if acc > (high(uint64) - d) div 10: return false
    acc = acc * 10 + d
    inc i
  v = acc
  true

proc parseU64*(s: openArray[char], v: var uint64): bool {.inline.} = parseU64(s, whole(s), v)

proc parseU64*(s: string): Option[uint64] =
  var v: uint64
  if parseU64(s, whole(s), v): some(v) else: none(uint64)

proc u64Or*(text: openArray[char], s: Span, dflt: uint64): uint64 {.inline.} =
  if not parseU64(text, s, result): result = dflt

proc parseI64*(text: openArray[char], s0: Span, v: var int64): bool =
  ## Decimal i64 after trimming " \n\t" (as parse.zig's parseI64).
  let s = trim(text, s0, {' ', '\n', '\t'})
  var i = s.a
  var neg = false
  if i < s.b and text[i] in {'+', '-'}:
    neg = text[i] == '-'
    inc i
  if i >= s.b: return false
  var acc = 0'u64
  while i < s.b:
    let c = text[i]
    if c notin {'0'..'9'}: return false
    let d = uint64(ord(c) - ord('0'))
    if acc > (high(uint64) - d) div 10: return false
    acc = acc * 10 + d
    inc i
  if neg:
    if acc > uint64(high(int64)) + 1: return false
    v = if acc == uint64(high(int64)) + 1: low(int64) else: -int64(acc)
  else:
    if acc > uint64(high(int64)): return false
    v = int64(acc)
  true

proc parseI64*(s: string): Option[int64] =
  var v: int64
  if parseI64(s, whole(s), v): some(v) else: none(int64)

proc parseF64*(text: openArray[char], s: Span, v: var float64): bool =
  ## A float spanning all of s (decimal, exponent, inf, nan).
  if s.len <= 0: return false
  var x: float64
  let n = parseutils.parseFloat(text.toOpenArray(s.a, s.b - 1), x)
  if n != s.len: return false
  v = x
  true

proc sig*(v: float64, digits: int): float64 =
  ## Round to `digits` significant figures (rates rarely need more; it compresses).
  if not (v > 0): return 0
  let mag = floor(log10(v)) + 1
  let p = pow(10.0, mag - float64(digits))
  if p <= 1: return round(v)
  round(v / p) * p

proc toF*(v: uint64): float64 {.inline.} = float64(v)

proc subSat*(a, b: uint64): uint64 {.inline.} =
  if a > b: a - b else: 0

proc addSatU*(a, b: uint64): uint64 {.inline.} =
  if high(uint64) - a < b: high(uint64) else: a + b

# ---------------------------------------------------------------- /proc/stat

type
  CpuTicks* = array[8, uint64]   ## user nice system idle iowait irq softirq steal

  Stat* = object
    total*: CpuTicks
    ncores*: int
    procsRunning*, procsBlocked*, forks*: uint64

  CpuSplit* = object
    busy*, usr*, sys*, iow*, nice*, steal*: float64

proc parseStat*(text: openArray[char], cores: var openArray[CpuTicks]): Stat =
  ## Parse /proc/stat; per-core ticks go into `cores` (up to its length).
  var it = initTok(text)
  var line: Span
  while nextLine(text, it, line):
    if startsWith(text, line, "cpu"):
      var f = initTok(line)
      var name: Span
      if not nextField(text, f, name): continue
      var ticks: CpuTicks
      for t in ticks.mitems:
        var fs: Span
        t = if nextField(text, f, fs): u64Or(text, fs, 0) else: 0
      if name.len == 3:
        result.total = ticks
      elif result.ncores < cores.len:
        cores[result.ncores] = ticks
        inc result.ncores
    elif startsWith(text, line, "procs_running "):
      result.procsRunning = u64Or(text, Span(a: line.a + 14, b: line.b), 0)
    elif startsWith(text, line, "procs_blocked "):
      result.procsBlocked = u64Or(text, Span(a: line.a + 14, b: line.b), 0)
    elif startsWith(text, line, "processes "):
      result.forks = u64Or(text, Span(a: line.a + 10, b: line.b), 0)

proc cpuSplit*(prev, cur: CpuTicks, outp: var CpuSplit): bool =
  var d: array[8, float64]
  var total = 0.0
  for i in 0 ..< 8:
    d[i] = if cur[i] >= prev[i]: float64(cur[i] - prev[i]) else: 0
    total += d[i]
  if total <= 0: return false
  let k = 100 / total
  outp = CpuSplit(busy: (total - d[3] - d[4]) * k, usr: d[0] * k, sys: (d[2] + d[5] + d[6]) * k,
                  iow: d[4] * k, nice: d[1] * k, steal: d[7] * k)
  true

# ---------------------------------------------------------------- meminfo

type
  MemInfo* = object
    ## Values in kB.
    total*, free*, available*, buffers*, cached*, sreclaimable*: uint64
    swapTotal*, swapFree*, sunreclaim*, kernelStack*, pageTables*, percpu*: uint64

proc wired*(m: MemInfo): uint64 =
  ## Kernel memory that cannot be reclaimed (kB): the Linux "wired".
  addSatU(addSatU(m.sunreclaim, m.kernelStack), addSatU(m.pageTables, m.percpu))

proc parseMeminfo*(text: openArray[char]): MemInfo =
  var it = initTok(text)
  var line: Span
  while nextLine(text, it, line):
    let colon = indexOf(text, line, ':')
    if colon < 0: continue
    let key = Span(a: line.a, b: colon)
    var f = initTok(Span(a: colon + 1, b: line.b))
    var fs: Span
    if not nextField(text, f, fs): continue
    var v: uint64
    if not parseU64(text, fs, v): continue
    if eq(text, key, "MemTotal"): result.total = v
    elif eq(text, key, "MemFree"): result.free = v
    elif eq(text, key, "MemAvailable"): result.available = v
    elif eq(text, key, "Buffers"): result.buffers = v
    elif eq(text, key, "Cached"): result.cached = v
    elif eq(text, key, "SReclaimable"): result.sreclaimable = v
    elif eq(text, key, "SwapTotal"): result.swapTotal = v
    elif eq(text, key, "SwapFree"): result.swapFree = v
    elif eq(text, key, "SUnreclaim"): result.sunreclaim = v
    elif eq(text, key, "KernelStack"): result.kernelStack = v
    elif eq(text, key, "PageTables"): result.pageTables = v
    elif eq(text, key, "Percpu"): result.percpu = v

# ---------------------------------------------------------------- vmstat

type VmStat* = object
  pswpin*, pswpout*, pgmajfault*: uint64

proc keyValue(text: openArray[char], line: Span, k: var Span, v: var uint64): bool =
  ## "key value ..." with a u64 value.
  var f = initTok(line)
  var vs: Span
  if not nextField(text, f, k): return false
  if not nextField(text, f, vs): return false
  parseU64(text, vs, v)

proc parseVmstat*(text: openArray[char]): VmStat =
  var it = initTok(text)
  var line, k: Span
  var n: uint64
  while nextLine(text, it, line):
    if not keyValue(text, line, k, n): continue
    if eq(text, k, "pswpin"): result.pswpin = n
    elif eq(text, k, "pswpout"): result.pswpout = n
    elif eq(text, k, "pgmajfault"): result.pgmajfault = n

# ---------------------------------------------------------------- pressure

type Pressure* = object
  someUs*, fullUs*: Option[uint64]
  someAvg10*: Option[float64]

proc parsePressure*(text: openArray[char]): Pressure =
  ## /proc/pressure/* or a cgroup's *.pressure.
  var it = initTok(text)
  var line: Span
  while nextLine(text, it, line):
    var f = initTok(line)
    var kind, kv: Span
    if not nextField(text, f, kind): continue
    var total = none(uint64)
    var avg10 = none(float64)
    while nextField(text, f, kv):
      if startsWith(text, kv, "total="):
        var v: uint64
        total = if parseU64(text, Span(a: kv.a + 6, b: kv.b), v): some(v) else: none(uint64)
      if startsWith(text, kv, "avg10="):
        var x: float64
        avg10 = if parseF64(text, Span(a: kv.a + 6, b: kv.b), x): some(x) else: none(float64)
    if eq(text, kind, "some"):
      result.someUs = total
      result.someAvg10 = avg10
    elif eq(text, kind, "full"):
      result.fullUs = total

# ---------------------------------------------------------------- diskstats / net

type
  Disk* = object
    name*: Span
    rdSectors*, wrSectors*, ioMs*: uint64

  Net* = object
    name*: Span
    rx*, tx*: uint64

proc nextDisk*(text: openArray[char], it: var Tok, d: var Disk): bool =
  ## Next /proc/diskstats line with at least 14 columns.
  var line: Span
  while nextLine(text, it, line):
    var f = initTok(line)
    var cols: array[14, Span]
    var n = 0
    while n < 14 and nextField(text, f, cols[n]): inc n
    if n < 14: continue
    d = Disk(name: cols[2], rdSectors: u64Or(text, cols[5], 0), wrSectors: u64Or(text, cols[9], 0),
             ioMs: u64Or(text, cols[12], 0))
    return true
  false

proc nextNet*(text: openArray[char], it: var Tok, d: var Net): bool =
  ## Next /proc/net/dev interface line ("name: rx ... tx ...").
  var line: Span
  while nextLine(text, it, line):
    let colon = indexOf(text, line, ':')
    if colon < 0: continue
    let name = trim(text, Span(a: line.a, b: colon), {' '})
    var f = initTok(Span(a: colon + 1, b: line.b))
    var cols: array[9, uint64]
    var n = 0
    var fs: Span
    while n < 9 and nextField(text, f, fs):
      cols[n] = u64Or(text, fs, 0)
      inc n
    if n < 9: continue
    d = Net(name: name, rx: cols[0], tx: cols[8])
    return true
  false

# ---------------------------------------------------------------- zfs / zram / misc

type Arc* = object
  size*, hits*, misses*: uint64

proc parseArcstats*(text: openArray[char]): Arc =
  var it = initTok(text)
  var line: Span
  while nextLine(text, it, line):
    var f = initTok(line)
    var k, ty, vs: Span
    if not nextField(text, f, k): continue
    if not nextField(text, f, ty): continue
    if not nextField(text, f, vs): continue
    var v: uint64
    if not parseU64(text, vs, v): continue
    if eq(text, k, "size"): result.size = v
    elif eq(text, k, "hits"): result.hits = v
    elif eq(text, k, "misses"): result.misses = v

proc parseMmStat*(text: openArray[char], outp: var array[3, uint64]): bool =
  ## zram mm_stat: (orig_data_size, compr_data_size, mem_used_total) bytes.
  var f = initTok(text)
  var fs: Span
  for o in outp.mitems:
    if not nextField(text, f, fs): return false
    if not parseU64(text, fs, o): return false
  true

proc parseLoad*(text: openArray[char], outp: var array[3, float64]): bool =
  ## 1, 5 and 15-minute load averages from /proc/loadavg.
  var f = initTok(text)
  var fs: Span
  for o in outp.mitems:
    if not nextField(text, f, fs): return false
    if not parseF64(text, fs, o): return false
  true

proc parseLoad1*(text: openArray[char]): Option[float64] =
  var l: array[3, float64]
  if parseLoad(text, l): some(l[0]) else: none(float64)

proc parseBtime*(text: openArray[char]): Option[int64] =
  ## "btime N" from /proc/stat: boot time in Unix seconds.
  var it = initTok(text)
  var line: Span
  while nextLine(text, it, line):
    if startsWith(text, line, "btime "):
      var v: int64
      return if parseI64(text, Span(a: line.a + 6, b: line.b), v): some(v) else: none(int64)
  none(int64)

proc parseCpuinfoMhz*(text: openArray[char]): Option[float64] =
  ## Average "cpu MHz" over the processors listed in /proc/cpuinfo.
  var it = initTok(text)
  var line: Span
  var sum = 0.0
  var n = 0
  while nextLine(text, it, line):
    if not startsWith(text, line, "cpu MHz"): continue
    let colon = indexOf(text, line, ':')
    if colon < 0: continue
    var x: float64
    if not parseF64(text, trim(text, Span(a: colon + 1, b: line.b), {' ', '\t'}), x): continue
    sum += x
    inc n
  if n > 0: some(sum / float64(n)) else: none(float64)

proc coreLabel*(label: openArray[char]): Option[uint32] =
  ## coretemp label "Core 7" -> 7.
  let l = trim(label, whole(label), {' ', '\n'})
  if not startsWith(label, l, "Core "): return none(uint32)
  var v: uint64
  if not parseU64(label, Span(a: l.a + 5, b: l.b), v) or v > uint64(high(uint32)): return none(uint32)
  some(uint32(v))

type ApuSplit* = object
  ## APU power split from an amdgpu gpu_metrics v2.x table (watts).
  socket*: Option[float64]
  cpu*, soc*: float64
  gfx*: Option[float64]

proc parseGpuMetricsV2*(b: openArray[char]): Option[ApuSplit] =
  if b.len < 64 or b[2] != '\x02': return none(ApuSplit)
  template rd(off: int): uint16 = uint16(ord(b[off])) or (uint16(ord(b[off + 1])) shl 8)
  let sock = rd(40)
  let cpu = rd(42)
  let soc = rd(44)
  let gfx = rd(46)
  if cpu == 0xFFFF or soc == 0xFFFF: return none(ApuSplit)
  let socket = if sock > 0 and sock < 1000: some(float64(sock)) else: none(float64)
  let cpuW = float64(cpu) / 1000
  let socW = float64(soc) / 1000
  if socket.isSome and cpuW > socket.get * 1.5 + 5: return none(ApuSplit)
  some(ApuSplit(socket: socket, cpu: cpuW, soc: socW,
                gfx: if gfx == 0xFFFF: none(float64) else: some(float64(gfx) / 1000)))

# ---------------------------------------------------------------- cgroups

type CpuStat* = object
  ## cgroup cpu.stat: usage/user/system usec.
  usageUs*, userUs*, systemUs*: uint64

proc parseCpuStat*(text: openArray[char]): CpuStat =
  var it = initTok(text)
  var line, k: Span
  var v: uint64
  while nextLine(text, it, line):
    if not keyValue(text, line, k, v): continue
    if eq(text, k, "usage_usec"): result.usageUs = v
    elif eq(text, k, "user_usec"): result.userUs = v
    elif eq(text, k, "system_usec"): result.systemUs = v

proc parseIoStat*(text: openArray[char]): array[2, uint64] =
  ## cgroup io.stat summed over devices: rbytes, wbytes (saturating: Zig's
  ## `+=` panics on overflow).
  var it = initTok(text)
  var line, kv: Span
  while nextLine(text, it, line):
    var f = initTok(line)
    if not nextField(text, f, kv): continue
    while nextField(text, f, kv):
      if startsWith(text, kv, "rbytes="):
        result[0] = addSatU(result[0], u64Or(text, Span(a: kv.a + 7, b: kv.b), 0))
      if startsWith(text, kv, "wbytes="):
        result[1] = addSatU(result[1], u64Or(text, Span(a: kv.a + 7, b: kv.b), 0))

proc cgroupV2Path*(text: openArray[char]): Option[string] =
  ## The unified (v2) cgroup path from /proc/PID/cgroup ("0::/path").
  var it = initTok(text)
  var line: Span
  while nextLine(text, it, line):
    if startsWith(text, line, "0::"): return some(str(text, Span(a: line.a + 3, b: line.b)))
  none(string)

proc wrapDelta*(cur, prev, max: uint64): uint64 =
  ## Increase of a counter that wraps at `max` (RAPL energy_uj): a counter
  ## that went down wrapped once, unless the range is unknown or the previous
  ## value lies above the stated maximum (then the delta is unknown: 0).
  if cur >= prev: return cur - prev
  if max == 0 or prev > max: return 0
  addSatU(cur, max - prev)

type Topo* = object
  core*, pkg*: uint64

proc readCpuTopo*(root: string, cpu: int): Option[Topo] =
  ## core_id and physical_package_id (0 if absent) of logical CPU `cpu` under
  ## `root` (normally /sys/devices/system/cpu); none past the last CPU.
  var ok: bool
  let cid = readSmallOpt(root & "/cpu" & $cpu & "/topology/core_id", ok)
  if not ok: return none(Topo)
  let pid = readSmallOpt(root & "/cpu" & $cpu & "/topology/physical_package_id", ok)
  var t = Topo(core: 999999, pkg: 0)
  var v: uint64
  if parseU64(cid, v): t.core = v
  if ok and parseU64(pid, v): t.pkg = v
  some(t)

# ---------------------------------------------------------------- shared by both collectors

proc agentKind*(comm: openArray[char]): int =
  ## Agent process classification from comm: 0 claude, 1 codex, 2 node, -1 none.
  template isLit(s: string): bool =
    comm.len == s.len and (block:
      var same = true
      for i in 0 ..< s.len:
        if comm[i] != s[i]: same = false
      same)
  if isLit("claude"): return 0
  # Claude Code's native binary is named after its version (e.g. 2.1.3)
  var dots = 0
  var ok = comm.len > 0
  for ch in comm:
    if ch == '.': inc dots
    elif ch notin {'0'..'9'}: ok = false
  if ok and dots == 2: return 0
  if isLit("codex"): return 1
  if isLit("node"): return 2
  if comm.len >= 5 and comm[0] == 'n' and comm[1] == 'o' and comm[2] == 'd' and comm[3] == 'e' and comm[4] == '-':
    return 2
  -1

proc cleanCpuName*(raw: openArray[char], cap = 48): string =
  ## "AMD Ryzen 5 5600X 6-Core Processor" -> "Ryzen 5 5600X 6-Core": vendor
  ## noise removed, first four words, at most `cap` bytes (Zig's buffer).
  const junk = ["AMD ", "Intel(R) ", "Core(TM) ", "(R)", "(TM)", " Processor", " CPU", " with Radeon Graphics"]
  var tmp = newStringOfCap(256)
  var i = 0
  while i < raw.len:
    var hit = false
    for j in junk:
      if raw.len - i >= j.len:
        var same = true
        for k in 0 ..< j.len:
          if raw[i + k] != j[k]:
            same = false
            break
        if same:
          i += j.len
          hit = true
          break
    if hit: continue
    if tmp.len < 256: tmp.add raw[i]
    inc i
  if tmp.len == 256:
    # cut at tmp's end: drop a trailing partial UTF-8 sequence (as Zig main)
    var n = tmp.len
    while n > 0 and (ord(tmp[n - 1]) and 0xC0) == 0x80: dec n
    if n > 0 and ord(tmp[n - 1]) >= 0xC0: dec n
    tmp.setLen(n)
  # keep the first four words
  var words = 0
  var t = initTok(tmp)
  var w: Span
  while nextTok(tmp, t, w, {' '}):
    if words == 4: break
    if result.len > 0 and result.len < cap: result.add ' '
    result.add utf8Prefix(tmp[w.a ..< w.b], max(cap - result.len, 0))
    inc words

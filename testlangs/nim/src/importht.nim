## `vitals import-host-telemetry DIR` (port of import.zig): import the
## archives of the older Python host-telemetry collector (DIR = its state
## directory with raw/, 1m/ and 15m/ holding YYYY-MM-DD.htz (xz) and .csv).
##
## - raw rows become raw chunks (within raw retention) and are rolled up into
##   the 1m and 15m tiers exactly as live data would be;
## - for days without raw files, 1m archives are merged into the 1m and 15m
##   tiers, and 15m archives into the 15m tier (min is stored as the average);
## - hours vitals already has a raw chunk for, and the current hour, are
##   skipped. The daemon must not be running (the data directory lock is
##   taken). Rows out of time order are skipped, never a crash.
##
## Chunk files come out byte-identical to Zig's.

import std/[posix, strutils, algorithm, options, math]
import sys, codec, store, config, xz


type
  ImportError* = object of CatchableError

  Segment* = object
    specs*: seq[string]
    cols*: seq[seq[int64]]

  Table* = object
    host*: string
    segments*: seq[Segment]

  Target* = object
    name*: string
    scale*: uint32   ## 0 = keep the source scale
    mul*: float64

  Stats = object
    hours, skipped, rawChunks, bucketsFiles, rows: int

  Mapped = object
    tgt: Target
    fromScale: uint32
    ok: bool

proc fail(name: string) {.noreturn.} = raise newException(ImportError, name)

proc rows*(s: Segment): int = (if s.cols.len > 0: s.cols[0].len else: 0)

proc specName(spec: string): string =
  let i = spec.find('/')
  if i >= 0: spec[0 ..< i] else: spec

proc zParseInt*(s: openArray[char], unsigned = false): int64 =
  ## Zig std.fmt.parseInt (base 10): optional sign, digits with '_' between
  ## them; errors named as in Zig.
  if s.len == 0: fail("InvalidCharacter")
  var i = 0
  var neg = false
  if s[0] == '+' or s[0] == '-':
    neg = s[0] == '-'
    i = 1
  if i >= s.len or s[i] == '_' or s[^1] == '_': fail("InvalidCharacter")
  var v = 0'u64
  let limit = if neg: uint64(high(int64)) + 1 else: uint64(high(int64))
  while i < s.len:
    let c = s[i]
    inc i
    if c == '_': continue
    if c notin {'0'..'9'}: fail("InvalidCharacter")
    let d = uint64(ord(c) - 48)
    if v > (limit - d) div 10: fail("Overflow")
    v = v * 10 + d
  if neg:
    if unsigned and v != 0: fail("Overflow")
    if v == uint64(high(int64)) + 1: return low(int64)
    return -int64(v)
  int64(v)

proc specScale(spec: string): uint32 =
  let i = spec.find('/')
  if i < 0: return 1
  # "x/0" would write chunks with scale 0
  var v = 1'i64
  try: v = zParseInt(spec[i + 1 .. ^1], true)
  except ImportError: v = 1
  if v > int64(high(uint32)): v = 1
  uint32(max(1, v))

const maxImportTime = 1'i64 shl 34
  ## Timestamps an archive may hold: 1970 to about 2514.

iterator fieldRanges(s: string, a0, b0: int, sep: char): (int, int) =
  ## [a, b) of each field of s[a0 ..< b0] exactly as strutils.split(s[a0 ..< b0],
  ## sep) yields them (offsets into s), without allocating a string per field.
  var a = a0
  for i in a0 ..< b0:
    if s[i] == sep:
      yield (a, i)
      a = i + 1
  yield (a, b0)

proc takeLine(text: string, pos: var int, more: var bool): (int, int) {.inline.} =
  ## The next line [a, b) of text as strutils.split(text, '\n') yields them:
  ## more turns false after the last one (the text after the last newline).
  var i = text.find('\n', pos)   # memchr
  if i < 0: i = text.len
  result = (pos, i)
  if i < text.len:
    pos = i + 1
  else:
    pos = text.len
    more = false

proc parseTable*(text: string, archive: bool): Table =
  ## Parse decompressed .htz text or live .csv text. Lines and fields are
  ## index ranges into text: only header lines are copied.
  var vals: seq[int64]   # one live row, reused
  var pos = 0
  var more = true
  var cur = -1
  template nextLine(): (int, int) =
    (if more: takeLine(text, pos, more) else: fail("Corrupt"))
  while more:
    let (ls, le) = takeLine(text, pos, more)
    if le == ls: continue
    if text[ls] == '#':
      let line = text[ls ..< le]
      if line.startsWith("#ht1"):
        for word in line.split(' '):
          if word.startsWith("host="): result.host = word[5 .. ^1]
      elif line.startsWith("#cols "):
        var sg = Segment(specs: line[6 .. ^1].split(','))
        sg.cols = newSeq[seq[int64]](sg.specs.len)
        result.segments.add sg
        cur = result.segments.high
        if archive:
          let (ra, rb) = nextLine()
          let rl = text[ra ..< rb]
          if not rl.startsWith("#rows "): fail("Corrupt")
          let nrows = int(zParseInt(rl[6 .. ^1].strip(chars = {' ', '\r'}), true))
          for ci in 0 ..< result.segments[cur].cols.len:
            let (ca, cb) = nextLine()
            # grown as the fields are read (Zig allocates nrows first; a line
            # with fewer fields is Corrupt after its fields parse, so a bad
            # field still reports InvalidCharacter as in Zig)
            var col = newSeqOfCap[int64](min(nrows, cb - ca + 1))
            var prev = 0'i64
            var k = 0
            if nrows > 0:
              for (a, b) in text.fieldRanges(ca, cb, ','):
                if k >= nrows: fail("Corrupt")
                if b == a:
                  col.add MISSING
                else:
                  let delta = zParseInt(text.toOpenArray(a, b - 1))
                  if (delta > 0 and prev > high(int64) - delta) or (delta < 0 and prev < low(int64) - delta):
                    fail("Corrupt")
                  prev += delta
                  col.add prev
                inc k
            if k != nrows: fail("Corrupt")
            result.segments[cur].cols[ci] = col
      continue
    if archive: continue
    # live CSV row; a torn last line has the wrong field count
    if cur < 0: continue
    vals.setLen(0)
    var ok = true
    for (a, b) in text.fieldRanges(ls, le, ','):
      if vals.len >= 512:
        ok = false
        break
      if b == a:
        vals.add MISSING
      else:
        try: vals.add zParseInt(text.toOpenArray(a, b - 1))
        except ImportError:
          ok = false
          break
    if not ok or vals.len != result.segments[cur].specs.len or vals[0] == MISSING: continue
    for i in 0 ..< vals.len: result.segments[cur].cols[i].add vals[i]
  for sg in result.segments:
    if sg.cols.len > 0:
      for ts in sg.cols[0]:
        if ts < 0 or ts >= maxImportTime: fail("Corrupt")

proc mapName*(name: string): Option[Target] =
  ## host-telemetry metric -> vitals series (none = drop).
  const fixed = [("cpu", "cpu", 10'u32), ("usr", "cpu.usr", 1'u32), ("sys", "cpu.sys", 1'u32),
    ("iow", "cpu.iow", 1'u32), ("nic", "cpu.nice", 1'u32), ("load1", "load1", 100'u32),
    ("run", "procs.run", 1'u32), ("blk", "procs.blk", 1'u32), ("forks", "forks", 1'u32),
    ("mused", "mem.used", 1'u32), ("mavail", "mem.avail", 1'u32), ("mcache", "mem.cache", 1'u32),
    ("swap", "swap.used", 1'u32), ("zorig", "zram.orig", 1'u32), ("zmem", "zram.mem", 1'u32),
    ("arc", "arc.size", 1'u32), ("therm", "thermal", 1'u32), ("batt", "batt", 1'u32),
    ("ac", "ac", 1'u32), ("procs", "procs", 1'u32)]
  for f in fixed:
    if name == f[0]: return some(Target(name: f[1], scale: f[2], mul: 1))
  # exact stall time (ms per s) -> % of time stalled
  if name.startsWith("st."):
    let rest = name[3 .. ^1]
    let full = rest.endsWith("f")
    let base = if full: rest[0 ..< rest.len - 1] else: rest
    return some(Target(name: "psi." & base & (if full: ".f" else: ""), scale: 1, mul: 0.1))
  if name.startsWith("psi."): return none(Target)   # avg10 windows: vitals keeps exact totals
  if name.startsWith("ag.") or name.startsWith("t."): return some(Target(name: name, scale: 1, mul: 1))
  if (name.startsWith("d.") and not name.endsWith(".io")) or name.startsWith("n."):
    return some(Target(name: name, scale: 1, mul: 1))
  if name == "p.in" or name == "p.batt": return some(Target(name: "ht." & name, scale: 10, mul: 1))
  if name.startsWith("p."): return some(Target(name: name, scale: 10, mul: 1))
  if name.len > 3 and name[0] == 'g' and name[1] in {'0'..'9'}:
    return some(Target(name: name, scale: (if name.endsWith(".pw"): 10'u32 else: 1'u32), mul: 1))
  some(Target(name: "ht." & name, scale: 0, mul: 1))

proc convert*(v: int64, fromScale: uint32, tgt: Target): int64 =
  let scale = if tgt.scale == 0: fromScale else: tgt.scale
  if scale == fromScale and tgt.mul == 1: return v
  let real = float64(v) / float64(max(fromScale, 1'u32)) * tgt.mul
  satI64(round(real * float64(scale)))

proc mapSegment(sg: Segment): seq[Mapped] =
  result = newSeq[Mapped](sg.specs.len)
  for i, sp in sg.specs:
    let name = specName(sp)
    if i == 0 or name == "n" or name.endsWith("~max"): continue
    let t = mapName(name)
    if t.isNone: continue
    result[i] = Mapped(tgt: t.get, fromScale: specScale(sp), ok: true)

proc importRaw*(cfg: Config, scratch: var Scratch, t: Table, now: int64, st: var Stats, batch: Batch) =
  let iv = int64(cfg.tiers.raw.interval)
  let slots = int(cfg.tiers.raw.slots)
  var lo = high(int64)
  var hi = low(int64)
  for sg in t.segments:
    if sg.rows > 0:
      lo = min(lo, sg.cols[0][0])
      hi = max(hi, sg.cols[0][sg.rows - 1])
  if lo > hi: return
  var maps: seq[seq[Mapped]]
  for sg in t.segments: maps.add mapSegment(sg)
  var cursor = newSeq[int](t.segments.len)
  let rawDir = tierDir(cfg.dataDir, "raw")
  discard mkdirp(rawDir)
  var h = lo - floorMod64(lo, 3600)
  while h <= hi:
    if h + 3600 > now - floorMod64(now, 3600): break   # never the current hour
    let exists = pathExists(batch.path(rawDir, $h & ".vch"))
    var names: seq[string]
    var scales: seq[uint32]
    var vals: seq[seq[int64]]
    var any = false
    for si, sg in t.segments:
      let times = sg.cols[0]
      var r = cursor[si]
      while r < times.len and times[r] < h: inc r
      let first = r
      while r < times.len and times[r] < h + 3600: inc r
      cursor[si] = r
      if r == first or exists: continue
      for ci, mp in maps[si]:
        if not mp.ok: continue
        let scale = if mp.tgt.scale == 0: mp.fromScale else: mp.tgt.scale
        var k = names.find(mp.tgt.name)
        if k < 0:
          names.add mp.tgt.name
          scales.add scale
          var v = newSeq[int64](slots)
          for x in v.mitems: x = MISSING
          vals.add v
          k = names.high
        for row in first ..< r:
          let v = sg.cols[ci][row]
          if v == MISSING: continue
          # rows out of time order can fall before the hour: skipped
          let slot = floorDiv64(times[row] - h, iv)
          if slot < 0 or slot >= slots: continue
          vals[k][int(slot)] = convert(v, mp.fromScale, mp.tgt)
          any = true
    if exists:
      inc st.skipped
      h += 3600
      continue
    if not any:
      h += 3600
      continue
    inc st.hours
    if h + 3600 > now - cfg.tiers.raw.retention:
      var w = initChunkWriter(kRaw, h, uint32(iv), uint32(slots))
      for i in 0 ..< names.len:
        if not w.addSeries(scratch, names[i], scales[i], [vals[i]]): fail("Overflow")
      w.finish()
      if not batch.write(rawDir, $h & ".vch", w.data): fail("WriteFailed")
      inc st.rawChunks
    var raws: seq[RawSeries]
    for i in 0 ..< names.len: raws.add RawSeries(name: names[i], scale: scales[i], vals: addr vals[i])
    for tier in [cfg.tiers.m1, cfg.tiers.m15]:
      if h + 3600 <= now - tier.retention: continue
      if not rollupInto(scratch, cfg.dataDir, tier, h, uint32(iv), raws, batch): fail("WriteFailed")
    if batch.pending.len >= BatchLimit and not batch.flush(): fail("WriteFailed")
    h += 3600

proc importBuckets*(cfg: Config, scratch: var Scratch, t: Table, targets: openArray[Tier], now: int64,
                    st: var Stats, batch: Batch) =
  var list: seq[BucketSeries]
  for sg in t.segments:
    let rows = sg.rows
    if rows == 0: continue
    let times = sg.cols[0]
    # bucket width from the timestamps (60 or 900)
    var width = 0'i64
    for r in 1 ..< rows:
      let d = times[r] - times[r - 1]
      if d > 0 and (width == 0 or d < width): width = d
    if width <= 0: width = (if floorMod64(times[0], 900) == 0: 900 else: 60)
    # buckets wider than the 15m tier's chunk cannot be merged anywhere
    if width > 7 * 86400: continue
    let start = times[0]
    # rows out of time order: those before the first row are skipped, and a
    # segment whose last row is before its first has no span
    let span = floorDiv64(times[rows - 1] - start, width) + 1
    if span <= 0: continue
    var nCol = -1
    for i, sp in sg.specs:
      if specName(sp) == "n": nCol = i
    let m = mapSegment(sg)
    for ci, mp in m:
      if not mp.ok: continue
      var maxCol = -1
      let base = specName(sg.specs[ci])
      for k, sp in sg.specs:
        let nm = specName(sp)
        if nm.len == base.len + 4 and nm.startsWith(base) and nm.endsWith("~max"): maxCol = k
      var n = newSeq[int64](span)
      var avg = newSeq[int64](span)
      var mx = newSeq[int64](span)
      var any = false
      for r in 0 ..< rows:
        let v = sg.cols[ci][r]
        if v == MISSING: continue
        let b = floorDiv64(times[r] - start, width)
        if b < 0 or b >= span: continue
        let cnt = if nCol >= 0: (if sg.cols[nCol][r] == MISSING: 1'i64 else: sg.cols[nCol][r]) else: 1'i64
        n[b] = max(cnt, 1)
        avg[b] = convert(v, mp.fromScale, mp.tgt)
        let mv = if maxCol >= 0: (if sg.cols[maxCol][r] == MISSING: v else: sg.cols[maxCol][r]) else: v
        mx[b] = convert(mv, mp.fromScale, mp.tgt)
        any = true
      if not any: continue
      let scale = if mp.tgt.scale == 0: mp.fromScale else: mp.tgt.scale
      list.add BucketSeries(name: mp.tgt.name, scale: scale, start: start, interval: uint32(width),
                            n: n, min: avg, avg: avg, max: mx)
  for tier in targets:
    # skip data past this tier's retention
    if list.len == 0: break
    if list[0].start + 86400 <= now - tier.retention: continue
    if int64(tier.interval) mod int64(list[0].interval) != 0: continue
    if not mergeBuckets(scratch, cfg.dataDir, tier, list, batch): fail("WriteFailed")
  inc st.bucketsFiles

proc flock(fd: cint, op: cint): cint {.importc, header: "<sys/file.h>".}
var LOCK_EX {.importc, header: "<sys/file.h>".}: cint
var LOCK_NB {.importc, header: "<sys/file.h>".}: cint

proc isDigitName(name: string): bool =
  name.len == 14 and (name.endsWith(".htz") or name.endsWith(".csv"))

proc run(cfg: Config, srcDir: string): int =
  if not mkdirp(cfg.dataDir): fail("AccessDenied")
  let lockFd = posix.open(cstring(cfg.dataDir & "/lock"), O_RDWR or O_CREAT or O_CLOEXEC, 0o600)
  if lockFd < 0: fail("AccessDenied")
  defer: discard posix.close(lockFd)
  if flock(lockFd, LOCK_EX or LOCK_NB) != 0:
    eprint("vitals: the daemon is using " & cfg.dataDir & "; stop it first (or import into another --data directory)\n")
    return 1
  var scratch: Scratch
  # Files are written without syncs and made durable together (see
  # store.Batch); on an error the unflushed ones are dropped.
  let batch = newBatch(cfg.dataDir)
  defer: batch.discardAll()
  var st: Stats
  var rawDays, m1Days: seq[string]
  let now = nowS()
  let me = hostnameShort()
  defer: outFlush()
  for tierName in ["raw", "1m", "15m"]:
    let dir = srcDir & "/" & tierName
    var files: seq[string]
    for name in listDir(dir):
      if isDigitName(name): files.add name
    files.sort()
    for name in files:
      let day = name[0 ..< 10]
      if tierName != "raw":
        var covered = day in rawDays
        if tierName == "15m": covered = covered or day in m1Days
        if covered: continue
      let path = dir & "/" & name
      var blob: string
      if not readFileMax(path, 1 shl 30, blob):
        outWrite(path & ": " & (if pathExists(path): "AccessDenied" else: "FileNotFound") & "\n")
        continue
      let archive = name.endsWith(".htz")
      var text: string
      if archive:
        try: text = xzDecode(blob)
        except XzError as e:
          outWrite(path & ": " & e.msg & "\n")
          continue
      else:
        text = move blob
      var table: Table
      try: table = parseTable(text, archive)
      except ImportError as e:
        outWrite(path & ": " & e.msg & "\n")
        continue
      if table.host.len > 0 and table.host != me:
        outWrite("note: " & name & " was recorded on host '" & table.host & "', importing into this host's data\n")
      var nrows = 0
      for sg in table.segments: nrows += sg.rows
      st.rows += nrows
      if tierName == "raw":
        rawDays.add day
        importRaw(cfg, scratch, table, now, st, batch)
      else:
        if tierName == "1m":
          m1Days.add day
          importBuckets(cfg, scratch, table, [cfg.tiers.m1, cfg.tiers.m15], now, st, batch)
        else:
          importBuckets(cfg, scratch, table, [cfg.tiers.m15], now, st, batch)
      if batch.pending.len >= BatchLimit and not batch.flush(): fail("WriteFailed")
      outWrite(tierName & "/" & name & ": " & $nrows & " rows\n")
  if not batch.flush(): fail("WriteFailed")
  outWrite("imported " & $st.rows & " rows: " & $st.hours & " raw hours (" & $st.rawChunks &
           " raw chunks written, " & $st.skipped & " hours skipped because vitals already has them), " &
           $st.bucketsFiles & " rollup-only files\n")
  0

proc importHostTelemetry*(cfg: Config, srcDir: string): int =
  ## Exit status: 0, or 1 after "vitals: <Error>" like Zig's fail().
  try:
    run(cfg, srcDir)
  except ImportError as e:
    outFlush()
    eprint("vitals: " & e.msg & "\n")
    1

# exported for tests
proc newStats*(): Stats = Stats()
proc hours*(s: Stats): int = s.hours

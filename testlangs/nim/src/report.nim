## `vitals summary`, `vitals jobs` and `vitals export`.
##
## Data comes from the daemon (local socket, or `--host` name/address), which
## includes the open hour; without a daemon the local chunk files are read
## directly (the last, unsealed hour is then missing).

import std/[algorithm, json, math, strutils, posix]
import sys, codec, proto, store, series, config, energy
import jobs

const maxBuckets = 50_000
  ## Max buckets per series fetched for statistics.

type
  ReportError* = object of CatchableError
    ## msg is the Zig error name main prints ("" = print nothing).

proc fail(name: string) {.noreturn.} =
  raise newException(ReportError, name)

type
  Source = object
    cfg: Config
    conn: Conn
    connected: bool
    infoText: string
    names: seq[string]
    interval: uint32
    label: string

proc get(s: Source, key: string, ok: var bool): string =
  for line in s.infoText.split('\n'):
    let eq = line.find('=')
    if eq < 0: continue
    if line[0 ..< eq] == key:
      ok = true
      return line[eq + 1 .. ^1]
  ok = false
  ""

proc getOr(s: Source, key, dflt: string): string =
  var ok: bool
  result = s.get(key, ok)
  if not ok: result = dflt

proc num(s: Source, key: string, v: var float64): bool =
  var ok: bool
  let t = s.get(key, ok)
  if not ok: return false
  try:
    v = parseFloat(t)
    true
  except ValueError: false

proc params(s: Source): Params =
  result = defaultParams()
  var v: float64
  if s.num("baseline_watts", v): result.baselineWatts = v
  if s.num("psu_efficiency", v): result.psuEfficiency = v

proc localNames(root: string): seq[string] =
  ## Series names from the newest raw chunks (no daemon running).
  let dir = tierDir(root, "raw")
  let starts = listChunks(dir)
  var data: string
  var i = starts.len
  var seen = 0
  while i > 0 and seen < 3:
    dec i
    inc seen
    if not readChunk(dir, starts[i], data): continue
    try:
      var cr = openChunk(data)
      var e: Entry
      while cr.tryNext(e):
        if e.name notin result: result.add e.name
    except CorruptError: discard

proc awaitOrFail(c: var Conn, want: char, ms: cint): string =
  try: c.await(want, ms)
  except ServerError: fail("ServerError")
  except TimeoutError: fail("Timeout")
  except ClosedError: fail("Closed")
  except CorruptError: fail("Corrupt")

proc openSource(cfg: Config, hostArg: string, hasHost: bool): Source =
  result.cfg = cfg
  result.interval = 1
  var address = cfg.socket
  if hasHost:
    address = hostArg
    for h in cfg.hosts:
      if h.name == hostArg: address = h.address
  let fd = protoConnect(address)
  if fd >= 0:
    result.conn = initConn(fd)
    result.connected = true
    var b: string
    var at = frameBegin(b, reqInfo)
    frameEnd(b, at)
    at = frameBegin(b, reqSubscribe)
    frameEnd(b, at)
    discard result.conn.send(b)
    result.infoText = result.conn.awaitOrFail(respInfo, 5000)
    let dir = result.conn.awaitOrFail(respDirectory, 5000)
    # close and reconnect without the live subscription
    result.conn.close()
    let fd2 = protoConnect(address)
    if fd2 < 0: fail("Connect")
    result.conn = initConn(fd2)
    try:
      var r = initReader(dir)
      discard r.u32()
      let n = int(r.u16())
      for i in 0 ..< n:
        result.names.add r.str16()
        discard r.u32()
    except CorruptError: fail("Corrupt")
    var iv = 1.0
    discard result.num("interval", iv)
    result.interval = uint32(max(1, clampInt(iv, 86400)))
    result.label = result.getOr("host", address)
  else:
    if hasHost:
      eprint("vitals: cannot connect to " & address & "\n")
      fail("")
    result.names = localNames(cfg.dataDir)
    result.interval = cfg.interval
    result.label = hostnameShort() & " (files; open hour not included)"
    result.infoText = "baseline_watts=" & zfmt(cfg.baselineWatts) & "\npsu_efficiency=" & zfmt(cfg.psuEfficiency) &
      "\ncurrency=" & cfg.currency & "\n"
    if cfg.hasPrice: result.infoText.add "price_per_kwh=" & zfmt(cfg.pricePerKwh) & "\n"

proc close(s: var Source) =
  if s.connected: s.conn.close()

proc query(s: var Source, names: openArray[string], start, stop: int64, step: uint32): RFrame =
  if s.connected:
    var b: string
    encodeQuery(b, start, stop, step, names)
    discard s.conn.send(b)
    let payload = s.conn.awaitOrFail(respResult, 60_000)
    try: result = decodeResult(payload)
    except CorruptError: fail("Corrupt")
    # callers index series by position: a daemon must answer every name
    if result.series.len != names.len: fail("Corrupt")
    return
  # the daemon's limits: a huge --since must not allocate gigabytes
  let e = checkQuery(start, stop, step, names)
  if e.len > 0: fail(e)
  let tier = pickTier(s.cfg.tiers, start, step, nowS())
  var res = newResult(names, start, stop, step, tier.name)
  queryFiles(s.cfg.dataDir, tier, res)
  resultToFrame(res)

proc jobsJson(s: var Source, since: int64): string =
  if s.connected:
    var b: string
    b.addU32(9)
    b.add 'j'
    b.addI64(since)
    discard s.conn.send(b)
    return s.conn.awaitOrFail(respJobs, 30_000)
  result = "{\"live\":[],\"done\":["
  appendSummaries(s.cfg.dataDir & "/jobs", since, result)
  result.add "]}"

proc real(v: int32, scale: uint32): float64 = float64(v) / float64(max(scale, 1'u32))

proc pickStep(interval: uint32, span: int64, cap: int): uint32 =
  let per = floorDiv64(satAdd(span, int64(cap)) - 1, int64(cap))
  # at most a year per bucket (Zig main)
  var step = uint64(clamp(per, int64(interval), 365'i64 * 86400))
  # round to a whole multiple of the interval (and of a minute past an hour)
  if step > 60: step = (step + 59) div 60 * 60
  else: step = (step + uint64(interval) - 1) div uint64(interval) * uint64(interval)
  uint32(min(step, uint64(high(uint32)) div 60 * 60))

proc parseSince(arg: string, has: bool, dflt: string): int64 =
  let txt = if has: arg else: dflt
  var t: int64
  if parseTime(txt, nowS(), t): return t
  let d = parseDuration(txt)
  if d < 0:
    eprint("vitals: bad --since '" & txt & "' (use 7d, 12h, 30m or YYYY-MM-DD[ HH:MM])\n")
    fail("")
  nowS() - d

proc jsonStrOut(s: string) =
  var b: string
  jsonStr(b, s)
  outWrite(b)

proc jsonNum(v: float64, has = true) =
  if has and classify(v) notin {fcNan, fcInf, fcNegInf}: outWrite(zfmt(v, 3)) else: outWrite("null")

proc fmtPadF(v: float64, w, prec: int): string = padR(zfmt(v, prec), w)

# ---------------------------------------------------------------- summary

type Stats = object
  name, unit: string
  avg, p5, p50, p95, max: float64
  hasThr: bool
  thr, above: float64

proc computeStats(s: RSeries, st: var Stats): bool =
  var vals: seq[float64]
  var sum, n: float64
  var mx = -Inf
  var thr: float64
  let hasThr = defaultThreshold(s.name, thr)
  var above = 0.0
  for bk in s.b:
    if bk.n <= 0: continue
    let v = real(bk.avg, s.scale)
    let w = float64(bk.n)
    vals.add v
    sum += v * w
    n += w
    mx = max(mx, real(bk.max, s.scale))
    if hasThr and v > thr: above += w
  if vals.len == 0: return false
  vals.sort()
  proc q(p: float64): float64 = vals[int(round(p * float64(vals.len - 1)))]
  st = Stats(name: s.name, unit: unitSuffix(unitOf(s.name)), avg: sum / n, p5: q(0.05), p50: q(0.5),
             p95: q(0.95), max: mx, hasThr: hasThr, thr: thr, above: (if hasThr: 100 * above / n else: 0))
  true

proc summaryWanted(name: string): bool = not name.startsWith("c.")   # per-core: see cpu

type EnergyStats = object
  kwh, coveredS, avgW: float64
  hasIdle: bool
  idleW: float64
  hasMethod: bool
  meth: Method

proc lookup(f: ptr RFrame, i: int): proc (name: string, v: var float64): bool =
  result = proc (name: string, v: var float64): bool =
    let si = f[].find(name)
    if si < 0: return false
    let bk = f[].series[si].b[i]
    if bk.n <= 0: return false
    v = real(bk.avg, f[].series[si].scale)
    true

proc computeEnergy(src: var Source, start, stop: int64, step: uint32): EnergyStats =
  let ins = inputs(src.names)
  if ins.len == 0: return
  var f = src.query(ins, start, stop, step)
  var ws: seq[float64]
  let p = src.params()
  var j = 0.0
  for i in 0 ..< int(f.nb):
    # samples in this bucket: the most-covered input
    var n = 0'i32
    for s in f.series:
      if i < s.b.len: n = max(n, s.b[i].n)
    if n <= 0: continue
    var wl: Wall
    if not wall(lookup(addr f, i), src.names, p, wl): continue
    result.hasMethod = true
    result.meth = wl.meth
    let secs = float64(n) * float64(src.interval)
    # rollup buckets count samples of the underlying interval
    let covered = min(secs, float64(step))
    j += wl.w * covered
    result.coveredS += covered
    ws.add wl.w
  result.kwh = j / 3.6e6
  if result.coveredS > 0: result.avgW = j / result.coveredS
  if ws.len > 0:
    ws.sort()
    result.hasIdle = true
    result.idleW = ws[int(round(0.05 * float64(ws.len - 1)))]

proc summary*(cfg: Config, host: string, hasHost: bool, since: string, hasSince: bool, asJson: bool) =
  var src = openSource(cfg, host, hasHost)
  defer: src.close()
  let now = nowS()
  let startRaw = parseSince(since, hasSince, "7d")
  let span = satSub(now, startRaw)
  let step = pickStep(src.interval, span, maxBuckets)
  let start = startRaw - floorMod64(startRaw, int64(step))
  var stats: seq[Stats]
  var tier = ""
  var coverage = 0.0
  for name in src.names:
    if not summaryWanted(name): continue
    let f = src.query([name], start, now, step)
    tier = f.tier
    if f.series.len == 0: fail("Corrupt")
    if name == "cpu":
      var n = 0.0
      for bk in f.series[0].b:
        if bk.n > 0: n += float64(bk.n)
      let perBucket = float64(step) / float64(src.interval)
      coverage = 100 * n / (perBucket * float64(f.nb))
    var st: Stats
    if computeStats(f.series[0], st): stats.add st
  let es = computeEnergy(src, start, now, step)
  var price: float64
  let hasPrice = src.num("price_per_kwh", price)
  let cur = src.getOr("currency", "$")
  if asJson:
    outWrite("{\"host\":")
    jsonStrOut(src.label)
    outWrite(",\"start\":" & $start & ",\"end\":" & $now & ",\"step\":" & $step & ",\"tier\":")
    jsonStrOut(tier)
    outWrite(",\"coverage_pct\":")
    jsonNum(coverage)
    outWrite(",\"series\":[")
    for i, s in stats:
      if i > 0: outWrite(",")
      outWrite("{\"name\":")
      jsonStrOut(s.name)
      outWrite(",\"unit\":")
      jsonStrOut(s.unit)
      for (k, v) in [("avg", s.avg), ("p5", s.p5), ("p50", s.p50), ("p95", s.p95), ("max", s.max)]:
        outWrite(",\"" & k & "\":")
        jsonNum(v)
      outWrite(",\"threshold\":")
      jsonNum(s.thr, s.hasThr)
      outWrite(",\"above_pct\":")
      jsonNum(s.above, s.hasThr)
      outWrite("}")
    outWrite("],\"energy\":{\"kwh\":")
    jsonNum(es.kwh)
    outWrite(",\"avg_w\":")
    jsonNum(es.avgW)
    outWrite(",\"covered_s\":")
    jsonNum(es.coveredS)
    outWrite(",\"cost\":")
    jsonNum(es.kwh * price, hasPrice)
    outWrite(",\"currency\":")
    jsonStrOut(cur)
    outWrite(",\"idle_w\":")
    jsonNum(es.idleW, es.hasIdle)
    outWrite(",\"idle_kwh_year\":")
    jsonNum(es.idleW * 8.766, es.hasIdle)
    outWrite(",\"idle_cost_year\":")
    jsonNum(es.idleW * 8.766 * price, es.hasIdle and hasPrice)
    outWrite(",\"method\":")
    jsonStrOut(if es.hasMethod: $es.meth else: "none")
    outWrite("}}\n")
    outFlush()
    return
  outWrite(src.label & "  ·  " & fmtLocal(start) & " → " & fmtLocal(now) & "  ·  coverage " & zfmt(coverage, 1) &
    "%  ·  " & tier & " tier, " & $step & "s buckets\n\n")
  outWrite(padL("series", 18) & " " & padR("unit", 6) & " " & padR("avg", 9) & " " & padR("p5", 9) & " " &
    padR("p50", 9) & " " & padR("p95", 9) & " " & padR("max", 9) & "  time above\n")
  for s in stats:
    let above = if s.hasThr: fmtPadF(s.above, 5, 1) & "% >" & zfmt(s.thr) else: ""
    outWrite(padL(s.name, 18) & " " & padR(s.unit, 6) & " " & fmtPadF(s.avg, 9, 1) & " " & fmtPadF(s.p5, 9, 1) &
      " " & fmtPadF(s.p50, 9, 1) & " " & fmtPadF(s.p95, 9, 1) & " " & fmtPadF(s.max, 9, 1) & "  " & above & "\n")
  outWrite("\n")
  if es.hasMethod:
    outWrite("energy   " & zfmt(es.kwh, 2) & " kWh over " & zfmt(es.coveredS / 3600, 1) & " h  ·  avg " &
      zfmt(es.avgW, 0) & " W  ·  " & methodText(es.meth) & "\n")
    if hasPrice: outWrite("cost     " & cur & zfmt(es.kwh * price, 2) & " at " & cur & zfmt(price) & "/kWh\n")
    if es.hasIdle:
      let w = es.idleW
      outWrite("idle     floor (p5) " & zfmt(w, 0) & " W  ·  " & zfmt(w * 8.766, 0) & " kWh/year")
      if hasPrice: outWrite("  ·  " & cur & zfmt(w * 8.766 * price, 0) & "/year")
      outWrite("\n")
  else:
    outWrite("energy   no power series recorded\n")
  outFlush()

# ---------------------------------------------------------------- jobs

type JobRow = object
  key: string
  count, live: int
  wall, resCoreS, usedCoreS, p95Max, memPeak, resMem, vramPeak, gpuS, wh, lastEnd: float64

proc jstr(o: JsonNode, k: string): string =
  let x = o.getOrDefault(k)
  if x != nil and x.kind == JString: x.str else: ""

proc jnum(o: JsonNode, k: string): float64 =
  let x = o.getOrDefault(k)
  if x == nil: return 0
  case x.kind
  of JInt: float64(x.num)
  of JFloat: x.fnum
  else: 0

proc dur(s0: float64): string =
  let s = uint64(satI64(max(s0, 0.0)))   # NaN -> 0, huge -> i64 max
  if s < 3600: return $(s div 60) & "m" & align($(s mod 60), 2, '0') & "s"
  if s < 86400 * 2: return $(s div 3600) & "h" & align($(s mod 3600 div 60), 2, '0') & "m"
  $(s div 86400) & "d" & align($(s mod 86400 div 3600), 2, '0') & "h"

proc bytesTxt(n: float64): string = humanBytes(max(n, 0))

proc jobsCmd*(cfg: Config, host: string, hasHost: bool, since: string, hasSince: bool, by: string, hasBy: bool,
              asJson: bool) =
  var src = openSource(cfg, host, hasHost)
  defer: src.close()
  let sinceT = parseSince(since, hasSince, "7d")
  let text = src.jobsJson(sinceT)
  if asJson and not hasBy:
    outWrite(text)
    outWrite("\n")
    outFlush()
    return
  var keyField = ""
  if hasBy:
    if by in ["label", "as", "repo"]: keyField = by
    elif by in ["agent", "requester"]: keyField = "as"
    else:
      eprint("vitals: --by takes label, as (requester) or repo\n")
      fail("")
  # the reply comes from the socket or the network: anything but an
  # object is Corrupt (Zig jobRows)
  var v: JsonNode
  try: v = parseJson(text)
  except CatchableError: fail("Corrupt")
  if v.kind != JObject: fail("Corrupt")
  var rows: seq[JobRow]
  if true:
    for part in ["live", "done"]:
      let arr = v.getOrDefault(part)
      if arr == nil or arr.kind != JArray: continue
      for m in arr.elems:
        if m.kind != JObject: continue
        let key = if keyField.len > 0: jstr(m, keyField) else: jstr(m, "lease")
        var ri = -1
        if keyField.len > 0:
          for i, r in rows:
            if r.key == key: ri = i
        if ri < 0:
          rows.add JobRow(key: (if keyField.len == 0 and jstr(m, "label").len > 0: jstr(m, "label") else: key))
          ri = rows.len - 1
        template r: untyped = rows[ri]
        let wall = jnum(m, "wall")
        inc r.count
        if part == "live": inc r.live
        r.wall += wall
        r.resCoreS += jnum(m, "res_cores") * wall
        r.usedCoreS += jnum(m, "cores_avg") * wall
        r.p95Max = max(r.p95Max, jnum(m, "cores_p95"))
        r.memPeak = max(r.memPeak, jnum(m, "mem_peak"))
        r.resMem = max(r.resMem, jnum(m, "res_mem"))
        r.vramPeak = max(r.vramPeak, jnum(m, "vram_peak"))
        r.gpuS += jnum(m, "gpu_active_s")
        r.wh += jnum(m, "e_wh")
        r.lastEnd = max(r.lastEnd, if m.hasKey("end"): jnum(m, "end") else: float64(nowS()))
  rows.sort(proc (x, y: JobRow): int = (if x.wh > y.wh: -1 elif y.wh > x.wh: 1 else: 0))
  var price: float64
  let hasPrice = src.num("price_per_kwh", price)
  let cur = src.getOr("currency", "$")
  if asJson:
    outWrite("[")
    for i, r in rows:
      if i > 0: outWrite(",")
      outWrite("{\"key\":")
      jsonStrOut(r.key)
      outWrite(",\"jobs\":" & $r.count & ",\"live\":" & $r.live & ",\"wall_s\":" & zfmt(r.wall, 0) &
        ",\"reserved_core_h\":" & zfmt(r.resCoreS / 3600, 2) & ",\"used_core_h\":" & zfmt(r.usedCoreS / 3600, 2) &
        ",\"cores_p95_max\":" & zfmt(r.p95Max, 2) & ",\"mem_peak\":" & zfmt(r.memPeak, 0) & ",\"res_mem\":" &
        zfmt(r.resMem, 0) & ",\"vram_peak\":" & zfmt(r.vramPeak, 0) & ",\"gpu_active_s\":" & zfmt(r.gpuS, 0) &
        ",\"wh\":" & zfmt(r.wh, 2) & ",\"cost\":")
      jsonNum(r.wh / 1000 * price, hasPrice)
      outWrite("}")
    outWrite("]\n")
    outFlush()
    return
  outWrite(src.label & "  ·  jobs since " & fmtLocal(sinceT) & (if not src.connected: " (finished jobs only)" else: "") & "\n\n")
  outWrite(padL(if keyField.len > 0: keyField else: "job", 30) & " " & padR("n", 4) & " " & padR("wall", 8) & " " &
    padR("core-h used/res", 13) & " " & padR("p95", 5) & " " & padR("mem peak/res", 15) & " " & padR("vram", 7) & " " &
    padR("gpu-h", 6) & " " & padR("energy", 9) & " " & padR("cost", 8) & "\n")
  for r in rows:
    let key = if r.key.len == 0: "(none)" else: utf8Prefix(r.key, 30)
    outWrite(padL(key, 30) & " " & padR($r.count, 4) & " " & padR(dur(r.wall), 8) & " " &
      padR(zfmt(r.usedCoreS / 3600, 1) & "/" & zfmt(r.resCoreS / 3600, 1), 13) & " " & fmtPadF(r.p95Max, 5, 1) & " " &
      padR(bytesTxt(r.memPeak) & "/" & (if r.resMem > 0: bytesTxt(r.resMem) else: "-"), 15) & " " &
      padR((if r.vramPeak > 0: bytesTxt(r.vramPeak) else: "-"), 7) & " " & fmtPadF(r.gpuS / 3600, 6, 1) & " " &
      padR(zfmt(r.wh, 1) & "Wh", 9) & " " & padR((if hasPrice: cur & zfmt(r.wh / 1000 * price, 2) else: "-"), 8) &
      (if r.live > 0: "  (running)" else: "") & "\n")
  if rows.len == 0:
    # why nothing is listed: tracking off (info jobs=0), agent-coord not
    # installed (the answer's agent_coord is false), or no jobs
    var jok: bool
    let ji = src.get("jobs", jok)
    let ac = v.getOrDefault("agent_coord")
    let note = if jok and ji == "0": jobsMsgOff
               elif ac != nil and ac.kind == JBool and not ac.getBool: jobsMsgNoAgentCoord
               else: "no agent-coord jobs in this period"
    outWrite(note & "\n")
  outFlush()

# ---------------------------------------------------------------- export

proc exportCsv*(cfg: Config, host: string, hasHost: bool, since: string, hasSince: bool, until: string,
                hasUntil: bool, stepArg: string, hasStep: bool, seriesArg: string, hasSeries: bool, withWall: bool) =
  var src = openSource(cfg, host, hasHost)
  defer: src.close()
  let startRaw = parseSince(since, hasSince, "1d")
  var stop = nowS()
  if hasUntil and not parseTime(until, nowS(), stop): fail("BadArgs")
  if stop <= startRaw: fail("BadArgs")
  # the store cannot hold times outside +-2^62 s (Zig main)
  if not saneTime(startRaw) or not saneTime(stop): fail("BadArgs")
  let span = satSub(stop, startRaw)
  var step: uint32
  if hasStep:
    let d = parseDuration(stepArg)
    if d < 0 or d > int64(high(uint32)): fail("BadArgs")   # Zig: @intCast panics past u32
    step = uint32(d)
  else:
    step = pickStep(src.interval, span, 200_000)
  step = max(step, src.interval)
  if floorDiv64(span, int64(step)) > 200_000: step = pickStep(src.interval, span, 200_000)
  let start = startRaw - floorMod64(startRaw, int64(step))
  # before the columns are allocated (daemon or not)
  block:
    let e = checkQuery(start, stop, step, [])
    if e.len > 0: fail(e)
  var names: seq[string]
  if hasSeries:
    for n in seriesArg.split(','):
      if n.len > 0: names.add n
  else:
    for n in src.names:
      if summaryWanted(n): names.add n
  # one column at a time keeps frames small
  let nb = int(floorDiv64(stop - start + int64(step) - 1, int64(step)))
  var cols = newSeq[seq[float64]](names.len)
  for ci, n in names:
    cols[ci] = newSeq[float64](nb)
    for x in cols[ci].mitems: x = NaN
    let f = src.query([n], start, stop, step)
    if f.series.len == 0: continue
    let s = f.series[0]
    for i, bk in s.b:
      if bk.n > 0 and i < nb: cols[ci][i] = real(bk.avg, s.scale)
  var wallCol: seq[float64]
  var haveWall = false
  if withWall:
    let ins = inputs(src.names)
    if ins.len > 0:
      var f = src.query(ins, start, stop, step)
      wallCol = newSeq[float64](nb)
      for x in wallCol.mitems: x = NaN
      let p = src.params()
      for i in 0 ..< min(nb, int(f.nb)):
        var w: Wall
        if wall(lookup(addr f, i), src.names, p, w): wallCol[i] = w.w
      haveWall = true
  outWrite("time,unix")
  for n in names: outWrite("," & n)
  if haveWall: outWrite(",wall_w")
  outWrite("\n")
  var row: string   # one line, reused: cells are appended in place
  for i in 0 ..< nb:
    var any = false
    for c in cols:
      if c[i] == c[i]: any = true
    if not any: continue
    let t = start + int64(i) * int64(step)
    let tm = localTm(t)
    proc p2(v: cint): string = align($v, 2, '0')
    row.setLen(0)
    row.add align($(tm.tm_year + 1900), 4, '0') & "-" & p2(tm.tm_mon + 1) & "-" & p2(tm.tm_mday) & "T" &
      p2(tm.tm_hour) & ":" & p2(tm.tm_min) & ":" & p2(tm.tm_sec)
    row.add ','
    row.addInt t
    for c in cols:
      row.add ','
      if c[i] == c[i]: row.zfmtAdd(c[i])
    if haveWall:
      row.add ','
      if wallCol[i] == wallCol[i]: row.zfmtAdd(wallCol[i], 1)
    row.add '\n'
    outWrite(row)
  outFlush()

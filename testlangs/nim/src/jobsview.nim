## TUI jobs view: live agent-coord jobs (reserved vs used cores, memory, GPU,
## power, energy) plus jobs that ended in the last 24 h. Data comes from the
## daemon's 'j' request every 2 s.

import std/[json, algorithm, math, strutils]
import sys, term, proto, tuidata, graph

const maxRows = 48

type
  Row* = object
    lease*, label*, who*, locks*: string
    wall*, resCores*, resMem*: float64
    coresNow*: float64     ## NaN = none
    coresAvg*, coresP95*: float64
    memNow*: float64       ## MiB
    memPeak*: float64      ## bytes
    vram*: float64         ## MiB
    vramPeak*: float64
    sm*: float64
    smAvg*: float64
    watts*: float64
    eWh*, ending*: float64
    spark*: array[60, float32]

  View* = ref object
    lastReqNs*: uint64
    live*, done*: seq[Row]
    have*: bool
    raw*: string        ## last jobs answer as received (the host cache keeps a copy)
    cachedAt*: int64    ## when the shown list was cached, 0 when fresh
    price*: float64
    currency*: string
    macos*: bool        ## jobs are process trees: measured energy, no pressure or per-process GPU
    off*: bool          ## the daemon's config turns job tracking off (info jobs=0)
    noAgentCoord*: bool ## the answer says agent-coord's state.json is missing
                        ## (agent_coord false; an older daemon does not say: found)

proc newView*(): View = View(price: noVal, currency: "$")

proc maybeRequest*(v: View, cn: var Conn) =
  let now = monoNs()
  if now - v.lastReqNs < 2_000_000_000'u64 and v.lastReqNs != 0: return
  v.lastReqNs = now
  var b = ""
  b.addU32(9)
  b.add 'j'
  b.addI64(nowS() - 86400)
  discard cn.send(b)

proc jsonDepthOk(s: openArray[char], maxDepth: int): bool =
  ## Reject deeply nested input before handing it to the recursive parser.
  var depth = 0
  var inStr = false
  var esc = false
  for c in s:
    if inStr:
      if esc: esc = false
      elif c == '\\': esc = true
      elif c == '"': inStr = false
    elif c == '"': inStr = true
    elif c == '[' or c == '{':
      inc depth
      if depth > maxDepth: return false
    elif c == ']' or c == '}': dec depth
  true

proc str(n: JsonNode, key: string): string =
  let x = n.getOrDefault(key)
  if x != nil and x.kind == JString: x.str else: ""

proc numOf(x: JsonNode): float64 =
  if x == nil: return noVal
  case x.kind
  of JInt: float64(x.num)
  of JFloat: x.fnum
  else: noVal

proc num(n: JsonNode, key: string): float64 = numOf(n.getOrDefault(key))

proc fill(rows: var seq[Row], arr: JsonNode) =
  rows.setLen(0)
  if arr == nil or arr.kind != JArray: return
  for o in arr.elems:
    if o.kind != JObject or rows.len == maxRows: continue
    var r = Row(lease: str(o, "lease"), label: str(o, "label"), who: str(o, "as"), locks: str(o, "locks"),
                wall: num(o, "wall").orElse(0), resCores: num(o, "res_cores").orElse(0),
                resMem: num(o, "res_mem").orElse(0), coresAvg: num(o, "cores_avg").orElse(0),
                coresP95: num(o, "cores_p95").orElse(0), memPeak: num(o, "mem_peak").orElse(0),
                vramPeak: num(o, "vram_peak").orElse(0), smAvg: num(o, "sm_avg").orElse(0),
                eWh: num(o, "e_wh").orElse(0), ending: num(o, "end").orElse(0),
                coresNow: noVal, memNow: noVal, vram: noVal, sm: noVal, watts: noVal)
    let nw = o.getOrDefault("now")
    if nw != nil and nw.kind == JObject:
      r.coresNow = num(nw, "cpu")
      r.memNow = num(nw, "mem")
      r.vram = num(nw, "vram")
      r.sm = num(nw, "sm")
      r.watts = num(nw, "w")
    for k in 0 ..< r.spark.len: r.spark[k] = NaN.float32
    let sp = o.getOrDefault("spark")
    if sp != nil and sp.kind == JArray:
      for i, e in sp.elems:
        if i >= r.spark.len: break
        let f = numOf(e)
        r.spark[i] = (if f.isNaN: NaN.float32 else: float32(f))
    rows.add r

proc parse(v: View, payload: openArray[char]) =
  if not jsonDepthOk(payload, 64): return
  var val: JsonNode
  try:
    var s = newString(payload.len)
    if payload.len > 0: copyMem(addr s[0], unsafeAddr payload[0], payload.len)
    val = parseJson(s)
  except CatchableError:
    return
  if val == nil or val.kind != JObject: return
  let ac = val.getOrDefault("agent_coord")
  v.noAgentCoord = ac != nil and ac.kind == JBool and not ac.getBool
  fill(v.live, val.getOrDefault("live"))
  fill(v.done, val.getOrDefault("done"))
  # most recent first; live jobs by power (both stable, as Zig's sort)
  v.done.sort(proc (x, y: Row): int =
    if x.ending > y.ending: -1 elif y.ending > x.ending: 1 else: 0)
  v.live.sort(proc (x, y: Row): int =
    let a = x.watts.orElse(0)
    let b = y.watts.orElse(0)
    if a > b: -1 elif b > a: 1 else: 0)
  v.have = true

proc onJobs*(v: View, payload: openArray[char]) =
  ## A jobs answer from the daemon: fresh.
  v.raw.setLen(payload.len)
  if payload.len > 0: copyMem(addr v.raw[0], unsafeAddr payload[0], payload.len)
  v.cachedAt = 0
  v.parse(payload)

proc restore*(v: View, payload: string, saved: int64) =
  ## Show a cached answer saved at `saved` (marked with its age).
  v.raw = payload
  v.parse(payload)
  v.cachedAt = if v.have: saved else: 0

proc reset*(v: View) =
  ## Forget the shown list (host switch): loading until an answer comes.
  v.have = false
  v.live.setLen(0)
  v.done.setLen(0)
  v.cachedAt = 0
  v.raw.setLen(0)
  v.lastReqNs = 0

proc dur(sIn: float64): string =
  let s = uint64(clampU(zmax(sIn, 0), high(int)))
  if s < 3600: return $(s div 60) & "m" & align($(s mod 60), 2, '0') & "s"
  if s < 86400: return $(s div 3600) & "h" & align($(s mod 3600 div 60), 2, '0') & "m"
  $(s div 86400) & "d" & align($(s mod 86400 div 3600), 2, '0') & "h"

proc name(r: Row): string = (if r.label.len > 0: r.label else: r.lease)

proc costStr(v: View, wh: float64): string =
  if v.price.isNaN: return ""
  " " & v.currency & zfmt(wh / 1000 * v.price, 2)

const blocks = [32'u32, 0x2581, 0x2582, 0x2583, 0x2584, 0x2585, 0x2586, 0x2587, 0x2588]

proc draw*(v: View, s: Screen, host: string, connected: bool, tracked: int) =
  ## `tracked`: -1 while the host's info is unknown, 0 when its daemon does
  ## not track agent-coord jobs (jobs = false, or an older daemon), 1 when it does.
  var y = 0
  discard s.text(0, y, host, stBold, s.w)
  let hw = ulen(host)  # columns, not bytes
  let tx = hw + s.text(hw, y, " · jobs", stDim, max(0, s.w - hw))
  if v.cachedAt != 0 and v.have:
    let age = max(0'i64, nowS() - v.cachedAt)
    discard s.text(tx, y, " · cached " & $age & "s ago", stDim, max(0, s.w - tx))
  inc y
  if not connected:
    discard s.text(0, y + 1, "jobs need a daemon (vitals daemon)", stDim, s.w)
    return
  if tracked < 0:
    discard s.text(0, y + 1, "loading…", stDim, s.w)
    return
  if tracked == 0:
    discard s.text(0, y + 1, (if v.off: jobsMsgOff else: jobsMsgOld), stDim, s.w)
    return
  if not v.have:
    discard s.text(0, y + 1, "loading…", stDim, s.w)
    return
  let w = s.w
  s.repeat(0, y, 0x2500, w, stDim)
  discard s.text(2, y, " running " & $v.live.len & " ", stBold, w)
  inc y
  if v.live.len == 0:
    discard s.text(0, y, (if v.noAgentCoord: jobsMsgNoAgentCoord else: "no agent-coord jobs running"), stDim, w)
    inc y
  let nameW = min(28, w div 4)
  for r in v.live:
    if y + 2 >= s.h: break
    discard s.text(0, y, name(r), stBold, nameW)
    var x = nameW + 1
    discard s.text(x, y, cutText(r.who & " " & r.lease, 256), stDim, max(0, w - x))
    let wall = dur(r.wall)
    if w > wall.len: discard s.text(w - wall.len, y, wall, stDim, wall.len)
    inc y
    # cores: used/reserved bar + sparkline
    let cn = r.coresNow.orElse(0)
    let pct = if r.resCores > 0: cn / r.resCores * 100 else: noVal
    let head = "CPU " & padR(zfmt(cn, 2), 5) & "/" & padL(zfmt(r.resCores, 1), 4)
    x = s.text(0, y, head, pctColor(pct), w)
    x += 1
    let sw = min(30, w div 4)
    var top = float32(zmax(r.resCores, 1))
    for p in r.spark:
      if not p.isNaN: top = float32(zmax(float64(top), float64(p)))
    for i in 0 ..< sw:
      let val = r.spark[r.spark.len - sw + i]
      if val.isNaN: continue
      # a negative remote value would panic Zig's @intFromFloat
      let lvl = toIdx(zmin(8, round(float64(val / top * 8))))
      let sty = if r.resCores > 0 and float64(val) > r.resCores * 1.05: fgc(cRed) else: fgc(cCyan)
      s.put(x + i, y, blocks[min(lvl, 8)], sty)
    x += sw + 2
    let mem = "mem " & human(r.memNow.orElse(0) * 1024 * 1024, "") & " pk " & human(r.memPeak, "") & "/" &
              (if r.resMem > 0: human(r.resMem, "") else: "-")
    x += s.text(x, y, mem, stPlain, max(0, w - x)) + 2
    if r.vram.has or r.vramPeak > 0:
      let g = "GPU " & zfmt(r.sm.orElse(0), 0) & "% " & human(r.vram.orElse(0) * 1024 * 1024, "")
      x += s.text(x, y, g, pctColor(r.sm), max(0, w - x)) + 2
    let pw = (if r.watts.isNaN: "n/a" else: wattsStr(r.watts)) & " " & zfmt(r.eWh, 1) & "Wh" & v.costStr(r.eWh)
    if w > x + pw.len: discard s.text(w - pw.len, y, pw, fgc(cYellow), pw.len)
    else: discard s.text(x, y, pw, fgc(cYellow), max(0, w - x))
    inc y
  # finished jobs: one line each
  if y + 2 < s.h:
    s.repeat(0, y, 0x2500, w, stDim)
    discard s.text(2, y, " ended in 24h: " & $v.done.len & " ", stBold, w)
    inc y
  for r in v.done:
    if y + 1 >= s.h: break
    discard s.text(0, y, name(r), stPlain, nameW)
    # Zig: @intFromFloat(r.end) panics on a huge remote value
    let tm = localTm(int64(clampU(zclamp(r.ending, 0, 1e12), high(int))))
    let line = align($tm.tm_hour, 2, '0') & ":" & align($tm.tm_min, 2, '0') & " " & padR(dur(r.wall), 7) &
      " cores " & zfmt(r.coresAvg, 1) & "/" & zfmt(r.resCores, 1) & " p95 " & zfmt(r.coresP95, 1) &
      "  pk " & human(r.memPeak, "") & "  " & zfmt(r.eWh, 1) & "Wh" & v.costStr(r.eWh)
    let over = r.resCores > 0 and r.coresP95 > r.resCores * 1.1
    discard s.text(nameW + 1, y, line, (if over: fgc(cYellow) else: stDim), max(0, w - (nameW + 1)))
    inc y
  discard s.text(0, s.h - 1, (if v.macos: "j back · q quits · cores used/reserved · energy measured per process · pressure, GPU n/a"
                              else: "j back · q quits · cores used/reserved · energy apportioned by CPU share and GPU SM"), stDim, w)

## Classic TUI view (tui.zig): one column on a narrow terminal, two on a
## wide one, graphs that grow with the space, a sticky panel layout.

import std/[strutils, math]
import sys, term, graph, tuiapp

const blocks = [32'u32, 0x2581, 0x2582, 0x2583, 0x2584, 0x2585, 0x2586, 0x2587, 0x2588]

# ---------------------------------------------------------------- layout

proc sum(h: openArray[int]): int =
  for x in h: result += x

proc twoColHeight(h: openArray[int]): int =
  var hl, hr = 0
  for x in h:
    if hl <= hr: hl += x else: hr += x
  max(hl, hr)

proc body(l: Layout, h: openArray[int], ncol: int): int =
  var t = [0, 0]
  for i, x in h: t[if ncol == 1: 0 else: l.side[i]] += x
  max(t[0], t[1])

type Measure* = proc (gh: int, outp: var array[16, int]): int

proc plan*(l: var Layout, key: LayoutKey, rows, ncol: int, measure: Measure, heights: var array[16, int]): int =
  ## Sticky panel layout: the graph height and each panel's column are
  ## chosen once per key; when the cached layout no longer fits, gh shrinks
  ## first, and only if even gh = 0 does not fit are panels reassigned.
  if l.valid and l.key == key:
    var gh = l.gh
    while true:
      let np = measure(gh, heights)
      if np != key.np: break
      if l.body(heights.toOpenArray(0, np - 1), ncol) + 2 <= rows:
        l.gh = gh
        return np
      if gh == 0: break
      dec gh
  var gh = clamp(rows div 3, 8, 30)
  var np = 0
  while true:
    np = measure(gh, heights)
    let b = if ncol == 1: sum(heights.toOpenArray(0, np - 1)) else: twoColHeight(heights.toOpenArray(0, np - 1))
    if b + 2 <= rows or gh == 0: break
    dec gh
  var hl, hr = 0
  for i in 0 ..< np:
    let x = heights[i]
    if ncol == 1 or hl <= hr:
      l.side[i] = 0
      hl += x
    else:
      l.side[i] = 1
      hr += x
  l.gh = gh
  l.key = key
  l.valid = true
  np

# ---------------------------------------------------------------- panel writer

type P = object
  scr: Screen
  x, w, y: int
  dry: bool
  lines: int

proc row(p: P): int {.inline.} = p.y + p.lines
proc nl(p: var P) {.inline.} = inc p.lines

proc txt(p: P, col: int, s: string, st: Style): int {.discardable.} =
  if p.dry or col >= p.w: return ulen(s)
  p.scr.text(p.x + col, p.row, s, st, p.w - col)

proc rep(p: P, col: int, ch: uint32, n: int, st: Style) =
  if p.dry: return
  var i = 0
  while i < n and col + i < p.w:
    p.scr.put(p.x + col + i, p.row, ch, st)
    inc i

proc put(p: P, col: int, ch: uint32, st: Style) =
  if p.dry or col >= p.w: return
  p.scr.put(p.x + col, p.row, ch, st)

proc section(p: var P, title: string) =
  var x = p.txt(0, "─ ", stDim)
  x += p.txt(x, title, stBold)
  x += p.txt(x, " ", stPlain)
  if x < p.w: p.rep(x, 0x2500, p.w - x, stDim)
  p.nl()

proc bar(p: P, col: int, pct: float64, bw: int) =
  if pct.isNaN:
    p.rep(col, 0x00B7, bw, stDim)
    return
  let n = toIdx(round(zclamp(pct, 0, 100) / 100 * float64(bw)))
  p.rep(col, 0x2588, n, pctColor(pct))
  p.rep(col + n, 0x2591, bw - n, stDim)

proc pctVal(v: float64): string = padR(zfmt(v, 0), 3) & "%"

proc barLine(p: var P, label: string, pct: float64, right: string, rw: int, valueIn: string, lw: int,
             hasValue = false) =
  ## LABEL ████░░░ 42% right   (bar fills the width left over).
  let value = if hasValue: valueIn elif pct.has: pctVal(pct) else: " n/a"
  let vw = max(4, ulen(value))
  let need = lw + 1 + 1 + vw + 1 + rw
  let bw = if p.w > need + 4: p.w - need else: 4
  p.txt(0, label, stBold)
  var x = lw + 1
  bar(p, x, pct, bw)
  x += bw + 1
  x += vw - ulen(value)
  x += p.txt(x, value, pctColor(pct))
  x += 1
  let rl = ulen(right)
  if rw > rl: x += rw - rl
  p.txt(x, right, stPlain)
  p.nl()

proc ramStacked(p: var P, d: SDir, mt: float64, right: string, rw: int, linux: bool) =
  ## RAM split as Activity Monitor shows it: app, wired, compressed, cached
  ## files and free, as one stacked bar plus a legend line.
  let appV = d.get("mem.app").orElse(0)
  let wired = d.get("mem.wired").orElse(0)
  var compV = d.get("mem.comp")
  if compV.isNaN: compV = d.get("zram.mem")
  let comp = compV.orElse(0)
  let free = d.get("mem.free").orElse(0)
  let rest = zmax(0, mt - appV - wired - comp - free)
  let cache = zmin(d.get("mem.cache").orElse(rest), rest)
  let all = [((if linux: "used" else: "app"), appV, fgc(cYellow)),
             ((if linux: "kernel" else: "wired"), wired, fgc(cRed)),
             ((if linux: "zram" else: "comp"), comp, fgc(cMagenta)),
             ("cache", cache, fgc(cCyan))]
  var segs: seq[(string, float64, Style)]
  for i, sg in all:
    if i == 2 and compV.isNaN: continue
    segs.add sg
  let used = appV + wired + comp
  let pct = 100 * used / mt
  let value = pctVal(pct)
  let vw = max(4, ulen(value))
  let need = 4 + 1 + 1 + vw + 1 + rw
  let bw = if p.w > need + 4: p.w - need else: 4
  p.txt(0, "RAM", stBold)
  var x = 5
  var acc = 0.0
  var drawn = 0
  for sg in segs:
    acc += sg[1]
    let upto = toIdx(round(zclamp(acc / mt, 0, 1) * float64(bw)))
    if upto > drawn:
      p.rep(x + drawn, 0x2588, upto - drawn, sg[2])
      drawn = upto
  if bw > drawn: p.rep(x + drawn, 0x2591, bw - drawn, stDim)
  x += bw + 1
  x += vw - ulen(value)
  x += p.txt(x, value, pctColor(pct))
  x += 1
  let rl = ulen(right)
  if rw > rl: x += rw - rl
  p.txt(x, right, stPlain)
  p.nl()
  # legend: ■app ■wired ■comp ■cache free (trailing items dropped when narrow)
  var lx = 4
  var broke = false
  for sg in segs:
    let t = sg[0] & " " & human(sg[1] * 1048576, "")
    if lx > 5: inc lx
    if lx + 1 + ulen(t) > p.w:
      broke = true
      break
    lx += p.txt(lx, "■", sg[2])
    lx += p.txt(lx, t, stDim)
    inc lx
  if not broke:
    let t = "free " & human(free * 1048576, "")
    if lx > 5: inc lx
    if lx + ulen(t) <= p.w: p.txt(lx, t, stDim)
  p.nl()

proc graph[S](p: var P, src: S, h: int, top: float64, tint: Style, hasTint: bool) =
  ## Multi-row block graph of the last w values, h rows tall.
  let w = p.w
  var r = h
  while r > 0:
    dec r
    if not p.dry:
      for i in 0 ..< w:
        let v = src.at(w, i)
        var lv = 0
        if not v.isNaN:
          let frac = if top > 0: zmax(0, float64(v)) / top else: 0.0
          lv = toIdx(round(zmin(1.0, frac) * float64(h * 8)))
          if v > 0 and lv == 0: lv = 1
        let c = if lv > r * 8: min(8, lv - r * 8) else: 0
        if c > 0:
          let st = if hasTint: tint elif top == 100: pctColor(if v.isNaN: noVal else: float64(v)) else: stDim
          p.put(i, blocks[c], st)
        elif r == 0:
          p.put(i, 0x2581, stDim)
    p.nl()

proc zmaxOf(z: FSlice, n: int): float32 =
  var m = 0.0'f32
  let k = min(n, z.len)
  for i in z.len - k ..< z.len:
    let x = z[i]
    if not x.isNaN: m = float32(zmax(float64(m), float64(x)))
  m

proc coreNumbers(p: var P, cores: openArray[float64], brk: int) =
  ## Narrow layouts: per-core percentages as compact numbers that wrap.
  var x = 0
  for i, v in cores:
    let pct = toIdx(round(zclamp(v, 0, 100)))
    let t = $pct
    let sep = brk >= 0 and brk == i and i > 0
    let need = (if x > 0: 1 else: 0) + (if sep: 2 else: 0) + t.len
    if x > 0 and x + need > p.w:
      p.nl()
      x = 0
    if x > 0: inc x
    if sep:
      p.put(x, 0x2502, stDim)
      x += 2
    x += p.txt(x, t, pctColor(v))
  p.nl()

proc coreStrip(p: var P, cores: openArray[float64], h: int, groups: bool, g0: int) =
  let n = cores.len
  if n == 0: return
  let w = p.w
  let gap = if 2 * n - 1 <= w: 1 else: 0
  let room = w - (if groups: 1 else: 0)
  let cw = clamp(max(0, (room + gap) div n - gap), 1, 5)
  let perLine = max(1, (w + gap) div (cw + gap))
  var brk = -1
  if groups and gap == 1 and n * (cw + gap) + 1 <= w: brk = g0
  var start = 0
  while start < n:
    let stop = min(n, start + perLine)
    var r = h
    while r > 0:
      dec r
      var x = 0
      for i in start ..< stop:
        let v = cores[i]
        if brk >= 0 and i == brk:
          p.put(x, 0x2502, stDim)
          inc x
        var lv = toIdx(round(zclamp(v, 0, 100) / 100 * float64(h * 8)))
        if v >= 1 and lv == 0: lv = 1
        let c = if lv > r * 8: min(8, lv - r * 8) else: 0
        if c > 0: p.rep(x, blocks[c], cw, pctColor(v))
        elif r == 0: p.rep(x, 0x2581, cw, stDim)
        x += cw
        if gap == 1 and i < stop - 1: inc x
      p.nl()
    # per-core percentage under each column (needs 2+ cells per core)
    if cw >= 2:
      var x = 0
      for i in start ..< stop:
        let v = cores[i]
        if brk >= 0 and i == brk:
          p.put(x, 0x2502, stDim)
          inc x
        let pct = toIdx(round(zclamp(v, 0, 100)))
        let t = if cw >= 4: $pct & "%" else: $min(pct, (if cw >= 3: 100 else: 99))
        let pad = max(0, cw - t.len)
        p.txt(x + pad, t, pctColor(v))
        x += cw
        if gap == 1 and i < stop - 1: inc x
      p.nl()
    start += perLine

proc rightWidth(w: int): int = clamp(w div 3, 6, 13)

proc zsl(a: openArray[float32], n: int): FSlice = fslice(a.toOpenArray(0, n - 1))

proc cpuPanel(app: App, p: var P, gh: int) =
  let d = app.dir
  section(p, app.cpuModel())
  let rw = rightWidth(p.w)
  let t = d.get("t.cpu")
  let temp = if t.has: zfmt(t, 0) & "°C" else: ""
  let cpu = if app.zoomed: lastZ(app.z.cpu.toOpenArray(0, app.z.n - 1)) else: d.get("cpu")
  barLine(p, "CPU", cpu, temp, rw, "", 4)
  if gh > 0:
    if app.zoomed: graph(p, zsl(app.z.cpu, app.z.n), gh, 100, stPlain, false)
    else: graph(p, addr app.hCpu, gh, 100, stPlain, false)
  var cores: seq[float64]
  while cores.len < 256:
    let name = "c." & $cores.len
    let v = d.get(name)
    if v.isNaN:
      if not d.has(name): break
      cores.add 0
      continue
    cores.add v
  let nc = cores.len
  if nc > 0:
    let ch = if gh == 0: 1 elif gh <= 4: 2 else: 3
    var groups = false
    var ne = 0
    # cores.e comes from the daemon: never more than the cores shown
    let e = app.info.num("cores.e")
    if e.has:
      ne = clampU(e, nc)
      groups = true
    if app.narrow: coreNumbers(p, cores, (if groups: ne else: -1))
    else: coreStrip(p, cores, ch, groups, ne)
    var top = 0
    var hot = 0
    for i, v in cores:
      if v > cores[top]: top = i
      if v >= 90: inc hot
    var detail = ""
    let ce = d.get("cpu.e")
    let cp = d.get("cpu.p")
    if ce.has and cp.has: detail = "E " & zfmt(ce, 0) & "%  P " & zfmt(cp, 0) & "%  ·  "
    let line = if hot > 0: detail & "max c" & $top & " " & zfmt(cores[top], 0) & "%  ·  " & $hot & " of " & $nc & " ≥90%"
               else: detail & "max c" & $top & " " & zfmt(cores[top], 0) & "%  ·  " & $nc & " cores"
    p.txt(0, line, stDim)
    p.nl()
  # RAM / swap (MiB series)
  let mt = d.get("mem.total")
  if mt.has:
    let mu = d.get("mem.used").orElse(0)
    let right = human(mu * 1048576, "") & "/" & human(mt * 1048576, "")
    if d.get("mem.app").has and mt > 0:
      ramStacked(p, d, mt, right, rw, app.info.getOr("os", "") == "linux")
    else:
      barLine(p, "RAM", (if mt > 0: 100 * mu / mt else: noVal), right, rw, "", 4)
    if gh > 0:
      let rh = max(1, gh div 2)
      if app.zoomed: graph(p, zsl(app.z.ram, app.z.n), rh, 100, stPlain, false)
      else: graph(p, addr app.hRam, rh, 100, stPlain, false)
  let stt = d.get("swap.total")
  if stt.has and stt > 0:
    let su = d.get("swap.used").orElse(0)
    let right = human(su * 1048576, "") & "/" & human(stt * 1048576, "")
    barLine(p, "SWAP", 100 * su / stt, right, rw, "", 4)
  let pm = d.get("psi.mem")
  if pm.has and pm >= 1:
    p.txt(0, "memory pressure " & zfmt(pm, 0) & "% stalled  io " & zfmt(d.get("psi.io").orElse(0), 0) & "%", fgc(cYellow))
    p.nl()

proc gpuPanel(app: App, p: var P, gh: int, g: GpuDesc, gi: int) =
  let d = app.dir
  let pre = g.prefix
  section(p, (if privacy >= 2: "GPU" else: g.name))
  let rw = rightWidth(p.w)
  let tkey = if g.kind == gkAmd: "t.agpu" else: pre & ".t"
  let t = d.get(tkey)
  let temp = if t.has: zfmt(t, 0) & "°C" else: ""
  let util = if app.zoomed: lastZ(app.z.gpu[gi].toOpenArray(0, app.z.n - 1)) else: d.get(pre & ".u")
  barLine(p, "GPU", util, temp, rw, "", 4)
  if gh > 0:
    if app.zoomed: graph(p, zsl(app.z.gpu[gi], app.z.n), gh, 100, stPlain, false)
    else: graph(p, addr app.hGpu[gi], gh, 100, stPlain, false)
  let mems = case g.kind
    of gkNvidia: @[("VRAM", "mem", "memt")]
    of gkAmd: @[("VRAM", "vram", "vramt"), ("SHRD", "gtt", "gttt")]
    of gkApple: @[("GMEM", "mem", "memt")]
  for m in mems:
    let used = d.get(pre & "." & m[1])
    if used.isNaN: continue
    let total = d.get(pre & "." & m[2])
    if total.isNaN: continue
    if total <= 0: continue
    let right = human(used * 1048576, "") & "/" & human(total * 1048576, "")
    barLine(p, m[0], 100 * used / total, right, rw, "", 4)
  if g.kind == gkNvidia:
    let sm = d.get(pre & ".sm")
    let thrv = d.get(pre & ".thr")
    if sm.has:
      # a negative remote g0.thr panics Zig's @intFromFloat
      let thr = if thrv.has: uint32(clampU(thrv, int(high(uint32)))) else: 0'u32
      let why = if (thr and 0x20) != 0 or (thr and 0x40) != 0: "  thermal throttle"
                elif (thr and 0x4) != 0: "  power cap" else: ""
      p.txt(0, zfmt(sm, 0) & " MHz" & why, (if why.len > 0: fgc(cYellow) else: stDim))
      p.nl()

proc powerPanel(app: App, p: var P, gh: int) =
  let pw = app.power(app.dir)
  section(p, "Power")
  var x = p.txt(0, "↯ ", fgc(cYellow))
  if pw.total.has:
    x += p.txt(x, wattsStr(pw.total), stBold)
    x += p.txt(x, " total · " & pw.label, stDim)
  else:
    x += p.txt(x, "total n/a", stDim)
  var extra = ""
  let b = app.dir.get("batt")
  if b.has:
    let ac = app.dir.get("ac").orElse(0)
    extra = "batt " & zfmt(b, 0) & "%" & (if ac > 0: " AC" else: "")
  if extra.len > 0 and x + 2 + ulen(extra) <= p.w: p.txt(p.w - ulen(extra), extra, stDim)
  p.nl()
  if gh > 0:
    if app.zoomed:
      let z = zsl(app.z.watts, app.z.n)
      graph(p, z, max(1, gh div 2), zmax(float64(zmaxOf(z, p.w)), 1), fgc(cYellow), true)
    elif app.hWatts.max(p.w) > 0:
      var limits = 0.0
      for pt in pw.parts: limits += pt.limit.orElse(0)
      graph(p, addr app.hWatts, max(1, gh div 2), zmax(zmax(float64(app.hWatts.max(p.w)), limits), 1), fgc(cYellow), true)
  var refw = pw.total.orElse(1)
  var lw = 4
  for pt in pw.parts:
    refw = zmax(refw, pt.w.orElse(0))
    lw = max(lw, pt.label.len)
  let rw = rightWidth(p.w)
  for pt in pw.parts:
    if pt.w.isNaN:
      barLine(p, pt.label, noVal, "", rw, "n/a", lw, true)
      continue
    let w = pt.w
    let right = if pt.limit.has: "of " & zfmt(pt.limit, 0) & "W"
                elif pw.total.has: zfmt(100 * w / refw, 0) & "% of total"
                else: ""
    barLine(p, pt.label, 100 * w / (if pt.limit.has: pt.limit else: refw), right, rw, wattsStr(w), lw, true)
  # cost line
  let price = app.info.num("price_per_kwh")
  if price.has:
    let cur = app.info.getOr("currency", "$")
    if app.zoomed:
      let line = modeName[ord(app.mode)] & " window: " & zfmt(app.z.kwh, 2) & " kWh = " & cur & zfmt(app.z.kwh * price, 2) &
                 " (" & cur & zfmt(price, 2) & "/kWh)"
      p.txt(0, (if line.len > 128: "" else: line), stDim)
      p.nl()
    elif pw.total.has:
      let t = pw.total
      let wallKnown = pw.label == "whole Mac"
      let base = app.info.num("baseline_watts").orElse(30)
      let eff = app.info.num("psu_efficiency").orElse(0.9)
      let pl = app.dir.get("p.wall")
      let wall = if pl.has: pl elif wallKnown: t else: (t + base) / eff
      let line = cur & zfmt(wall / 1000 * price, 3) & "/h · " & cur & zfmt(wall * 24 / 1000 * price, 2) & "/day at " &
                 (if pl.has or wallKnown: "" else: "≈") & zfmt(wall, 0) & "W" &
                 (if pl.has: " wall" elif wallKnown: "" else: " wall est.")
      p.txt(0, (if line.len > 128: "" else: line), stDim)
      p.nl()
  if pw.note.len > 0:
    p.txt(0, pw.note, stDim)
    p.nl()

proc diskPanel(app: App, p: var P): bool =
  ## Disks: rates and busy % per physical disk, then space per filesystem.
  let d = app.dir
  var any = false
  for name in d.names:
    if name.startsWith("d.") or name.startsWith("fs."):
      any = true
      break
  if not any: return false
  section(p, "Disk")
  let rw = rightWidth(p.w)
  var lw = 4
  for name in d.names:
    if name.startsWith("d.") and name.endsWith(".u"):
      lw = max(lw, min(max(0, name.len - 4), 10))  # Zig: name.len - 4 underflows on "d.u"
  var diskI = 0
  for name in d.names:
    if not name.startsWith("d.") or not name.endsWith(".u"): continue
    let dn = midName(name, 2, 2)
    let r = d.get("d." & dn & ".r").orElse(0)
    let w = d.get("d." & dn & ".w").orElse(0)
    let u = d.get(name)
    let right = "▼" & human(r * 1024, "") & " ▲" & human(w * 1024, "")
    inc diskI
    let shown = masked(2, "disk", diskI, dn)
    barLine(p, cutBytes(shown, min(shown.len, lw)), u, right, max(rw, ulen(right)), "", lw)
  var volI = 0
  for name in d.names:
    if not name.startsWith("fs.") or not name.endsWith(".size"): continue
    let lbl = midName(name, 3, 5)
    let size = d.get(name)
    if size.isNaN: continue
    let used = d.get("fs." & lbl & ".used")
    if used.isNaN: continue
    let right = human(used * 1048576, "") & "/" & human(size * 1048576, "")
    inc volI
    let vl = masked(2, "vol", volI, lbl)
    barLine(p, cutBytes(vl, min(vl.len, lw)), (if size > 0: 100 * used / size else: noVal), right,
            max(rw, ulen(right)), "", lw)
  true

proc netPanel(app: App, p: var P, gh: int) =
  section(p, "Network")
  let d = app.derive(app.dir)
  let half = p.w div 2
  var x = p.txt(0, "▼ ", fgc(cCyan))
  p.txt(x, human(d.rx.orElse(0), "/s"), stBold)
  x = half
  x += p.txt(x, "▲ ", fgc(cMagenta))
  p.txt(x, human(d.tx.orElse(0), "/s"), stBold)
  p.nl()
  let nh = if gh > 0: max(1, gh div 2) else: 1
  var top = 1.0
  if app.zoomed:
    let zr = zsl(app.z.rx, app.z.n)
    let zt = zsl(app.z.tx, app.z.n)
    top = zmax(1, zmax(float64(zmaxOf(zr, p.w)), float64(zmaxOf(zt, p.w))))
    graph(p, zr, nh, top, fgc(cCyan), true)
    graph(p, zt, nh, top, fgc(cMagenta), true)
  else:
    top = zmax(1, zmax(float64(app.hRx.max(p.w)), float64(app.hTx.max(p.w))))
    graph(p, addr app.hRx, nh, top, fgc(cCyan), true)
    graph(p, addr app.hTx, nh, top, fgc(cMagenta), true)
  var line = "peak " & human(top, "/s")
  var tsRx = noVal
  var tsTx = noVal
  for name in app.dir.names:
    if not name.startsWith("n.") or name.len < 6: continue
    if app.ifaceKind(name[2 ..< name.len - 3]) != "tailscale": continue
    if name.endsWith(".rx"): tsRx = tsRx.orElse(0) + app.dir.get(name).orElse(0) * 1024
    if name.endsWith(".tx"): tsTx = tsTx.orElse(0) + app.dir.get(name).orElse(0) * 1024
  if tsRx.has or tsTx.has:
    let l2 = line & "  ·  tailscale ▼" & human(tsRx.orElse(0), "/s") & " ▲" & human(tsTx.orElse(0), "/s")
    if l2.len <= 128: line = l2
  if app.zoomed:
    let l3 = line & "  ·  " & fmtLocal(app.z.start)[5 .. ^1] & " → " & fmtLocal(app.z.stop)[5 .. ^1] & " (" & app.z.tier & ")"
    if l3.len <= 160: line = l3
  p.txt(0, line, stDim)
  p.nl()

proc panel(app: App, k: int, p0: P, gh: int): int =
  ## Draw panel k (cpu, gpus, power, network, disk); -1 if absent.
  let gd = app.gpus()
  let ng = gd.len
  var p = p0
  if k == 0: cpuPanel(app, p, gh)
  elif k <= ng: gpuPanel(app, p, gh, gd[k - 1], k - 1)
  elif k == ng + 1: powerPanel(app, p, gh)
  elif k == ng + 2: netPanel(app, p, gh)
  elif k == ng + 3:
    if not diskPanel(app, p): return -1
  else: return -1
  p.lines

proc panels(app: App, p0: P, gh: int, heights: var array[16, int]): int =
  for i in 0 ..< 2 + maxGpus + 3:
    let h = app.panel(i, p0, gh)
    if h < 0: continue
    heights[result] = h
    inc result

proc header(app: App, d: Derived, w: int) =
  let s = app.scr
  let host = app.hostName()
  let clock = app.clockStr()
  let pw = if d.watts.has: "↯" & wattsStr(d.watts) else: ""
  let used = ulen(host) + clock.len + ulen(pw)
  let gap = if w > used: w - used else: 1
  var x = s.text(0, 0, host, stBold, w)
  let cl = app.cachedLabel()
  if cl.len > 0 and x + ulen(cl) + 2 < gap div 2 + x: x += s.text(x, 0, cl, stDim, w - x)
  x += gap div 2
  x += s.text(x, 0, pw, fgc(cYellow), w - min(x, w))
  x += gap - gap div 2
  discard s.text(x, 0, clock, stDim, w - min(x, w))

proc graphWidth*(cols: int): int =
  if cols < 84: min(cols, 72) else: (cols - 3) div 2

proc drawClassic*(app: App) =
  let s = app.scr
  block:
    let lm = app.loadingMsg()
    if lm.len > 0:
      # classic has no frames to keep: host line, message, footer
      discard s.text(0, 0, app.hostName(), stBold, s.w)
      discard s.text(max(0, s.w - ulen(lm)) div 2, s.h div 2, lm, stDim, s.w)
      app.footer(s.h - 1, s.w)
      return
  let cols = s.w
  let rows = s.h
  let ncol = if cols < 84: 1 else: 2
  let colw = if ncol == 1: min(cols, 72) else: (cols - 3) div 2
  app.narrow = ncol == 1
  var heights: array[16, int]
  let p0 = P(scr: s, x: 0, w: colw, y: 0, dry: true)
  let measure: Measure = proc (gh: int, outp: var array[16, int]): int = app.panels(p0, gh, outp)
  let key = LayoutKey(w: cols, h: rows, host: app.hostI, np: measure(0, heights), ng: app.gpus().len, style: 0)
  let np = app.layout.plan(key, rows, ncol, measure, heights)
  let gh = app.layout.gh
  let d = app.derive(app.dir)
  app.header(d, (if ncol == 1: colw else: cols))
  if ncol == 1:
    var y = 1
    for pi in 0 ..< np:
      discard app.panel(pi, P(scr: s, x: 0, w: colw, y: y, dry: false), gh)
      y += heights[pi]
    app.footer(y, colw)
  else:
    var yl = 1
    var yr = 1
    for pi in 0 ..< np:
      if app.layout.side[pi] == 0:
        discard app.panel(pi, P(scr: s, x: 0, w: colw, y: yl, dry: false), gh)
        yl += heights[pi]
      else:
        discard app.panel(pi, P(scr: s, x: colw + 3, w: colw, y: yr, dry: false), gh)
        yr += heights[pi]
    let bottom = max(yl, yr)
    for y in 1 ..< min(bottom, rows): s.put(colw + 1, y, 0x2502, stDim)
    app.footer(bottom, cols)

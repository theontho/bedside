## btop-style view of the TUI (`b` toggles it, `--style btop`, config
## `style = "btop"`): rounded boxes with titles in the border, a large braille
## CPU graph beside per-core rows, memory parts with their own graphs, disks
## with I/O sparklines and used bars, and a mirrored network graph.
##
## Layout depends on the terminal size only (never on content), so boxes do
## not move between frames: wide (CPU on top, mem | disks | net below),
## medium (CPU on top, mem over disks beside net) and narrow (stacked).

import std/[strutils, math, algorithm]
import sys, term, graph, btheme, tuiapp
from procs import keyNames, keyCpu, keyMem, keyDisk, keyNet, keyEnergy, Row
from sensors import Entry, groups, groupRank

type
  Rect* = object
    x*, y*, w*, h*: int

  Kind* = enum kWide, kMedium, kNarrow, kStrip, kTicker

  Plan* = object
    kind*: Kind
    cpu*, mem*, disks*, net*: Rect
    gpu*, power*: Rect   ## h = 0 when absent
    procs*, sensors*: Rect   ## h = 0 when absent or toggled off
    footerY*: int

  BoxOpts* = object
    ## Which boxes exist. `flip` is the `o` key: it turns the process and
    ## sensors boxes off where they are on by default (wide, narrow, strip)
    ## and on where they are off (medium, where they take net and disks).
    hasGpu*, hasPower*, procs*, sensors*, flip*: bool

proc fits*(w, h: int): bool =
  ## Smallest terminal the btop view draws on.
  w >= 16 and h >= 2

proc kindOf*(w, h: int): Kind =
  ## The kind of layout a size gets (the `o` key's meaning depends on it).
  if h < 6: return kTicker
  if h < 24 and w >= 48: return kStrip
  if w >= 150: return kWide
  if w >= 100: return kMedium
  if h < 12: return kStrip
  kNarrow

proc stripPlan(w, avail: int, hasPower: bool, o: BoxOpts): Plan =
  ## One row of boxes, full height: cpu, mem, disks, net, power, procs,
  ## sensors. Boxes join in priority order while their minimum widths fit;
  ## the spare width is shared by weight.
  const mins = [30, 22, 22, 22, 24, 44, 28]   # cpu mem disks net power procs sensors
  const weights = [60, 16, 12, 14, 14, 40, 18]
  const order = [0, 1, 3, 4, 2, 5, 6]
  let present = [true, true, true, true, hasPower, o.procs, o.sensors]
  var on: array[7, bool]
  var used = 0
  for i in order:
    if not present[i] or (i != 0 and used + mins[i] > w): continue
    on[i] = true
    used += min(mins[i], w)
  var wsum = 0
  for i in 0..6:
    if on[i]: wsum += weights[i]
  let spare = max(0, w - used)
  var ws: array[7, int]
  var left = spare
  for i in 0..6:
    if on[i]:
      let extra = spare * weights[i] div wsum
      ws[i] = min(mins[i], w) + extra
      left -= extra
  ws[0] += left
  var rects: array[7, Rect]
  var x = 0
  for i in 0..6:
    rects[i] = Rect(x: x, w: ws[i], h: (if on[i]: avail else: 0))
    x += ws[i]
  Plan(kind: kStrip, cpu: rects[0], mem: rects[1], disks: rects[2], net: rects[3], power: rects[4],
       procs: rects[5], sensors: rects[6], footerY: avail)

proc widePanels(w, avail: int, o: BoxOpts): Plan =
  ## Wide with the process and sensors boxes: cpu on top; on the left a row
  ## of mem | disks | net and a row of power | sensors; processes take the
  ## right 36% at full height.
  let ch = max(10, avail * 34 div 100)
  let rest = avail - ch
  let pw = if o.procs: w * 36 div 100 else: 0
  let lw = w - pw
  let row2 = o.hasPower or o.sensors
  let mh = if row2: rest * 48 div 100 else: rest
  let bh = rest - mh
  var p = Plan(kind: kWide, cpu: Rect(w: w, h: ch), footerY: avail)
  let mw = lw * 32 div 100
  let dw = lw * 32 div 100
  p.mem = Rect(y: ch, w: mw, h: mh)
  p.disks = Rect(x: mw, y: ch, w: dw, h: mh)
  p.net = Rect(x: mw + dw, y: ch, w: lw - mw - dw, h: mh)
  let by = ch + mh
  if o.hasPower and o.sensors:
    let ww = lw * 38 div 100
    p.power = Rect(y: by, w: ww, h: bh)
    p.sensors = Rect(x: ww, y: by, w: lw - ww, h: bh)
  elif o.hasPower:
    p.power = Rect(y: by, w: lw, h: bh)
  elif o.sensors:
    p.sensors = Rect(y: by, w: lw, h: bh)
  if o.procs: p.procs = Rect(x: lw, y: ch, w: pw, h: rest)
  p

proc planWith*(w, h: int, o: BoxOpts): Plan =
  ## Box placement from the terminal size and which boxes exist, never from
  ## their content.
  let hasGpu = o.hasGpu
  let hasPower = o.hasPower
  let panels = (o.procs or o.sensors) and not hasGpu
  if h < 6: return Plan(kind: kTicker, footerY: h)
  # short panes give the footer row to the boxes
  let avail = if h >= 12: h - 1 else: h
  if h < 24 and w >= 48: return stripPlan(w, avail, hasPower, (if panels and not o.flip: o else: BoxOpts()))
  if w >= 150 and panels and not o.flip: return widePanels(w, avail, o)
  let bottom = hasGpu or hasPower
  if w >= 100:
    let wide = w >= 150
    let ch = if bottom: max(10, avail * (if wide: 34 else: 32) div 100)
             else: clamp(avail * 45 div 100, 10, avail - 10)
    let rest = avail - ch
    let mh = if bottom: rest * 52 div 100 else: rest
    let bh = rest - mh
    var p = Plan(kind: (if wide: kWide else: kMedium), cpu: Rect(w: w, h: ch), footerY: avail)
    if wide:
      let mw = w * 27 div 100
      let dw = w * 30 div 100
      p.mem = Rect(y: ch, w: mw, h: mh)
      p.disks = Rect(x: mw, y: ch, w: dw, h: mh)
      p.net = Rect(x: mw + dw, y: ch, w: w - mw - dw, h: mh)
    else:
      let lw = w * 45 div 100
      let dh = mh div 2
      p.mem = Rect(y: ch, w: lw, h: mh - dh)
      p.disks = Rect(y: ch + mh - dh, w: lw, h: dh)
      p.net = Rect(x: lw, y: ch, w: w - lw, h: mh)
    let by = ch + mh
    if hasGpu and hasPower:
      let gw = w * 55 div 100
      p.gpu = Rect(y: by, w: gw, h: bh)
      p.power = Rect(x: gw, y: by, w: w - gw, h: bh)
    elif hasGpu:
      p.gpu = Rect(y: by, w: w, h: bh)
    elif hasPower:
      p.power = Rect(y: by, w: w, h: bh)
    # medium with `o`: processes in the net area, sensors in the disks one
    if not wide and panels and o.flip:
      if o.procs:
        p.procs = p.net
        p.net = Rect()
        if o.sensors:
          p.sensors = p.disks
          p.disks = Rect()
      else:
        p.sensors = p.net
        p.net = Rect()
    return p
  if h < 12: return stripPlan(w, avail, hasPower, (if panels and not o.flip: o else: BoxOpts()))
  # narrow: stacked; boxes join in priority order while their minimum
  # heights fit, then the rest is shared by weight
  const order = [0, 1, 3, 4, 5, 2, 6, 7]          # cpu mem net gpu power disks procs sensors
  const mins = [8, 4, 4, 5, 5, 5, 6, 5]            # cpu mem disks net gpu power procs sensors
  const weights = [30, 14, 12, 14, 15, 15, 24, 14]
  let onP = panels and not o.flip
  let present = [true, true, true, true, hasGpu, hasPower, onP and o.procs, onP and o.sensors]
  var on: array[8, bool]
  var used = 0
  for i in order:
    if not present[i] or used + mins[i] > avail: continue
    on[i] = true
    used += mins[i]
  var wsum = 0
  for i in 0..7:
    if on[i]: wsum += weights[i]
  var hs: array[8, int]
  var left = avail - used
  for i in 0..7:
    if on[i]:
      hs[i] = mins[i] + (avail - used) * weights[i] div wsum
      left -= hs[i] - mins[i]
  hs[0] += left
  var rects: array[8, Rect]
  var y = 0
  for i in 0..7:
    rects[i] = Rect(y: y, w: (if on[i]: w else: 0), h: hs[i])
    y += hs[i]
  Plan(kind: kNarrow, cpu: rects[0], mem: rects[1], disks: rects[2], net: rects[3], gpu: rects[4],
       power: rects[5], procs: rects[6], sensors: rects[7], footerY: avail)

proc plan*(w, h: int, hasGpu, hasPower: bool): Plan =
  planWith(w, h, BoxOpts(hasGpu: hasGpu, hasPower: hasPower))

const tallH = [14, 8, 7, 8, 9, 9, 14, 9]
  ## Heights a stacked box needs to be readable (cpu mem disks net gpu power
  ## procs sensors). A narrow window that cannot give every present box this
  ## much (a phone in portrait, a short split) gets a page this tall that
  ## scrolls, instead of dropping or squeezing boxes.

proc tallPlan*(w, avail: int, o: BoxOpts, p: var Plan): bool =
  ## The narrow plan as a page taller than `avail` rows; false when the
  ## boxes fit (the normal narrow plan is used).
  let panels = (o.procs or o.sensors) and not o.hasGpu and not o.flip
  let present = [true, true, true, true, o.hasGpu, o.hasPower, panels and o.procs, panels and o.sensors]
  var total = 0
  for i in 0..7:
    if present[i]: total += tallH[i]
  if total <= avail: return false
  var rects: array[8, Rect]
  var y = 0
  for i in 0..7:
    let hh = if present[i]: tallH[i] else: 0
    rects[i] = Rect(y: y, w: (if present[i]: w else: 0), h: hh)
    y += hh
  p = Plan(kind: kNarrow, cpu: rects[0], mem: rects[1], disks: rects[2], net: rects[3], gpu: rects[4],
           power: rects[5], procs: rects[6], sensors: rects[7], footerY: total)
  true

# ---------------------------------------------------------------- colours

proc T(): ptr Theme {.inline.} = addr btheme.cur
proc st(k: Ink): Style {.inline.} = Style(fg: k)
const plain = Style()
const bold = Style(bold: true)
proc titleSt(): Style = Style(fg: T().title, bold: true)
proc hiSt(): Style = Style(fg: T().hiFg, bold: true)
proc gtext(): Style = st(T().graphText)
proc divSt(): Style = st(T().divLine)
proc inactive(): Style = st(T().inactiveFg)
proc warnSt(): Style = st(T().available.e)
proc pctStyle(p: float64): Style =
  if p.isNaN: inactive() else: st(T().cpu.at(p / 100))
proc tempStyle(t: float64): Style = st(T().temp.at(t / 100))

proc avgInk(a, b: Ink): Ink =
  rgb(uint8((int(a.r8) + int(b.r8)) div 2), uint8((int(a.g8) + int(b.g8)) div 2), uint8((int(a.b8) + int(b.b8)) div 2))

proc pwrBoxInk(): Ink = avgInk(T().memBox, T().procBox)

proc paintTheme(s: Screen) =
  ## Fill default colours with the theme's: main_fg for text, main_bg for the
  ## background when theme_background is on.
  let fg = T().mainFg
  let bgk = T().mainBg
  let paintBg = btheme.opts.background
  for c in s.back.mitems:
    if c.st.fg.kind == ikDefault: c.st.fg = fg
    if paintBg and c.st.bg.kind == ikDefault: c.st.bg = bgk

# ---------------------------------------------------------------- sources

type
  SrcKind = enum skNone, skHist, skZoom
  Src* = object
    ## A graph source: the live ring, or zoom buckets resampled to the graph
    ## width so every graph spans the whole zoom window.
    case kind: SrcKind
    of skHist: h: ptr Hist
    of skZoom: z: FSlice
    of skNone: discard

  MaxSrc = object
    ## Max over several sources (a filesystem on several disks).
    srcs: array[8, Src]
    n: int

proc noneSrc(): Src = Src(kind: skNone)
proc zoomSrc*(z: FSlice): Src = Src(kind: skZoom, z: z)

proc at*(s: Src, n, i: int): float32 =
  case s.kind
  of skHist: s.h[].at(n, i)
  of skZoom:
    let z = s.z
    if z.len == 0 or n == 0: return NaN.float32
    let lo = i * z.len div n
    let hi = max(lo + 1, (i + 1) * z.len div n)
    var m = NaN.float32
    for k in lo ..< min(hi, z.len):
      let x = z[k]
      if not x.isNaN: m = (if m.isNaN: x else: float32(zmax(float64(x), float64(m))))
    m
  of skNone: NaN.float32

proc max(s: Src, n: int): float64 =
  var m = 0.0
  for i in 0 ..< n:
    let x = s.at(n, i)
    if not x.isNaN: m = zmax(m, float64(x))
  m

proc at(m: MaxSrc, n, i: int): float32 =
  result = NaN.float32
  for k in 0 ..< m.n:
    let x = m.srcs[k].at(n, i)
    if not x.isNaN: result = (if result.isNaN: x else: float32(zmax(float64(x), float64(result))))

proc zs(a: openArray[float32], n: int): FSlice = fslice(a.toOpenArray(0, n - 1))

proc pick(app: App, h: ptr Hist, z: FSlice): Src =
  if app.zoomed: Src(kind: skZoom, z: z) else: Src(kind: skHist, h: h)

proc track(app: App, name: string): Src =
  let i = app.tracks.find(name)
  if i < 0: return noneSrc()
  if app.zoomed: return Src(kind: skZoom, z: fslice(app.tracks.z[i]))
  Src(kind: skHist, h: addr app.tracks.hist[i])

# ---------------------------------------------------------------- region writer

type Reg = object
  ## Writes clipped to a rectangle; a write that starts outside it counts
  ## in Screen.clipped (layout tests require none).
  s*: Screen
  r*: Rect

proc put(g: Reg, x, y: int, ch: uint32, sty: Style) =
  if x >= g.r.w or y >= g.r.h:
    inc g.s.clipped
    return
  g.s.put(g.r.x + x, g.r.y + y, ch, sty)

proc text(g: Reg, x, y: int, str: string, sty: Style): int {.discardable.} =
  if str.len == 0: return 0
  if x >= g.r.w or y >= g.r.h:
    inc g.s.clipped
    return 0
  g.s.text(g.r.x + x, g.r.y + y, str, sty, g.r.w - x)

proc textR(g: Reg, e, y: int, str: string, sty: Style) =
  let n = ulen(str)
  if n > e: return
  g.text(e - n, y, str, sty)

proc sub(g: Reg, x, y, w, h: int): Reg =
  let cx = min(x, g.r.w)
  let cy = min(y, g.r.h)
  Reg(s: g.s, r: Rect(x: g.r.x + cx, y: g.r.y + cy, w: max(0, min(w, g.r.w - cx)), h: max(0, min(h, g.r.h - cy))))

proc graphAt[S](g: Reg, x, y, w, h: int, src: S, o: Opts) =
  if w <= 0 or h <= 0: return
  if x + w > g.r.w or y + h > g.r.h:
    inc g.s.clipped
    return
  graph.draw(g.s, g.r.x + x, g.r.y + y, w, h, src, o)

proc meterG(g: Reg, x, y, w: int, pct: float64, grad: Grad) =
  if w <= 0: return
  if x + w > g.r.w or y >= g.r.h:
    inc g.s.clipped
    return
  graph.meter(g.s, g.r.x + x, g.r.y + y, w, pct, meterOpts(grad = grad, empty = T().meterBg))

proc meterAt(g: Reg, x, y, w: int, pct: float64) = g.meterG(x, y, w, pct, T().cpu)

var bare = false
  ## Skinny terminals (under 40 columns): boxes keep only their top rule
  ## with its tags; no sides or bottom.
const bareBelow* = 40

proc frame(s: Screen, r: Rect, col: Ink) =
  let g = Reg(s: s, r: r)
  if r.w < 2 or r.h < 2: return
  if bare:
    for x in 0 ..< r.w: g.put(x, 0, 0x2500, st(col))
    return
  let b = st(col)
  let rd = btheme.opts.rounded
  g.put(0, 0, (if rd: 0x256D'u32 else: 0x250C'u32), b)
  g.put(r.w - 1, 0, (if rd: 0x256E'u32 else: 0x2510'u32), b)
  g.put(0, r.h - 1, (if rd: 0x2570'u32 else: 0x2514'u32), b)
  g.put(r.w - 1, r.h - 1, (if rd: 0x256F'u32 else: 0x2518'u32), b)
  for x in 1 ..< r.w - 1:
    g.put(x, 0, 0x2500, b)
    g.put(x, r.h - 1, 0x2500, b)
  for y in 1 ..< r.h - 1:
    g.put(0, y, 0x2502, b)
    g.put(r.w - 1, y, 0x2502, b)

type Seg = object
  t: string
  st: Style

proc seg(t: string, s: Style): Seg = Seg(t: t, st: s)

proc tagWidth(segs: openArray[Seg]): int =
  result = 2
  for sg in segs: result += ulen(sg.t)

proc tag(s: Screen, r: Rect, x, y: int, col: Ink, segs: openArray[Seg], bottom: bool): int {.discardable.} =
  ## "┐text┌" set into the top border (or "┘text└" into the bottom one).
  let w = tagWidth(segs)
  if x < 1 or x + w + 1 > r.w or w == 2: return 0
  let g = Reg(s: s, r: r)
  g.put(x, y, (if bottom: 0x2518'u32 else: 0x2510'u32), st(col))
  var cx = x + 1
  for sg in segs: cx += g.text(cx, y, sg.t, sg.st)
  g.put(cx, y, (if bottom: 0x2514'u32 else: 0x250C'u32), st(col))
  w

proc tagR(s: Screen, r: Rect, e, y: int, col: Ink, segs: openArray[Seg], bottom: bool): int {.discardable.} =
  let w = tagWidth(segs)
  if e < w + 1: return 0
  tag(s, r, e - w, y, col, segs, bottom)

proc box(s: Screen, r: Rect, col: Ink, num, title: string): Reg =
  ## btop's box: frame plus "─┐cpu┌─"; returns the inner region.
  let g = Reg(s: s, r: r)
  if r.w < 4 or r.h < 2: return g.sub(0, 0, 0, 0)
  frame(s, r, col)
  tag(s, r, 2, 0, col, [seg(num, hiSt()), seg(title, titleSt())], false)
  if bare: return g.sub(0, 1, r.w, r.h - 1)
  g.sub(1, 1, r.w - 2, r.h - 2)

proc borderText(s: Screen, r: Rect, x, y: int, str: string, sty: Style) =
  let n = ulen(str)
  if x < 1 or x + n + 1 > r.w: return
  Reg(s: s, r: r).text(x, y, str, sty)

# ---------------------------------------------------------------- formatting

proc rateStr*(bps: float64): string =
  ## Byte rate with binary units: "1.21 MiB/s".
  const units = ["B/s", "KiB/s", "MiB/s", "GiB/s"]
  var v = bps
  var i = 0
  while v >= 1024 and i < units.len - 1:
    v /= 1024
    inc i
  if i == 0: return zfmt(v, 0) & " " & units[0]
  if v < 10: return zfmt(v, 2) & " " & units[i]
  if v < 100: return zfmt(v, 1) & " " & units[i]
  zfmt(v, 0) & " " & units[i]

proc niceRate*(mx: float64): float64 =
  ## Graph scale for a byte rate: 1, 2 or 5 x 10^k of the unit shown.
  var unit = 1024.0
  while mx >= unit * 512 and unit < float64(1'i64 shl 40): unit *= 1024
  niceTop(zmax(mx, 1024) / unit) * unit

proc mbps*(bps: float64): string =
  let m = bps * 8 / 1e6
  if m < 10: return zfmt(m, 2) & " Mbps"
  if m < 1000: return zfmt(m, 1) & " Mbps"
  zfmt(m / 1000, 2) & " Gbps"

proc mib(v: float64): string = human(v * 1048576, "")

proc p2(v: int64): string = align($v, 2, '0')

proc uptimeStr*(secs: int64): string =
  if secs < 0: return ""
  let d = secs div 86400
  let h = (secs mod 86400) div 3600
  let m = (secs mod 3600) div 60
  if d > 0: return "up " & $d & "d " & p2(h) & ":" & p2(m)
  "up " & p2(h) & ":" & p2(m)

proc pctTxt(p: float64): string = (if p.isNaN: "" else: zfmt(p, 0) & "%")

# ---------------------------------------------------------------- pieces

proc meterLine(g: Reg, label: string, pct: float64, hist: Src, top: float64, right: string) =
  ## "LBL ■■■■■■ 31% ⣀⣤⣶ right": meter, % and an optional history.
  let w = g.r.w
  g.text(0, 0, label, bold)
  let lw = ulen(label) + 1
  let rw = ulen(right)
  let room = max(0, w - (lw + 5 + 1 + rw))
  let spark = if hist.kind != skNone and room >= 20: room div 3 else: 0
  let mw = max(0, room - (if spark > 0: spark + 1 else: 0))
  if mw > 0: g.meterG(lw, 0, mw, pct, T().used)
  g.textR(lw + mw + 5, 0, (if pct.has: zfmt(pct, 0) & "%" else: "n/a"), pctStyle(pct))
  if spark > 0:
    g.graphAt(lw + mw + 6, 0, spark, 1, hist, opts(top = top, color = cbValue, grad = T().used, baseline = T().inactiveFg))
  g.textR(w, 0, right, plain)

proc powerBox(app: App, r: Rect, pw: Power) =
  ## Total watts, battery, a braille history, per-part bars, the cost line
  ## (or the zoom window's kWh and cost) and any note.
  let s = app.scr
  let inr = box(s, r, pwrBoxInk(), "", "power")
  if inr.r.w < 12 or inr.r.h < 1: return
  let d = app.dir
  var x = inr.text(0, 0, "↯ ", warnSt())
  if pw.total.has:
    x += inr.text(x, 0, wattsStr(pw.total), bold)
    x += inr.text(x, 0, " total · " & pw.label, plain)
  else:
    x += inr.text(x, 0, "total n/a", plain)
  let b = d.get("batt")
  if b.has:
    let e = "batt " & zfmt(b, 0) & "%" & (if d.get("ac").orElse(0) > 0: " AC" else: "")
    if x + 2 + ulen(e) <= inr.r.w: inr.textR(inr.r.w, 0, e, plain)
  # bottom-up: note, cost, parts; the graph takes what is left
  let price = app.info.num("price_per_kwh")
  let hasCost = price.has and (app.zoomed or pw.total.has)
  let hasNote = pw.note.len > 0
  let tail = (if hasCost: 1 else: 0) + (if hasNote: 1 else: 0)
  let partsRows = min(pw.parts.len, max(0, inr.r.h - (1 + tail)))
  let gh = max(0, inr.r.h - (1 + partsRows + tail))
  var y = 1
  if gh > 0:
    let src = pick(app, addr app.hWatts, zs(app.z.watts, app.z.n))
    var limits = 0.0
    for pt in pw.parts: limits += pt.limit.orElse(0)
    let top = niceTop(zmax(zmax(src.max(2 * inr.r.w), limits), 1))
    inr.graphAt(0, y, inr.r.w, gh, src, opts(top = top, grad = T().cpu))
    if inr.r.w > 10: inr.text(0, y, wattsStr(top), plain)
    y += gh
  var refw = pw.total.orElse(1)
  var lw = 4
  for pt in pw.parts:
    refw = zmax(refw, pt.w.orElse(0))
    lw = max(lw, pt.label.len)
  for k in 0 ..< partsRows:
    let pt = pw.parts[k]
    let g = inr.sub(0, y, inr.r.w, 1)
    inc y
    g.text(0, 0, pt.label, bold)
    if pt.w.isNaN:
      g.textR(g.r.w, 0, "n/a", plain)
      continue
    let w = pt.w
    let share = if pt.limit.has: wattsStr(w) & " of " & zfmt(pt.limit, 0) & "W"
                elif pw.total.has: wattsStr(w) & " " & padR(zfmt(100 * w / refw, 0), 3) & "%"
                else: wattsStr(w)
    let rw = ulen(share)
    if g.r.w > lw + 1 + rw + 2:
      g.meterAt(lw + 1, 0, g.r.w - lw - 1 - rw - 1, 100 * w / (if pt.limit.has: pt.limit else: refw))
    g.textR(g.r.w, 0, share, plain)
  if hasCost and y < inr.r.h:
    let cur = app.info.getOr("currency", "$")
    var line: string
    if app.zoomed:
      line = modeName[ord(app.mode)] & " window: " & zfmt(app.z.kwh, 2) & " kWh = " & cur & zfmt(app.z.kwh * price, 2) &
             " (" & cur & zfmt(price, 2) & "/kWh)"
    else:
      let t = pw.total
      let wallKnown = pw.label == "whole Mac"
      let base = app.info.num("baseline_watts").orElse(30)
      let eff = app.info.num("psu_efficiency").orElse(0.9)
      let plug = d.get("p.wall")
      let wall = if plug.has: plug elif wallKnown: t else: (t + base) / eff
      line = cur & zfmt(wall / 1000 * price, 3) & "/h · " & cur & zfmt(wall * 24 / 1000 * price, 2) & "/day at " &
             (if plug.has or wallKnown: "" else: "≈") & zfmt(wall, 0) & "W" &
             (if plug.has: " wall" elif wallKnown: "" else: " wall est.")
    if line.len > 128: line = ""
    inr.text(0, y, line, plain)
    inc y
  if hasNote and y < inr.r.h: inr.text(0, y, pw.note, plain)

proc coreSummary(app: App, nc: int): string =
  ## "E 36% P 27% · max c2 57% · 3 of 12 ≥90%".
  if nc == 0: return ""
  let d = app.dir
  var top = 0
  var topv = -1.0
  var hot = 0
  for i in 0 ..< nc:
    let v = d.get("c." & $i).orElse(0)
    if v > topv:
      topv = v
      top = i
    if v >= 90: inc hot
  var ep = ""
  let e = d.get("cpu.e")
  let pp = d.get("cpu.p")
  if e.has and pp.has: ep = "E " & zfmt(e, 0) & "% P " & zfmt(pp, 0) & "% · "
  let hots = if hot > 0: " · " & $hot & " of " & $nc & " ≥90%" else: ""
  ep & "max c" & $top & " " & zfmt(topv, 0) & "%" & hots

proc countCores(app: App): int =
  while result < 512 and app.dir.has("c." & $result): inc result

proc cpuWatts(app: App): float64 =
  let d = app.dir
  result = d.get("p.pkg")
  if result.has: return
  result = d.get("p.apu.cpu")
  if result.has: return
  if d.get("p.sys").has or d.get("p.gpu").has: return d.get("p.cpu")
  result = noVal

type GpuRow = object
  label, prefix: string
  util, used, total, temp, watts: float64
  gi: int
  kind: GpuKind

proc gpuRows(app: App): seq[GpuRow] =
  let gd = app.gpus()
  let d = app.dir
  for gi, g in gd:
    let pre = g.prefix
    var row = GpuRow(label: (if gd.len > 1: "GPU" & $gi else: "GPU"), prefix: pre, gi: gi, kind: g.kind)
    row.util = d.get(pre & ".u")
    case g.kind
    of gkNvidia:
      row.used = d.get(pre & ".mem")
      row.total = d.get(pre & ".memt")
      row.temp = d.get(pre & ".t")
      row.watts = d.get(pre & ".pw")
    of gkAmd:
      row.used = d.get(pre & ".vram")
      row.total = d.get(pre & ".vramt")
      row.temp = d.get("t.agpu")
      if row.temp.isNaN: row.temp = d.get(pre & ".t")
      row.watts = d.get("p.apu.gfx")
      if row.watts.isNaN: row.watts = d.get(pre & ".pw")
    of gkApple:
      row.used = d.get(pre & ".mem")
      row.total = d.get(pre & ".memt")
      row.temp = d.get(pre & ".t")
      row.watts = d.get("p.gpu")
    result.add row

proc hasDetail(app: App, row: GpuRow): bool =
  let d = app.dir
  let pre = row.prefix
  case row.kind
  of gkNvidia: d.has(pre & ".sm") or d.has(pre & ".pl")
  of gkAmd: d.has(pre & ".gttt") or d.has(pre & ".pl")
  of gkApple: d.has(pre & ".pl")

proc gpuDetail(app: App, g: Reg, row: GpuRow): bool =
  ## SM clock and throttle reason, power against its limit, shared memory.
  let d = app.dir
  let pre = row.prefix
  var parts: seq[string]
  var warn = false
  if row.kind == gkNvidia:
    let clk = d.get(pre & ".sm")
    if clk.has:
      let thrv = d.get(pre & ".thr")
      let thr = if thrv.has: uint32(clampU(thrv, int(high(uint32)))) else: 0'u32
      let why = if (thr and 0x20) != 0 or (thr and 0x40) != 0: " · thermal throttle"
                elif (thr and 0x4) != 0: " · power cap" else: ""
      if why.len > 0: warn = true
      parts.add zfmt(clk, 0) & " MHz" & why
  if row.watts.has:
    let l = d.get(pre & ".pl")
    if l.has and l > 0:
      parts.add wattsStr(row.watts) & " of " & zfmt(l, 0) & "W (" & zfmt(100 * row.watts / l, 0) & "%)"
  if row.kind == gkAmd:
    let u = d.get(pre & ".gtt")
    let t = d.get(pre & ".gttt")
    if u.has and t.has and t > 0: parts.add "shared " & mib(u) & "/" & mib(t)
  if parts.len == 0: return false
  var x = 4
  for i, t in parts:
    let sep = if i > 0: 3 else: 0
    if x + sep + ulen(t) > g.r.w: break
    if i > 0: x += g.text(x, 0, " · ", gtext())
    x += g.text(x, 0, t, (if warn and i == 0: warnSt() else: gtext()))
  true

proc cpuGraph(app: App, g: Reg, ng: int) =
  ## Total CPU upward; the lower half shows the GPU total downward on GPU
  ## hosts, or the CPU again inverted, or nothing with cpu_single_graph.
  let w = g.r.w
  let h = g.r.h
  if w == 0 or h == 0: return
  let cpuSrc = pick(app, addr app.hCpu, zs(app.z.cpu, app.z.n))
  let grad = T().cpu
  proc uptime() =
    if not btheme.opts.uptime: return
    let boot = app.info.num("boot")
    if boot.isNaN: return
    let now = if app.lastT > 0: app.lastT else: nowS()
    # Zig: now - satI64(boot) overflows (panics) for a boot of -1e300
    let u = " " & uptimeStr(satSub(now, satI64(boot)))
    if h >= 3 and w > ulen(u) + 2: g.text(0, h - 1, u, gtext())
  if btheme.opts.singleGraph or h < 4:
    g.graphAt(0, 0, w, h, cpuSrc, opts(grad = grad))
    uptime()
    return
  var ms = MaxSrc()
  let gn = min(ng, app.gpus().len)
  for gi in 0 ..< gn:
    if ms.n == ms.srcs.len: continue
    ms.srcs[ms.n] = pick(app, addr app.hGpu[gi], zs(app.z.gpu[gi], app.z.n))
    inc ms.n
  if ms.n > 0:
    let up = (h - 1) div 2
    let dn = h - 1 - up
    g.graphAt(0, 0, w, up, cpuSrc, opts(grad = grad))
    for x in 0 ..< w: g.put(x, up, 0x2500, divSt())
    const lbl = "total ▲▼ gpu-totals"
    let lx = max(0, w - ulen(lbl)) div 2
    if w > ulen(lbl) + 2: g.text(lx, up, lbl, gtext())
    g.graphAt(0, up + 1, w, dn, ms, opts(grad = grad, dir = (if btheme.opts.invertLower: dDown else: dUp)))
    uptime()
    return
  let up = (h + 1) div 2
  g.graphAt(0, 0, w, up, cpuSrc, opts(grad = grad))
  g.graphAt(0, up, w, h - up, cpuSrc, opts(grad = grad, dir = (if btheme.opts.invertLower: dDown else: dUp)))
  uptime()

proc cpuLine(app: App, g: Reg) =
  ## "CPU ■■■■■■  45% ⣀⣤⣶⣿ 65°C 80W".
  let d = app.dir
  let w = g.r.w
  let cpu = d.get("cpu")
  let temp = d.get("t.cpu")
  let ttxt = if temp.has: zfmt(temp, 0) & "°C" else: ""
  let cw = cpuWatts(app)
  let watts = if cw.has: wattsStr(cw) else: ""
  var right = 5
  if ttxt.len > 0: right += 1 + ulen(ttxt)
  if watts.len > 0: right += 1 + ulen(watts)
  let spark = if temp.has and w >= 4 + right + 16: 5 else: 0
  let mw = max(0, w - (4 + right + (if spark > 0: spark + 1 else: 0)))
  g.text(0, 0, "CPU", bold)
  if mw > 0: g.meterAt(4, 0, mw, cpu)
  var x = 4 + mw
  g.textR(x + 5, 0, pctTxt(cpu), pctStyle(cpu))
  x += 5
  if spark > 0:
    g.graphAt(x + 1, 0, spark, 1, track(app, "t.cpu"), opts(grad = T().temp, color = cbValue, baseline = T().inactiveFg))
    x += spark + 1
  if ttxt.len > 0:
    x += 1
    x += g.text(x, 0, ttxt, tempStyle(temp))
  if watts.len > 0 and x + 1 + ulen(watts) <= w: g.text(x + 1, 0, watts, plain)

proc coreEntry(app: App, g: Reg, i, lw, gw: int, tempOn: bool) =
  ## "C0  ⣀⣀⣀⣀⣀⣀⣦⣤  52% ⣀⣀⣀⣤  56°C"
  g.text(0, 0, "C" & $i, bold)
  var x = lw + 1
  let name = "c." & $i
  if gw > 0:
    g.graphAt(x, 0, gw, 1, track(app, name), opts(grad = T().cpu, color = cbValue, baseline = T().inactiveFg))
    x += gw
  let v = app.dir.get(name)
  g.textR(x + 5, 0, pctTxt(v), pctStyle(v))
  x += 5
  if tempOn:
    let tname = "t.c." & $i
    if x + 6 <= g.r.w:
      g.graphAt(x + 1, 0, 5, 1, track(app, tname), opts(grad = T().temp, color = cbValue, baseline = T().inactiveFg))
    x += 6
    let t = app.dir.get(tname)
    if t.has: g.textR(min(g.r.w, x + 6), 0, zfmt(t, 0) & "°C", tempStyle(t))

proc coresE(app: App, nc: int): int =
  ## cores.e clamped to the cores shown (-1 when absent).
  let e = app.info.num("cores.e")
  if e.isNaN: -1 else: clampU(e, nc)

proc coreNumberRows(app: App, nc, w: int): int =
  var rows = 1
  var x = 0
  let brk = coresE(app, nc)
  for i in 0 ..< nc:
    let v = app.dir.get("c." & $i).orElse(0)
    let ln = if v >= 99.5: 3 elif v >= 9.5: 2 else: 1
    let need = (if x > 0: 1 else: 0) + (if brk >= 0 and brk == i and i > 0: 2 else: 0) + ln
    if x > 0 and x + need > w:
      inc rows
      x = 0
    x += need
  if nc == 0: 0 else: rows

proc coreNumbers(app: App, g: Reg, nc: int): int =
  if nc == 0: return 0
  var x = 0
  var y = 0
  let brk = coresE(app, nc)
  for i in 0 ..< nc:
    let v = app.dir.get("c." & $i)
    let t = zfmt(zclamp(v.orElse(0), 0, 100), 0)
    let sep = brk >= 0 and brk == i and i > 0
    let need = (if x > 0: 1 else: 0) + (if sep: 2 else: 0) + t.len
    if x > 0 and x + need > g.r.w:
      inc y
      x = 0
    if y >= g.r.h: return y
    if x > 0: inc x
    if sep:
      g.put(x, y, 0x2502, plain)
      x += 2
    x += g.text(x, y, t, pctStyle(v))
  y + 1

proc gpuLine(app: App, g: Reg, row: GpuRow) =
  ## "GPU ■■■ 10% ⣀⣀⣿⣿ 26G/32G ⣀⣀⣤⣤ 57°C 0.06W"; fields go from the right.
  let w = g.r.w
  let mem = if row.used.has and row.total.has: mib(row.used) & "/" & mib(row.total) else: ""
  let temp = if row.temp.has: zfmt(row.temp, 0) & "°C" else: ""
  let watts = if row.watts.has: wattsStr(row.watts) else: ""
  let lw = max(4, ulen(row.label) + 1)
  var lens = [6, ulen(mem), 6, ulen(temp), ulen(watts)]
  if mem.len == 0: lens[1] = 0
  if row.temp.isNaN: lens[2] = 0
  var right = 5
  for l in lens:
    if l > 0: right += 1 + l
  var k = lens.len
  while k > 0 and lw + 8 + right > w:
    dec k
    if lens[k] > 0: right -= 1 + lens[k]
    lens[k] = 0
  let mw = max(0, w - (lw + right))
  g.text(0, 0, row.label, bold)
  if mw > 0: g.meterAt(lw, 0, mw, row.util)
  var x = lw + mw
  g.textR(x + 5, 0, pctTxt(row.util), pctStyle(row.util))
  x += 5
  if lens[0] > 0:
    g.graphAt(x + 1, 0, 5, 1, pick(app, addr app.hGpu[row.gi], zs(app.z.gpu[row.gi], app.z.n)),
              opts(grad = T().cpu, color = cbValue, baseline = T().inactiveFg))
    x += 6
  if lens[1] > 0:
    inc x
    x += g.text(x, 0, mem, plain)
  if lens[2] > 0:
    g.graphAt(x + 1, 0, 5, 1, track(app, row.prefix & ".t"), opts(grad = T().temp, color = cbValue, baseline = T().inactiveFg))
    x += 6
  if lens[3] > 0:
    inc x
    x += g.text(x, 0, temp, tempStyle(row.temp))
  if lens[4] > 0:
    inc x
    x += g.text(x, 0, watts, plain)

proc loadLine(app: App, g: Reg, right: bool) =
  ## "Load avg: 9.32 9.42 9.36".
  let d = app.dir
  let l1 = d.get("load1")
  if l1.isNaN: return
  let l5 = d.get("load5")
  let t = if l5.has: zfmt(l1, 2) & " " & zfmt(l5, 2) & " " & zfmt(d.get("load15").orElse(0), 2) else: zfmt(l1, 2)
  let nc = app.info.num("cores").orElse(1)
  let x0 = if right: max(0, g.r.w - (10 + ulen(t))) else: 0
  let x = x0 + g.text(x0, 0, "Load avg: ", plain)
  g.text(x, 0, t, pctStyle(100 * l1 / zmax(nc, 1)))

proc cpuBox(app: App, r: Rect, narrow: bool) =
  let s = app.scr
  let d = app.dir
  let col = T().cpuBox
  let inr = box(s, r, col, "", "cpu")
  if inr.r.w == 0 or inr.r.h == 0: return
  # top border: host (and cache age), clock, then from the right the
  # interval/zoom control, battery and total power
  block:
    const hx = 9
    let cl = app.cachedLabel()
    let host = app.hostName()
    let hostW = tagWidth([seg(host, plain), seg(cl, plain)])
    var x = hx + min(hostW, 6)
    let zl = if app.zoomed: "zoom " & modeName[ord(app.mode)] else: $app.intervalS & "s"
    var e = r.w - 1
    e = max(0, e - tagR(s, r, e, 0, col, [seg(zl, titleSt())], false))
    if btheme.opts.battery:
      let b = d.get("batt")
      if b.has:
        let charging = d.get("ac").orElse(0) > 0
        let sym = if b >= 99.5 and charging: "■" elif charging: "▲" else: "▼"
        let bt = "BAT" & sym & " " & zfmt(b, 0) & "% "
        let bshort = bt[0 ..< bt.len - 1]
        let mw = 10
        let full = tagWidth([seg(bt, plain)]) + mw
        let short = tagWidth([seg(bshort, plain)])
        if e > x + full + 1:
          let bx = e - full
          tag(s, r, bx, 0, col, [seg(bt, titleSt())], false)
          # the meter sits inside the tag, before its closing corner
          let g = Reg(s: s, r: r)
          let mx = bx + 1 + ulen(bt)
          g.put(mx + mw, 0, 0x250C, st(col))
          graph.meter(s, r.x + mx, r.y, mw, b, meterOpts(grad = T().cpu, empty = T().meterBg, reverse = true))
          e = bx
        elif e > x + short + 1:
          e = max(0, e - tagR(s, r, e, 0, col, [seg(bshort, titleSt())], false))
        else:
          let tiny = sym & zfmt(b, 0) & "%"
          if e > x + ulen(tiny) + 3: e = max(0, e - tagR(s, r, e, 0, col, [seg(tiny, titleSt())], false))
    let ptot = app.power(app.dir).total
    if ptot.has:
      let t = "↯" & wattsStr(ptot)
      # power does not squeeze the host name (only the battery may)
      if e > hx + hostW + ulen(t) + 3: e = max(0, e - tagR(s, r, e, 0, col, [seg(t, warnSt())], false))
    block:
      let room = max(0, e - (hx + 1))
      x = hx
      if hostW <= room:
        x += tag(s, r, hx, 0, col, [seg(host, titleSt()), seg(cl, gtext())], false)
      elif room >= 5:
        x += tag(s, r, hx, 0, col, [seg(ucut(host, room - 2), titleSt())], false)
    let clock = app.clockStr()
    let cw = ulen(clock) + 2
    let cx = max(0, r.w - cw) div 2
    if cx > x + 1 and cx + cw + 1 < e: tag(s, r, cx, 0, col, [seg(clock, titleSt())], false)
  if app.zoomed:
    let zl = fmtLocal(app.z.start)[5 .. ^1] & " → " & fmtLocal(app.z.stop)[5 .. ^1] & " (" & app.z.tier & ")"
    if not bare: tag(s, r, 2, r.h - 1, col, [seg(zl, warnSt())], true)
  let nc = countCores(app)
  let gr = gpuRows(app)
  let ng = gr.len
  let hasLoad = d.has("load1")

  if narrow:
    # graph on top, then the CPU line, compact per-core numbers, GPUs, load
    let w = inr.r.w
    let numRows = coreNumberRows(app, nc, w)
    var nd = 0
    for g in gr:
      if hasDetail(app, g): inc nd
    let ndet = if nd > 0 and inr.r.h >= 1 + numRows + ng + nd + (if hasLoad: 1 else: 0) + 4: 1 else: 0
    var lines = 1 + numRows + ng + ndet * nd + (if hasLoad: 1 else: 0)
    let summaryOn = nc > 0 and inr.r.h >= lines + 4
    if summaryOn: inc lines
    let gh = if inr.r.h > lines + 1: inr.r.h - lines else: 1
    cpuGraph(app, inr.sub(0, 0, w, gh), ng)
    var y = gh
    if y < inr.r.h:
      cpuLine(app, inr.sub(0, y, w, 1))
      inc y
    if y < inr.r.h: y += coreNumbers(app, inr.sub(0, y, w, inr.r.h - y), nc)
    if summaryOn and y < inr.r.h:
      inr.text(0, y, coreSummary(app, nc), gtext())
      inc y
    for g in gr:
      if y >= inr.r.h: break
      gpuLine(app, inr.sub(0, y, w, 1), g)
      inc y
      if ndet == 1 and y < inr.r.h and gpuDetail(app, inr.sub(0, y, w, 1), g): inc y
    if hasLoad and y < inr.r.h: loadLine(app, inr.sub(0, y, w, 1), false)
    return

  # inner info box on the right, sized to its content and centred
  let lw = max(3, ulen("C" & $max(0, nc - 1)))
  let baseRows = 1 + ng + (if hasLoad: 1 else: 0)
  var ndetRows = 0
  for g in gr:
    if hasDetail(app, g): inc ndetRows
  let det = if ndetRows > 0 and inr.r.h >= 2 + baseRows + ndetRows + (nc + 1) div 2: 1 else: 0
  let fixedRows = baseRows + det * ndetRows
  let availRows = max(0, inr.r.h - (2 + fixedRows))
  var cols = if nc >= 4: 2 else: 1
  while availRows > 0 and cols * availRows < nc: inc cols
  let coreRows = if nc == 0: 0 else: min(availRows, (nc + cols - 1) div cols)
  # per-core temperatures only where the host reports them
  let tempOn = btheme.opts.coretemp and d.has("t.c.0")
  let maxPanel = inr.r.w * 48 div 100
  let tempW = if tempOn: 1 + 5 + 6 else: 0
  var gw = if tempOn: 10 else: 16
  var ew = 0
  var panelW = 0
  while true:
    ew = lw + 1 + gw + 5 + tempW
    panelW = cols * ew + (cols - 1) + 2
    if panelW <= maxPanel or gw == 0: break
    dec gw
  panelW = min(maxPanel, max(panelW, 44))
  ew = max(0, panelW - 2 - (cols - 1)) div cols
  gw = max(0, ew - (lw + 1 + 5 + tempW))
  let panelH = min(inr.r.h, 2 + coreRows + fixedRows)
  let graphW = max(0, inr.r.w - panelW)
  cpuGraph(app, inr.sub(0, 0, graphW, inr.r.h), ng)
  let pr = Rect(x: inr.r.x + graphW, y: inr.r.y + (inr.r.h - panelH) div 2, w: panelW, h: panelH)
  frame(s, pr, T().divLine)
  let pin = Reg(s: s, r: pr).sub(1, 1, max(0, pr.w - 2), max(0, pr.h - 2))
  block:
    let model = app.cpuModel()
    var freq = ""
    if btheme.opts.cpuFreq:
      let m = d.get("cpu.mhz")
      if m.has: freq = (if m >= 1000: zfmt(m / 1000, 1) & " GHz" else: zfmt(m, 0) & " MHz")
    let fw = if freq.len > 0: ulen(freq) + 3 else: 0
    tag(s, pr, 2, 0, T().divLine, [seg(ucut(model, max(0, pr.w - (fw + 6))), titleSt())], false)
    if freq.len > 0: tagR(s, pr, pr.w - 1, 0, T().divLine, [seg(freq, titleSt())], false)
    let sm = coreSummary(app, nc)
    if sm.len > 0 and pr.h > 2: tag(s, pr, 2, pr.h - 1, T().divLine, [seg(sm, gtext())], true)
  if pin.r.w == 0 or pin.r.h == 0: return
  var y = 0
  cpuLine(app, pin.sub(0, y, pin.r.w, 1))
  inc y
  if coreRows > 0:
    for i in 0 ..< nc:
      let c = i div coreRows
      let row = i mod coreRows
      if c >= cols or y + row >= pin.r.h: continue
      let x0 = c * (ew + 1)
      if c > 0: pin.put(x0 - 1, y + row, 0x2502, divSt())
      coreEntry(app, pin.sub(x0, y + row, ew, 1), i, lw, gw, tempOn)
    y += coreRows
  if hasLoad and y < pin.r.h:
    loadLine(app, pin.sub(0, y, pin.r.w, 1), true)
    inc y
  for g in gr:
    if y >= pin.r.h: break
    gpuLine(app, pin.sub(0, y, pin.r.w, 1), g)
    inc y
    if det == 1 and y < pin.r.h and gpuDetail(app, pin.sub(0, y, pin.r.w, 1), g): inc y

# ---------------------------------------------------------------- memory

proc memInks(): array[4, Ink] =
  ## app = used, wired = available, comp = used/cached blend, cache = cached.
  let t = T()
  [t.used.e, t.available.e, avgInk(t.used.e, t.cached.e), t.cached.m]

const
  memNamesMac = ["app", "wired", "comp", "cache"]
  memNamesLinux = ["used", "kernel", "zram", "cache"]

proc stackedGraph(g: Reg, srcs: openArray[Src], inks: openArray[Ink], top: float64) =
  ## Braille stacked area chart: each sample stacks srcs from the bottom; a
  ## cell takes the colour of the segment covering most of its dots.
  let w = g.r.w
  let h = g.r.h
  if w == 0 or h == 0 or not (top > 0): return
  let n = 2 * w
  let dots = h * 4
  let ns = srcs.len
  var cum: array[2, array[5, int]]
  for cx in 0 ..< w:
    for sb in 0..1:
      var acc = 0.0
      cum[sb][0] = 0
      for k in 0 ..< ns:
        let x = srcs[k].at(n, 2 * cx + sb)
        acc += (if x.isNaN: 0.0 else: float64(x))
        cum[sb][k + 1] = toIdx(round(zclamp(acc / top, 0, 1) * float64(dots)))
    for row in 0 ..< h:
      let base = (h - 1 - row) * 4
      let fl = min(4, max(0, cum[0][ns] - base))
      let fr = min(4, max(0, cum[1][ns] - base))
      var cs = Style()
      if fl == 0 and fr == 0:
        g.put(cx, row, 32, cs)
        continue
      var best = 0
      var bestN = 0
      for k in 0 ..< ns:
        var cnt = 0
        for sb in 0..1:
          let lo = max(cum[sb][k], base)
          let hi = min(cum[sb][k + 1], base + 4)
          cnt += max(0, hi - lo)
        if cnt > bestN:
          bestN = cnt
          best = k
      cs.fg = inks[best]
      g.put(cx, row, cell(fl, fr, dUp), cs)

proc memGrad(series: string): Grad =
  if series.endsWith(".avail"): T().available
  elif series.endsWith(".cache"): T().cached
  elif series.endsWith(".free"): T().free
  else: T().used

proc memSplit(app: App, inr: Reg, total: float64) =
  ## mem_graphs = "split": one labelled history per kind.
  let d = app.dir
  let mac = app.info.getOr("os", "") == "macos"
  let items: seq[(string, string)] = if mac:
      @[("App", "mem.app"), ("Wired", "mem.wired"), ("Compressed", "mem.comp"), ("Cached", "mem.cache"), ("Free", "mem.free")]
    else:
      @[("Used", "mem.app"), ("Kernel", "mem.wired"), ("Zram", "zram.mem"), ("Cached", "mem.cache"),
        ("Free", "mem.free"), ("Available", "mem.avail")]
  inr.text(0, 0, "Total:", bold)
  inr.textR(inr.r.w, 0, mib(total), bold)
  let rows = inr.r.h - 1
  let k = items.len
  let per = rows div k
  for i, it in items:
    let (lab, ser) = it
    let v = d.get(ser)
    let pct = if v.has: 100 * v / zmax(total, 1) else: noVal
    let val = if v.has: mib(v) else: "-"
    let ptxt = pctTxt(pct)
    let src = track(app, ser)
    if per >= 2:
      let y = 1 + i * per
      let x = inr.text(0, y, lab & ":", plain)
      inr.textR(max(x + 5, 16), y, ptxt, pctStyle(pct))
      inr.textR(inr.r.w, y, val, plain)
      inr.graphAt(0, y + 1, inr.r.w, per - 1, src, opts(top = total, grad = memGrad(ser)))
    else:
      let y = 1 + i
      if y >= inr.r.h: break
      let lw = if inr.r.w >= 30: 12 else: 6
      inr.text(0, y, ucut(lab, lw - 1) & ":", plain)
      inr.textR(lw + 4, y, ptxt, pctStyle(pct))
      let vw = ulen(val)
      let gx = lw + 5
      if inr.r.w > gx + vw + 2:
        inr.graphAt(gx, y, inr.r.w - gx - vw - 1, 1, src, opts(top = total, color = cbValue, grad = memGrad(ser)))
      inr.textR(inr.r.w, y, val, plain)

proc memBox(app: App, r: Rect) =
  let s = app.scr
  let d = app.dir
  let inr = box(s, r, T().memBox, "", "mem")
  if inr.r.w < 8 or inr.r.h == 0: return
  let pm = d.get("psi.mem")
  if pm.has and pm >= 1:
    if not bare:
      borderText(s, r, 2, r.h - 1, " memory pressure " & zfmt(pm, 0) & "% stalled · io " &
                 zfmt(d.get("psi.io").orElse(0), 0) & "% ", warnSt())
  let total = d.get("mem.total")
  if total.isNaN:
    inr.text(0, 0, "no memory data", plain)
    return
  if app.memSplit:
    memSplit(app, inr, total)
    return
  let inks = memInks()
  let compName = if d.has("mem.comp"): "mem.comp" elif d.has("zram.mem"): "zram.mem" else: ""
  var v = [d.get("mem.app").orElse(0), d.get("mem.wired").orElse(0),
           (if compName.len > 0: d.get(compName).orElse(0) else: 0.0), 0.0]
  let free = d.get("mem.free").orElse(0)
  let rest = zmax(0, total - v[0] - v[1] - v[2] - free)
  v[3] = zmin(d.get("mem.cache").orElse(rest), rest)
  let used = v[0] + v[1] + v[2]
  let pct = 100 * used / zmax(total, 1)
  # narrow boxes: used only, so the meter keeps at least 6 cells
  let full = mib(used) & "/" & mib(total)
  let right = if inr.r.w >= 4 + 6 + 5 + ulen(full) + 1: full else: mib(used)
  inr.text(0, 0, "RAM", bold)
  let bw = max(0, inr.r.w - (4 + 5 + ulen(right) + 1))
  if bw > 0:
    var acc = 0.0
    var drawn = 0
    for k in 0..3:
      if k == 2 and compName.len == 0: continue
      acc += v[k]
      let upto = toIdx(round(zclamp(acc / total, 0, 1) * float64(bw)))
      while drawn < upto:
        inr.put(4 + drawn, 0, 0x25A0, Style(fg: inks[k]))
        inc drawn
    while drawn < bw:
      inr.put(4 + drawn, 0, 0x25A0, Style(fg: T().meterBg))
      inc drawn
  inr.textR(4 + bw + 5, 0, zfmt(pct, 0) & "%", pctStyle(pct))
  inr.textR(inr.r.w, 0, right, plain)
  if inr.r.h < 2: return
  # legend, wrapped onto a second row when the box is narrow
  var x = 0
  var ly = 1
  let linux = app.info.getOr("os", "") == "linux"
  let names = if linux: memNamesLinux else: memNamesMac
  let avail = d.get("mem.avail")
  for k in 0..5:
    if k == 2 and compName.len == 0: continue
    if k == 5 and (not linux or avail.isNaN): continue
    let t = if k < 4: names[k] & " " & mib(v[k]) elif k == 4: "free " & mib(free) else: "avail " & mib(avail)
    let tst = if k < 4: plain else: st(T().free.m)
    let need = ulen(t) + (if k < 4: 1 else: 0)
    if x > 0 and x + need > inr.r.w:
      if ly + 1 >= max(0, inr.r.h - 1): break
      inc ly
      x = 0
    if k < 4: x += inr.text(x, ly, "■", Style(fg: inks[k]))
    x += inr.text(x, ly, t, tst) + 1
  if inr.r.h < ly + 2: return
  # the rest: the same stack over time, as a braille area chart
  let srcs = [track(app, "mem.app"), track(app, "mem.wired"),
              (if compName.len > 0: track(app, compName) else: noneSrc()), track(app, "mem.cache")]
  stackedGraph(inr.sub(0, ly + 1, inr.r.w, inr.r.h - ly - 1), srcs, inks, total)

# ---------------------------------------------------------------- disks

type
  DKind = enum dkFs, dkSwap, dkBare
  DiskEnt = object
    label: string
    kind: DKind
    size, used: float64
    ms: MaxSrc
    hasIo: bool
    rd, wr: float64
    util: float64

proc rows(e: DiskEnt, m: int): int =
  ## Rows in layout mode m (4: name, IO, Used, Free; 3: no Free; 2: name
  ## with rates, Used; 1: one line).
  case e.kind
  of dkFs: m
  of dkSwap: (if m == 4: 3 elif m >= 2: 2 else: 1)
  of dkBare: (if m >= 2: 2 else: 1)

proc ioLine(g: Reg, x0: int, e: DiskEnt, rates: bool) =
  ## " IO% ⣀⣀⣤⣶" (and with rates: "▼1M ▲2M 12%" at the end).
  let w = g.r.w
  let tail = if rates: "▼" & human(e.rd * 1024, "") & " ▲" & human(e.wr * 1024, "") & " " &
                       (if e.util.has: padR(zfmt(e.util, 0), 3) & "%" else: "")
             else: ""
  let tx = max(0, w - ulen(tail))
  if tail.len > 0 and tx > x0 + 1: g.textR(w, 0, tail, plain)
  g.text(x0 + 1, 0, "IO%", plain)
  let gx = x0 + 5
  let gend = if tail.len > 0: max(0, tx - 1) else: max(0, w - 1)
  if gend > gx + 2: g.graphAt(gx, 0, gend - gx, 1, e.ms, opts(grad = T().cpu, color = cbValue, baseline = T().inactiveFg))

proc diskEntry(g: Reg, e: DiskEnt, mode: int) =
  let w = g.r.w
  let lw = min(max(ulen(e.label), 4), 12)
  let pct = if e.size > 0: 100 * e.used / e.size else: noVal
  if mode == 1:
    # name ■■■■ 45% 420G/1.9T   (or: name IO ⣀⣤ ▼1M ▲2M 12%)
    g.text(0, 0, ucut(e.label, lw), titleSt())
    if e.kind == dkBare:
      ioLine(g, lw + 1, e, true)
      return
    let tail = mib(e.used) & "/" & mib(e.size)
    let mx = lw + 1
    let room = max(0, w - (mx + 5 + ulen(tail) + 1))
    if room > 0: g.meterG(mx, 0, room, pct, T().used)
    g.textR(mx + room + 5, 0, pctTxt(pct), pctStyle(pct))
    g.textR(w, 0, tail, plain)
    return
  # header: "name ───── ▼1.2M ▲300K ── 1.81T"
  g.text(0, 0, ucut(e.label, lw), titleSt())
  let sizeS = if e.kind == dkBare: "" else: mib(e.size)
  var x = min(e.label.len, lw)
  let e2 = max(0, w - (ulen(sizeS) + 1))
  let rates = if e.hasIo and btheme.opts.ioStat: " ▼" & human(e.rd * 1024, "") & " ▲" & human(e.wr * 1024, "") & " " else: ""
  let rx = max(0, e2 - ulen(rates))
  while x < max(0, w - ulen(sizeS)):
    g.put(x, 0, 0x2500, divSt())
    inc x
  if rates.len > 0 and rx > lw + 2: g.text(rx, 0, rates, plain)
  if sizeS.len > 0: g.textR(w, 0, sizeS, plain)
  var y = 1
  if mode >= 3 or e.kind == dkBare:
    if e.hasIo and y < g.r.h:
      ioLine(g.sub(0, y, w, 1), 0, e, false)
      inc y
  if e.kind == dkBare: return
  let rowsLeft = max(0, g.r.h - y)
  let fields = [("Used:", e.used, T().used), ("Free:", zmax(0, e.size - e.used), T().free)]
  for k in 0 ..< min(rowsLeft, 2):
    let (l, v, grad) = fields[k]
    let fp = if e.size > 0: 100 * v / e.size else: noVal
    let vs = mib(v)
    g.text(1, y, l, plain)
    g.textR(11, y, pctTxt(fp), pctStyle(fp))
    const mx = 12
    if w > mx + ulen(vs) + 2: g.meterG(mx, y, w - mx - ulen(vs) - 1, fp, grad)
    g.textR(w, y, vs, plain)
    inc y

proc devList(app: App, label, dflt: string): seq[string] =
  var f: bool
  let v = app.info.get("fs." & label & ".dev", f)
  (if f: v else: dflt).split(',')

proc diskBox(app: App, r: Rect) =
  let s = app.scr
  let d = app.dir
  let inr = box(s, r, T().memBox, "", "disks")
  if inr.r.w < 12 or inr.r.h == 0: return
  const cap = 24
  var ents: seq[DiskEnt]
  # the only disk, when filesystems do not name theirs (macOS)
  var onlyDisk = ""
  var ndisk = 0
  for name in d.names:
    if name.startsWith("d.") and name.endsWith(".u"):
      inc ndisk
      onlyDisk = midName(name, 2, 2)
  let haveOnly = ndisk == 1
  if not haveOnly: onlyDisk = ""
  for name in d.names:
    if ents.len + 2 >= cap: break
    if not name.startsWith("fs.") or not name.endsWith(".size"): continue
    let label = midName(name, 3, 5)
    var e = DiskEnt(label: label, kind: dkFs, util: noVal)
    e.size = d.get(name).orElse(0)
    e.used = d.get("fs." & label & ".used").orElse(0)
    for dev in devList(app, label, onlyDisk):
      if dev.len == 0: continue
      let src = track(app, "d." & dev & ".u")
      if src.kind == skNone: continue
      if e.ms.n < e.ms.srcs.len:
        e.ms.srcs[e.ms.n] = src
        inc e.ms.n
      e.hasIo = true
      e.rd += d.get("d." & dev & ".r").orElse(0)
      e.wr += d.get("d." & dev & ".w").orElse(0)
    ents.add e
  let swapTotal = d.get("swap.total").orElse(0)
  if btheme.opts.swapDisk and swapTotal > 0:
    ents.add DiskEnt(label: "swap", kind: dkSwap, size: swapTotal, used: d.get("swap.used").orElse(0), util: noVal)
  # disks under no listed filesystem get an I/O entry (as classic shows)
  if not haveOnly:
    for name in d.names:
      if ents.len == cap: break
      if not name.startsWith("d.") or not name.endsWith(".u"): continue
      let dev = midName(name, 2, 2)
      var claimed = false
      for e in ents:
        if e.kind != dkFs: continue
        for x in devList(app, e.label, ""):
          if x == dev: claimed = true
      if claimed: continue
      var e = DiskEnt(label: dev, kind: dkBare, hasIo: true)
      e.ms.srcs[0] = track(app, name)
      e.ms.n = 1
      e.rd = d.get("d." & dev & ".r").orElse(0)
      e.wr = d.get("d." & dev & ".w").orElse(0)
      e.util = d.get(name)
      ents.add e
  if ents.len == 0:
    inr.text(0, 0, "no filesystems", plain)
    return
  # the most detailed mode that fits every entry
  var mode = 4
  while mode > 1:
    var need = 0
    for e in ents: need += e.rows(mode)
    if need <= inr.r.h: break
    dec mode
  var y = 0
  for ei, e in ents:
    if y >= inr.r.h: break
    let g = inr.sub(0, y, inr.r.w, e.rows(mode))
    y += e.rows(mode)
    var ec = e
    if e.kind != dkSwap: ec.label = masked(2, "disk", ei + 1, e.label)
    diskEntry(g, ec, mode)

# ---------------------------------------------------------------- network

proc netInfo(g: Reg, y, rows: int, arrow: string, col: Ink, now, top, total: float64, zoomed: bool) =
  if rows == 0 or y >= g.r.h: return
  g.text(0, y, arrow, st(col))
  g.text(2, y, rateStr(now) & " (" & mbps(now) & ")", plain)
  if rows > 1 and y + 1 < g.r.h:
    g.text(0, y + 1, arrow, st(col))
    g.text(2, y + 1, (if zoomed: "Peak:" else: "Top:"), plain)
    g.textR(g.r.w, y + 1, rateStr(top), plain)
  if rows > 2 and y + 2 < g.r.h and total.has:
    g.text(0, y + 2, arrow, st(col))
    g.text(2, y + 2, "Total:", plain)
    g.textR(g.r.w, y + 2, mib(total), plain)

proc netBox(app: App, r: Rect) =
  let s = app.scr
  let d = app.dir
  let col = T().netBox
  let inr = box(s, r, col, "", "net")
  if inr.r.w < 10 or inr.r.h < 2: return
  # physical interfaces: the busiest names the box, totals are summed
  var best = ""
  var bestTot = -1.0
  var rxTot = noVal
  var txTot = noVal
  for name in d.names:
    if not name.startsWith("n.") or not name.endsWith(".rxtot"): continue
    let ifn = midName(name, 2, 6)
    let kind = app.ifaceKind(ifn)
    if kind != "ether" and kind != "wifi": continue
    let rt = d.get(name).orElse(0)
    let tt = d.get("n." & ifn & ".txtot").orElse(0)
    rxTot = rxTot.orElse(0) + rt
    txTot = txTot.orElse(0) + tt
    if rt + tt > bestTot:
      bestTot = rt + tt
      best = ifn
  if best.len == 0:
    # no totals yet (older daemon): first physical interface with a rate
    for name in d.names:
      if name.startsWith("n.") and name.endsWith(".rx"):
        let ifn = midName(name, 2, 3)
        let kind = app.ifaceKind(ifn)
        if kind == "ether" or kind == "wifi":
          best = ifn
          break
  # title: "┐192.168.1.5┌" after the name; right: "┐sync┌┐en0┌"
  block:
    var x = 2 + tagWidth([seg("net", plain)])
    let ip = if best.len > 0 and privacy == 0 and best.len + 5 <= 64: app.info.getOr("addr." & best, "") else: ""
    x += tag(s, r, x, 0, col, [seg(ip, titleSt())], false)
    var e = r.w - 1
    if privacy < 2: e = max(0, e - tagR(s, r, e, 0, col, [seg(best, titleSt())], false))
    let syncSt = if app.netSync: titleSt() else: inactive()
    if e > x + 8: tagR(s, r, e, 0, col, [seg("s", hiSt()), seg("ync", syncSt)], false)
  block:
    var tsRx = noVal
    var tsTx = noVal
    for name in d.names:
      if not name.startsWith("n.") or name.len < 6: continue
      let isRx = name.endsWith(".rx")
      if not isRx and not name.endsWith(".tx"): continue
      if app.ifaceKind(name[2 ..< name.len - 3]) != "tailscale": continue
      let v = d.get(name).orElse(0) * 1024
      if isRx: tsRx = tsRx.orElse(0) + v else: tsTx = tsTx.orElse(0) + v
    if tsRx.has or tsTx.has:
      let t = vpnLabel() & " ▼" & rateStr(tsRx.orElse(0)) & " ▲" & rateStr(tsTx.orElse(0))
      if not bare: tagR(s, r, r.w - 1, r.h - 1, col, [seg(t, gtext())], true)
  let der = app.derive(app.dir)
  let zoomed = app.zoomed
  let rxSrc = pick(app, addr app.hRx, zs(app.z.rx, app.z.n))
  let txSrc = pick(app, addr app.hTx, zs(app.z.tx, app.z.n))
  # rates box on the right when there is room, else two lines below
  const ibW = 27
  let side = inr.r.w >= ibW + 20 and inr.r.h >= 6
  let infoRows = if side: 0 else: min(2, max(0, inr.r.h - 2))
  let gw = if side: inr.r.w - ibW else: inr.r.w
  let ghTotal = inr.r.h - infoRows
  let upH = (ghTotal + 1) div 2
  let dnH = ghTotal - upH
  let n = 2 * gw
  let rxMax = rxSrc.max(n)
  let txMax = txSrc.max(n)
  var rtop = niceRate(rxMax)
  var ttop = niceRate(txMax)
  if app.netSync:
    rtop = zmax(rtop, ttop)
    ttop = rtop
  inr.graphAt(0, 0, gw, upH, rxSrc, opts(top = rtop, dir = dUp, grad = T().download))
  inr.graphAt(0, upH, gw, dnH, txSrc, opts(top = ttop, dir = dDown, grad = T().upload))
  if gw > 8:
    inr.text(0, 0, human(rtop, ""), gtext())
    if dnH > 0: inr.text(0, ghTotal - 1, human(ttop, ""), gtext())
  let rx = der.rx.orElse(0)
  let tx = der.tx.orElse(0)
  if side:
    let per = if inr.r.h >= 10: 3 elif inr.r.h >= 8: 2 else: 1
    let gap = if inr.r.h >= 2 * per + 3: 1 else: 0
    let bh = 2 * per + gap + 2
    let br = Rect(x: inr.r.x + gw, y: inr.r.y + max(0, inr.r.h - bh) div 2, w: ibW, h: min(bh, inr.r.h))
    frame(s, br, T().divLine)
    tag(s, br, 2, 0, T().divLine, [seg("download", titleSt())], false)
    tag(s, br, 2, br.h - 1, T().divLine, [seg("upload", titleSt())], true)
    let g = Reg(s: s, r: br).sub(1, 1, br.w - 2, max(0, br.h - 2))
    netInfo(g, 0, per, "▼", T().download.e, rx, rxMax, rxTot, zoomed)
    netInfo(g, per + gap, per, "▲", T().upload.e, tx, txMax, txTot, zoomed)
  elif infoRows > 0:
    let y0 = ghTotal
    inr.text(0, y0, "▼ " & rateStr(rx) & "  ▲ " & rateStr(tx), plain)
    if infoRows > 1:
      let t2 = if rxTot.has: "Total ▼ " & mib(rxTot) & " ▲ " & mib(txTot.orElse(0))
               else: "Top ▼ " & rateStr(rxMax) & " ▲ " & rateStr(txMax)
      inr.text(0, y0 + 1, t2, plain)

# ---------------------------------------------------------------- frame

# ---------------------------------------------------------------- process and sensors boxes

proc rateTxt(v: float64): string =
  ## A byte rate for a column headed "/s": "1.2M", "0".
  if v.isNaN: return "-"
  if v < 0.5: return "0"
  human(v, "")

proc argsTail*(name, args: string): string =
  ## The command line without what the name already says: arguments after
  ## argv[0] when argv[0] is the program itself, else argv[0]'s base name
  ## and the arguments.
  # a path with spaces ("/Applications/Brave Browser.app/…/Brave Browser")
  if args.len > 0 and args[0] == '/' and name.len > 0:
    var pos = 0
    while true:
      let at = args.find(name, pos)
      if at < 0: break
      let e = at + name.len
      if at > 0 and args[at - 1] == '/' and (e == args.len or args[e] == ' '):
        if ' ' notin args[0 ..< at] or ".app/" in args[0 ..< at]:
          return args[e .. ^1].strip(trailing = false, chars = {' '})
      pos = at + 1
  let spi = args.find(' ')
  let sp = if spi < 0: args.len else: spi
  let argv0 = args[0 ..< sp]
  let sl = argv0.rfind('/')
  if sl < 0: return args
  let base = argv0[sl + 1 .. ^1]
  let rest = args[sp .. ^1].strip(trailing = false, chars = {' '})
  # macOS truncates p_comm to 16 bytes
  if base == name or (name.len >= 15 and base.startsWith(name)): return rest
  args[argv0.len - base.len .. ^1]

type Col = enum colPid, colName, colUser, colCpu, colMem, colDisk, colNet, colEnergy

proc isSortCol(c: Col, k: int): bool =
  case k
  of keyCpu: c == colCpu
  of keyMem: c == colMem
  of keyDisk: c == colDisk
  of keyNet: c == colNet
  of keyEnergy: c == colEnergy
  else: false

proc procName(inr: Reg, x, y, w: int, row: Row, i: int) =
  ## Program name, then (privacy off, room left) its command line dimmed.
  ## Privacy 1 hides command lines and users, 2 also program names.
  if w < 2: return
  let name = if privacy >= 2: "process " & $(i + 1) elif row.name.len > 0: row.name else: "?"
  let nw = min(ulen(name), w - 1)
  inr.text(x, y, ucut(name, nw), plain)
  if privacy > 0 or row.args.len == 0: return
  let room = max(0, w - (nw + 2))
  if room < 6: return
  let tail = argsTail(row.name, row.args)
  if tail.len > 0: inr.text(x + nw + 1, y, ucut(tail, room), inactive())

proc procBox*(app: App, r: Rect) =
  ## The process box: a header row and one row per process, sorted by the
  ## chosen key; the sort keys the host offers are tags in the top border,
  ## the scroll position in the bottom one.
  let s = app.scr
  app.pv.wantProcs = true
  # the wheel over the box scrolls the list
  app.procsOnScreen = app.hits.add(r.x, r.y, r.w, r.h, procsAct())
  let col = T().procBox
  let inr = box(s, r, col, "", "proc")
  # sort keys, right-aligned in the top border: "c cpu" with the hotkey lit;
  # narrower: "c▼ m d"; narrower still: only the active key. The title
  # ("proc", 8 columns with its corner) is never overwritten.
  block:
    var fullW, shortW = 0
    for i in 0 ..< sortKeys.len:
      if not hasKey(app.info, i): continue
      fullW += 2 + 2 + keyNames[i].len + (if app.pv.key == i: 1 else: 0)
      shortW += 2 + 1 + (if app.pv.key == i: 1 else: 0)
    const titleW = 9
    let mode = if fullW + titleW <= r.w: 2 elif shortW + titleW <= r.w: 1 else: 0
    var e = max(0, r.w - 1)
    var i = sortKeys.len
    while i > 0:
      dec i
      if not hasKey(app.info, i): continue
      let active = app.pv.key == i
      if mode == 0 and not active: continue
      let segs = [seg($sortKeys[i], hiSt()),
                  seg((if mode == 2: " " & keyNames[i] & (if active: "▼" else: "") elif active: "▼" else: ""),
                      (if active: titleSt() else: inactive()))]
      if e < titleW + tagWidth(segs): break
      let w = tagR(s, r, e, 0, col, segs, false)
      if w == 0: break
      # a click on the tag sorts as its key does
      app.hits.add(r.x + e - w, r.y, w, 1, keyAct(sortKeys[i]))
      e -= w
  if inr.r.w < 14 or inr.r.h < 2: return
  if not app.pv.haveProcs:
    var m = app.loadingMsg()
    if m.len == 0: m = "loading…"
    inr.text(max(0, inr.r.w - ulen(m)) div 2, inr.r.h div 2, ucut(m, inr.r.w), plain)
    return
  let W = inr.r.w
  let H = inr.r.h
  app.pv.visible = H - 1
  if app.pv.scroll > app.pv.maxScroll(): app.pv.scroll = app.pv.maxScroll()
  let hdr = app.pv.hdr
  # command lines come only over the Unix socket (proc_args = "local")
  var anyArgs, netData = false
  for row in app.pv.rows:
    if row.args.len > 0: anyArgs = true
    if not row.rx.isNaN or not row.tx.isNaN: netData = true
  # columns (what is dropped first when narrow: see dropOrder)
  let want = [(colPid, 8, true), (colUser, 9, privacy == 0 and W >= 66), (colCpu, 6, true), (colMem, 7, true),
              (colDisk, 8, hdr.keys[keyDisk]), (colNet, 8, hdr.keys[keyNet] and (netData or app.pv.key == keyNet)),
              (colEnergy, 7, hdr.keys[keyEnergy])]
  var on: array[7, bool]
  for i, x in want: on[i] = x[2]
  const nameMin = 14
  const dropOrder = [colUser, colNet, colDisk, colEnergy, colPid, colMem]
  while true:
    var used = 0
    for i, x in want:
      if on[i]: used += x[1]
    if used + nameMin <= W: break
    var dropped = false
    for dc in dropOrder:
      for i, x in want:
        if x[0] == dc and on[i] and not isSortCol(dc, app.pv.key):
          on[i] = false
          dropped = true
          break
      if dropped: break
    if not dropped: break
  var fixed = 0
  for i, x in want:
    if on[i]: fixed += x[1]
  let nameW = max(0, W - fixed)
  # header row, laid out as the rows are: without the pid column the name
  # comes first
  block:
    var x = 0
    let hs = titleSt()
    let prog = if privacy == 0 and anyArgs and nameW >= 18: "Program  Command" else: "Program"
    if not on[0]:
      inr.text(0, 0, prog, hs)
      x = nameW
    for i, c in want:
      if not on[i]: continue
      if c[0] == colPid:
        inr.textR(x + c[1] - 1, 0, "Pid", hs)
        x += c[1]
        inr.text(x, 0, prog, hs)
        x += nameW
        continue
      let label = case c[0]
        of colUser: "User"
        of colCpu: "Cpu%"
        of colMem: "Mem"
        of colDisk: "Disk/s"
        of colNet: "Net/s"
        of colEnergy: (if hdr.energyEst: "W est" else: "Watts")
        else: ""
      if c[0] == colUser: inr.text(x, 0, label, hs)
      else: inr.textR(x + c[1], 0, label, (if isSortCol(c[0], app.pv.key): hiSt() else: hs))
      x += c[1]
  # rows
  var y = 1
  var ri = app.pv.scroll
  while y < H and ri < app.pv.rows.len:
    let row = app.pv.rows[ri]
    var x = 0
    if not on[0]:
      procName(inr, 0, y, nameW, row, ri)
      x = nameW
    for i, c in want:
      if not on[i]: continue
      case c[0]
      of colPid:
        inr.textR(x + c[1] - 1, y, $row.pid, gtext())
        x += c[1]
        procName(inr, x, y, nameW, row, ri)
        x += nameW
        continue
      of colUser: inr.text(x, y, ucut(row.user, c[1] - 1), inactive())
      of colCpu:
        inr.textR(x + c[1], y, (if row.cpu.isNaN: "-" elif row.cpu >= 100: zfmt(row.cpu, 0) else: zfmt(row.cpu, 1)),
                  pctStyle(if row.cpu.isNaN: NaN else: min(row.cpu, 100.0)))
      of colMem: inr.textR(x + c[1], y, (if row.mem.isNaN: "-" else: human(row.mem, "")), plain)
      of colDisk:
        inr.textR(x + c[1], y, (if row.rd.isNaN and row.wr.isNaN: "-"
                                else: rateTxt((if row.rd.isNaN: 0.0 else: row.rd) + (if row.wr.isNaN: 0.0 else: row.wr))), plain)
      of colNet:
        inr.textR(x + c[1], y, (if row.rx.isNaN and row.tx.isNaN: "-"
                                else: rateTxt((if row.rx.isNaN: 0.0 else: row.rx) + (if row.tx.isNaN: 0.0 else: row.tx))), plain)
      of colEnergy:
        inr.textR(x + c[1], y, (if row.watts.isNaN: "-" elif row.watts >= 10: zfmt(row.watts, 1) else: zfmt(row.watts, 2)), plain)
      else: discard
      x += c[1]
    inc y
    inc ri
  if app.pv.rows.len == 0: inr.text(0, 1, "no readable processes", inactive())
  # bottom border: position and what was not readable
  if not bare and r.h >= 3:
    let nrows = app.pv.rows.len
    let total = max(max(0, hdr.procs - hdr.unreadable), nrows)
    let first = min(app.pv.scroll + 1, nrows)
    let last = min(app.pv.scroll + H - 1, nrows)
    let scrollable = total > H - 1
    let pos = if scrollable: "↑↓ " & $first & "-" & $last & "/" & $total else: $total & " processes"
    let w1 = tag(s, r, 2, r.h - 1, col, [seg(pos, gtext())], true)
    if hdr.unreadable > 0:
      let t = $hdr.unreadable & " other users' not readable"
      if 2 + w1 + ulen(t) + 6 <= r.w: tagR(s, r, max(0, r.w - 1), r.h - 1, col, [seg(t, inactive())], true)

proc unitText(e: Entry): string =
  let v = e.value
  if v.isNaN: return (if e.text.len > 0: e.text else: "-")
  case e.unit
  of "C": zfmt(v, 0) & "°C"
  of "rpm": zfmt(v, 0) & "rpm"
  of "V": zfmt(v, 2) & "V"
  of "A": zfmt(v, 2) & "A"
  of "W": (if abs(v) < 10: zfmt(v, 2) & "W" else: zfmt(v, 1) & "W")
  of "%": zfmt(v, 0) & "%"
  of "min":
    let m = uint64(clampInt(max(v, 0.0), high(int)))
    $(m div 60) & "h" & align($(m mod 60), 2, '0') & "m"
  of "mAh": zfmt(v, 0) & "mAh"
  of "Wh": zfmt(v, 1) & "Wh"
  else: zfmt(v, 0)

proc valueStyle(e: Entry): Style =
  let v = e.value
  if v.isNaN: return inactive()
  if e.unit == "C": return tempStyle(v)
  if not e.max.isNaN and e.max > 0: return pctStyle(100 * v / e.max)
  plain

type GroupSpan = object
  name: string
  first, n, shown: int
  max: float64   ## NaN: none
  temps: bool

proc sensorsBox*(app: App, r: Rect) =
  ## The sensors box: groups (cpu, gpu, soc, memory, drives, battery, fans,
  ## board, power, other, voltage, current) flowing down columns. When not
  ## every reading fits, each group shows its hottest (largest) readings and
  ## how many more it has.
  let s = app.scr
  app.pv.wantSensors = true
  let col = T().cpuBox
  let inr = box(s, r, col, "", "sensors")
  if inr.r.w < 12 or inr.r.h < 1: return
  if not app.pv.haveSensors:
    var m = app.loadingMsg()
    if m.len == 0: m = "loading…"
    inr.text(max(0, inr.r.w - ulen(m)) div 2, inr.r.h div 2, ucut(m, inr.r.w), plain)
    return
  let ents = app.pv.ents
  if ents.len == 0:
    inr.text(0, 0, "no sensors readable on this host", inactive())
    return
  let n = ents.len
  var idx = newSeq[int](n)
  for i in 0 ..< n: idx[i] = i
  idx.sort(proc (a, b: int): int =
    let ga = groupRank(ents[a].group)
    let gb = groupRank(ents[b].group)
    if ga != gb: return cmp(ga, gb)
    if ga == groups.len:
      let o = cmp(ents[a].group, ents[b].group)
      if o != 0: return o
    cmp(a, b))
  var spans: seq[GroupSpan]
  for i, e in idx:
    let g = ents[e].group
    if spans.len == 0 or spans[^1].name != g:
      if spans.len == 32: break
      spans.add GroupSpan(name: g, first: i, max: NaN)
    inc spans[^1].n
    let v = ents[e].value
    if not v.isNaN and ents[e].unit == "C":
      spans[^1].temps = true
      spans[^1].max = if spans[^1].max.isNaN: v else: max(spans[^1].max, v)
  let ns = spans.len
  const cwMin = 24
  let ncols = max(1, min(inr.r.w div cwMin, 6))
  let cw = inr.r.w div ncols
  let budget = ncols * inr.r.h
  # too little room for a header and a reading per group: one summary line
  # per group (its hottest or largest reading)
  if budget < 2 * ns:
    for gi, sp in spans:
      let cx = gi div inr.r.h
      if cx >= ncols: break
      let g = inr.sub(cx * cw, 0, cw - 1, inr.r.h)
      let y = gi mod inr.r.h
      var best = -1
      for e in idx[sp.first ..< sp.first + sp.n]:
        let v = ents[e].value
        if v.isNaN: continue
        if sp.temps and ents[e].unit != "C": continue
        if best < 0 or v > ents[best].value: best = e
      g.text(0, y, sp.name, titleSt())
      let cnt = " " & $sp.n
      if ulen(sp.name) + ulen(cnt) + 10 <= g.r.w: g.text(ulen(sp.name), y, cnt, inactive())
      if best >= 0: g.textR(g.r.w, y, unitText(ents[best]), valueStyle(ents[best]))
    return
  # one header line per group, then entries round-robin across groups
  var left = max(0, budget - ns)
  var progress = true
  while left > 0 and progress:
    progress = false
    for sp in spans.mitems:
      if left == 0: break
      if sp.shown < sp.n:
        inc sp.shown
        dec left
        progress = true
  # a group whose header alone would end a column moves to the next one
  var cx, cy = 0
  for sp in spans:
    if cx >= ncols: break
    if cy + 1 >= inr.r.h and sp.shown > 0 and cy > 0:
      inc cx
      cy = 0
      if cx >= ncols: break
    let g = inr.sub(cx * cw, 0, cw - 1, inr.r.h)
    # header: name, and "+N" / max temperature when entries are hidden
    g.text(0, cy, sp.name, titleSt())
    if sp.shown < sp.n:
      let more = if sp.temps and not sp.max.isNaN: "+" & $(sp.n - sp.shown) & " max " & zfmt(sp.max, 0) & "°C"
                 else: "+" & $(sp.n - sp.shown)
      if ulen(sp.name) + 1 + ulen(more) <= g.r.w: g.textR(g.r.w, cy, more, inactive())
    inc cy
    # the shown entries: all in order, or the largest values first
    var pick = idx[sp.first ..< sp.first + sp.n]
    if sp.shown < sp.n:
      pick.sort(proc (a, b: int): int =
        let va = if ents[a].value.isNaN: -1e9 else: ents[a].value
        let vb = if ents[b].value.isNaN: -1e9 else: ents[b].value
        cmp(vb, va))
    var shown = 0
    for k, e in pick:
      if shown == sp.shown: break
      if cy >= inr.r.h:
        inc cx
        cy = 0
        if cx >= ncols: break
      let gg = inr.sub(cx * cw, 0, cw - 1, inr.r.h)
      let ent = ents[e]
      let val = unitText(ent)
      let label = if privacy >= 2: cutText(sp.name & " " & $(k + 1), 32) else: ent.label
      let room = max(0, gg.r.w - (ulen(val) + 1))
      gg.text(0, cy, ucut(label, room), plain)
      gg.textR(gg.r.w, cy, val, valueStyle(ent))
      inc cy
      inc shown

proc drawTicker(app: App) =
  ## Under 6 rows: no boxes, one line each for CPU, RAM and GPUs.
  let s = app.scr
  let g = Reg(s: s, r: Rect(w: s.w, h: s.h))
  var y = 0
  let dv = app.derive(app.dir)
  block:
    let cl = app.cachedLabel()
    var x = g.text(0, 0, app.hostName(), titleSt())
    if cl.len > 0: x += g.text(x, 0, cl, gtext())
    let pw = app.power(app.dir)
    let right = (if pw.total.has: "↯" & wattsStr(pw.total) & " " else: "") & "▼" &
                (if dv.rx.has: mbps(dv.rx) else: "-") & " ▲" & (if dv.tx.has: mbps(dv.tx) else: "-")
    if x + 2 + ulen(right) <= s.w: g.textR(s.w, 0, right, plain)
    y = 1
  if y < s.h:
    cpuLine(app, g.sub(0, y, s.w, 1))
    inc y
  let gr = gpuRows(app)
  if y < s.h and dv.ram.has:
    let tot = app.dir.get("mem.total").orElse(0)
    let right = mib(tot * dv.ram / 100) & "/" & mib(tot)
    meterLine(g.sub(0, y, s.w, 1), "RAM", dv.ram, noneSrc(), 100, right)
    inc y
  for row in gr:
    if y >= s.h: break
    gpuLine(app, g.sub(0, y, s.w, 1), row)
    inc y
  if y < s.h and app.statusMsg.len > 0: g.text(0, y, app.statusMsg, warnSt())
  paintTheme(s)

proc drawLoading(app: App, msg: string) =
  ## Box frames with the message in each body until the host's data arrives.
  let s = app.scr
  let p = plan(s.w, s.h, false, false)
  bare = s.w < bareBelow and p.kind == kNarrow
  if p.kind == kTicker:
    discard s.text(0, 0, app.hostName(), titleSt(), s.w)
    if s.h > 1: discard s.text(0, 1, msg, plain, s.w)
    paintTheme(s)
    return
  let boxes = [(p.cpu, T().cpuBox, "cpu"), (p.mem, T().memBox, "mem"), (p.disks, T().memBox, "disks"),
               (p.net, T().netBox, "net")]
  for b in boxes:
    let (r, col, t) = b
    if r.h == 0: continue
    let inr = box(s, r, col, "", t)
    if inr.r.w == 0 or inr.r.h == 0: continue
    let m = ucut(msg, inr.r.w)
    inr.text(max(0, inr.r.w - ulen(m)) div 2, inr.r.h div 2, m, plain)
  tag(s, p.cpu, 8, 0, T().cpuBox, [seg(app.hostName(), titleSt())], false)
  app.footer(p.footerY, s.w)
  paintTheme(s)

proc boxOpts*(app: App, hasPower: bool): BoxOpts =
  ## Which boxes the btop layout has for this host.
  BoxOpts(hasPower: hasPower, procs: supportsProcs(app.info), sensors: supportsSensors(app.info), flip: app.panelsFlip)

proc drawBoxes(app: App, p: Plan, pw: Power) =
  cpuBox(app, p.cpu, p.kind == kNarrow or (p.kind == kStrip and p.cpu.w < 90))
  if p.mem.h > 0: memBox(app, p.mem)
  if p.disks.h > 0: diskBox(app, p.disks)
  if p.net.h > 0: netBox(app, p.net)
  if p.power.h > 0: powerBox(app, p.power, pw)
  if p.procs.h > 0: procBox(app, p.procs)
  if p.sensors.h > 0: sensorsBox(app, p.sensors)

proc drawPaged(app: App, tp: Plan, avail: int, pw: Power) =
  ## Draw the tall page off screen, then show its rows from app.vscroll.
  let w = app.scr.w
  let total = tp.footerY
  app.vscr.resizeGrid(w, total)
  app.vmax = total - avail
  app.vpage = avail
  app.vscroll = clamp(app.vscroll, 0, app.vmax)
  app.vscr.clear()
  app.vscr.clipped = 0
  swap(app.scr, app.vscr)
  app.hits.dy = app.vscroll
  app.hits.clipH = avail
  drawBoxes(app, tp, pw)
  paintTheme(app.scr)
  swap(app.scr, app.vscr)
  app.hits.dy = 0
  app.hits.clipH = high(int)
  let s = app.scr
  s.clipped += app.vscr.clipped
  for i in 0 ..< avail * w: s.back[i] = app.vscr.back[app.vscroll * w + i]
  app.footer(avail, w)
  paintTheme(s)

proc draw*(app: App) =
  let s = app.scr
  # a page taller than the window only where drawPaged says so
  app.vmax = 0
  app.vpage = 0
  let lm = app.loadingMsg()
  if lm.len > 0:
    drawLoading(app, lm)
    return
  let pw = app.power(app.dir)
  # presence from the series directory, not from this sample's values
  var hasPower = false
  for name in app.dir.names:
    if name.startsWith("p.") or (name.len > 3 and name[1] in {'0'..'9'} and name.endsWith(".pw")): hasPower = true
  # the GPU lives in the CPU box (mirrored graph, GPU row and detail line)
  let o = app.boxOpts(hasPower)
  let p = planWith(s.w, s.h, o)
  app.pv.wantProcs = false
  app.pv.wantSensors = false
  bare = s.w < bareBelow and p.kind == kNarrow
  if p.kind == kTicker:
    drawTicker(app)
    return
  if p.kind == kNarrow:
    var tp: Plan
    if tallPlan(s.w, p.footerY, o, tp):
      drawPaged(app, tp, p.footerY, pw)
      return
  app.vscroll = 0
  drawBoxes(app, p, pw)
  app.footer(p.footerY, s.w)
  paintTheme(s)

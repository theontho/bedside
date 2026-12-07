## Braille graphs and gradient meters for the TUI. A braille cell holds 2x4
## dots, so a graph of w x h cells shows 2w samples at 4h levels. Graphs fill
## the area under the curve (up) or above it (down, for mirrored graphs) and
## colour each cell from a gradient, either by its height or by the value in
## its column. Missing samples are NaN.

import std/math
import term

type
  GDir* = enum dUp, dDown
  ColorBy* = enum cbHeight, cbValue

  Grad* = object
    ## A three-stop colour gradient (start -> mid -> end), as in btop themes.
    s*, m*, e*: Ink

# Zig float min/max/clamp semantics: a NaN operand yields the other one.
proc zmin*(a, b: float64): float64 {.inline.} =
  if a.isNaN: b elif b.isNaN: a elif a < b: a else: b
proc zmax*(a, b: float64): float64 {.inline.} =
  if a.isNaN: b elif b.isNaN: a elif a > b: a else: b
proc zclamp*(v, lo, hi: float64): float64 {.inline.} = zmax(lo, zmin(v, hi))

proc toIdx*(v: float64): int {.inline.} =
  ## A finite, non-negative float (already clamped) to int; NaN/negative -> 0.
  if v.isNaN or v <= 0: 0
  elif v >= 4.0e18: int(4_000_000_000_000_000_000'i64)
  else: int(v)

proc mix(a, b: uint8, k: float64): uint8 =
  let v = float64(a) + (float64(b) - float64(a)) * k
  uint8(toIdx(round(zclamp(v, 0, 255))))

proc at*(g: Grad, fracIn: float64): Ink =
  ## Colour at frac (0..1), quantized to 1/200 steps.
  let f = round(zclamp(fracIn, 0, 1) * 200) / 200
  let a = if f < 0.5: g.s else: g.m
  let b = if f < 0.5: g.m else: g.e
  let k = if f < 0.5: f * 2 else: (f - 0.5) * 2
  rgb(mix(a.r8, b.r8, k), mix(a.g8, b.g8, k), mix(a.b8, b.b8, k))

const
  defaultGrad* = Grad(s: Ink(kind: ikRgb, v: 0x77ca9b), m: Ink(kind: ikRgb, v: 0xcbc06c), e: Ink(kind: ikRgb, v: 0xdc4c4c))
  graphBg* = Ink(kind: ikRgb, v: 0x24262b)
  meterBg* = Ink(kind: ikRgb, v: 0x404040)
  upLeft = [6, 2, 1, 0]
  upRight = [7, 5, 4, 3]

proc gradient*(frac: float64): Ink = defaultGrad.at(frac)

proc cell*(l, r: int, dir: GDir): uint32 =
  ## Braille cell with the bottom l dots of the left column and r of the
  ## right one filled (up), or the top ones (down).
  var bits = 0
  for k in 0 ..< min(l, 4): bits = bits or (1 shl (if dir == dUp: upLeft[k] else: upLeft[3 - k]))
  for k in 0 ..< min(r, 4): bits = bits or (1 shl (if dir == dUp: upRight[k] else: upRight[3 - k]))
  0x2800'u32 + uint32(bits)

proc level*(x: float32, top: float64, h: int): int =
  ## Dots (0 .. 4h) for value x on a scale of top; any positive value shows.
  if x.isNaN: return 0
  if not (top > 0) or not (x > 0): return 0
  let dots = float64(h * 4)
  let lv = toIdx(round(zclamp(float64(x) / top, 0, 1) * dots))
  max(lv, 1)

type
  Opts* = object
    top*: float64
    dir*: GDir
    color*: ColorBy
    grad*: Grad
    background*: bool
    baseline*: Ink   ## kind ikDefault = none

proc opts*(top = 100.0, dir: GDir = dUp, color = cbHeight, grad = defaultGrad, background = false,
           baseline = inkNone): Opts =
  Opts(top: top, dir: dir, color: color, grad: grad, background: background, baseline: baseline)

proc draw*[S](s: Screen, x, y, w, h: int, src: S, o: Opts) =
  ## Draw the last 2w samples of src (anything with `at(n, i): float32`,
  ## i = 0 oldest, NaN missing) into the w x h cells at (x, y).
  mixin at
  if w <= 0 or h <= 0: return
  let n = 2 * w
  for cx in 0 ..< w:
    let vl = src.at(n, 2 * cx)
    let vr = src.at(n, 2 * cx + 1)
    let ll = level(vl, o.top, h)
    let lr = level(vr, o.top, h)
    let vmax = zmax(if vl.isNaN: 0.0 else: float64(vl), if vr.isNaN: 0.0 else: float64(vr))
    for r in 0 ..< h:
      let base = if o.dir == dUp: (h - 1 - r) * 4 else: r * 4
      let fl = min(4, max(0, ll - base))
      let fr = min(4, max(0, lr - base))
      var st = Style(bg: if o.background: graphBg else: inkNone)
      if fl == 0 and fr == 0:
        let baseRow = if o.dir == dUp: r == h - 1 else: r == 0
        if o.baseline.kind != ikDefault and baseRow:
          s.put(x + cx, y + r, cell(1, 1, o.dir), Style(fg: o.baseline))
          continue
        s.put(x + cx, y + r, 32, st)
        continue
      let frac = case o.color
        of cbHeight: float64(if o.dir == dUp: h - r else: r + 1) / float64(h)
        of cbValue: (if o.top > 0: vmax / o.top else: 0.0)
      st.fg = o.grad.at(frac)
      s.put(x + cx, y + r, cell(fl, fr, o.dir), st)

type
  MeterOpts* = object
    grad*: Grad
    empty*: Ink
    reverse*: bool

proc meterOpts*(grad = defaultGrad, empty = meterBg, reverse = false): MeterOpts =
  MeterOpts(grad: grad, empty: empty, reverse: reverse)

proc meter*(s: Screen, x, y, w: int, pct: float64, o: MeterOpts) =
  ## A one-row gradient meter of w cells for pct (0..100, NaN = none).
  if pct.isNaN:
    s.repeat(x, y, 0x25A0, w, Style(fg: o.empty))
    return
  let fw = float64(w)
  let n = toIdx(round(zclamp(pct, 0, 100) / 100 * fw))
  for i in 0 ..< w:
    let pos = (float64(i) + 1) / fw
    if i < n:
      s.put(x + i, y, 0x25A0, Style(fg: o.grad.at(if o.reverse: 1 - pos + 1 / fw else: pos)))
    else:
      s.put(x + i, y, 0x25A0, Style(fg: o.empty))

proc niceTop*(mx: float64): float64 =
  ## Round a positive maximum up to 1, 2 or 5 x 10^k.
  if not (mx > 0): return 1
  let e = floor(log10(mx))
  let p = pow(10.0, e)
  for m in [1.0, 2.0, 5.0, 10.0]:
    if m * p >= mx * (1 - 1e-12): return m * p
  10 * p

type
  FSlice* = object
    ## A sequence of samples as a graph source (NaN = missing); the data
    ## must outlive the slice.
    p*: ptr UncheckedArray[float32]
    len*: int

proc fslice*(v: openArray[float32]): FSlice =
  FSlice(p: (if v.len > 0: cast[ptr UncheckedArray[float32]](unsafeAddr v[0]) else: nil), len: v.len)

proc `[]`*(z: FSlice, i: int): float32 {.inline.} =
  if i < 0 or i >= z.len: raise newException(IndexDefect, "FSlice index")
  z.p[i]

proc at*(z: FSlice, n, i: int): float32 =
  let len = z.len
  if n > len:
    if i < n - len: return NaN.float32
    return z.at(len, i - (n - len))
  z[len - n + i]

## TUI data model shared by the views (tui.zig's helpers): history rings,
## the series directory, host info text, derived power, GPU descriptors,
## privacy masking and compact number formatting. Missing values are NaN
## (Zig's ?f64 null).

import std/[strutils, math, tables]
import sys, term, graph, proto

const
  histLen* = 600
  maxGpus* = 4
  noVal* = NaN

template has*(x: float64): bool = not isNaN(x)
proc orElse*(x, d: float64): float64 {.inline.} = (if x.isNaN: d else: x)

var privacy*: int = 0
  ## Screenshot privacy (p cycles, --privacy N): 0 off; 1 hides host names
  ## and IP addresses ("host 2"); 2 also hides hardware and OS identity.

proc vpnLabel*(): string =
  ## The tailnet interface's traffic label: "vpn" at privacy 2, which hides
  ## interface names (and so the VPN product).
  if privacy >= 2: "vpn" else: "tailscale"

proc masked*(level: int, prefix: string, n: int, real: string): string =
  ## `real`, or "prefix N" when privacy is at least `level`.
  if privacy < level: real else: prefix & $n

# ---------------------------------------------------------------- formatting

proc pctColor*(p: float64): Style =
  if p.isNaN: return stDim
  if p >= 85: return fgc(cRed)
  if p >= 60: return fgc(cYellow)
  fgc(cGreen)

proc human*(nIn: float64, suffix: string): string =
  ## Compact binary size: 7.1G, 512M, 660B.
  const units = ["B", "K", "M", "G", "T"]
  var n = nIn
  for i, u in units:
    if abs(n) < 1000 or i == units.len - 1:
      if i == 0: return zfmt(n, 0) & "B" & suffix
      if abs(n) < 100: return zfmt(n, 1) & u & suffix
      return zfmt(n, 0) & u & suffix
    n /= 1024
  "?"

proc wattsStr*(w: float64): string =
  if w < 10: zfmt(w, 1) & "W" else: zfmt(w, 0) & "W"

proc fmt0*(v: float64): string {.inline.} = zfmt(v, 0)

proc padNum*(s: string, w: int): string {.inline.} = padR(s, w)  ## Zig numbers align right

proc clampU*(v: float64, mx: int): int =
  ## Zig sys.clampUsize: truncate to [0, mx], NaN 0.
  if v.isNaN or v <= 0: return 0
  if v >= float64(mx): return mx
  int(v)

# ---------------------------------------------------------------- history

type
  Hist* = object
    v*: array[histLen, float32]
    head*, len*: int

proc push*(h: var Hist, x: float64) =
  h.v[h.head] = (if x.isNaN: NaN.float32 else: float32(x))
  h.head = (h.head + 1) mod histLen
  h.len = min(h.len + 1, histLen)

proc clear*(h: var Hist) =
  h.len = 0
  h.head = 0

proc at*(h: Hist, n, i: int): float32 =
  ## i-th of the last n values (0 = oldest); NaN if missing.
  if n > h.len:
    let pad = n - h.len
    if i < pad: return NaN.float32
    return h.at(h.len, i - pad)
  h.v[(h.head + histLen - n + i) mod histLen]

proc at*(h: ptr Hist, n, i: int): float32 {.inline.} = h[].at(n, i)

proc max*(h: Hist, n: int): float32 =
  var m = 0.0'f32
  let k = min(n, h.len)
  for i in 0 ..< k:
    let x = h.at(k, i)
    if not x.isNaN: m = float32(zmax(float64(m), float64(x)))
  m

# ---------------------------------------------------------------- directory

type
  SDir* = ref object
    ## Name -> index for the current series directory.
    names*: seq[string]
    scales*: seq[uint32]
    vals*: seq[int64]
    map*: Table[string, int]

proc newDir*(): SDir = SDir()

proc reset*(d: SDir, n: int) =
  d.names = newSeq[string](n)
  d.scales = newSeq[uint32](n)
  d.vals = newSeq[int64](n)
  for v in d.vals.mitems: v = MISSING
  d.map = initTable[string, int]()

proc set*(d: SDir, i: int, name: string, scale: uint32) =
  d.names[i] = name
  d.scales[i] = (if scale == 0: 1'u32 else: scale)
  d.map[name] = i

proc truncate*(d: SDir, n: int) =
  ## Keep the first n entries (a truncated directory frame).
  d.names.setLen(n)
  d.scales.setLen(n)
  d.vals.setLen(n)
  d.map = initTable[string, int]()
  for i, nm in d.names: d.map[nm] = i

proc has*(d: SDir, name: string): bool {.inline.} = d.map.hasKey(name)

proc get*(d: SDir, name: string): float64 =
  let i = d.map.getOrDefault(name, -1)
  if i < 0: return noVal
  let v = d.vals[i]
  if v == MISSING: return noVal
  float64(v) / float64(d.scales[i])

# ---------------------------------------------------------------- info

type
  Info* = object
    ## Info text from the daemon or local collector (key=value lines).
    buf*: string

proc set*(i: var Info, text: openArray[char]) =
  let n = min(text.len, 8192)
  i.buf.setLen(n)
  if n > 0: copyMem(addr i.buf[0], unsafeAddr text[0], n)

proc get*(i: Info, key: string, found: var bool): string =
  found = false
  var start = 0
  let b = i.buf
  while start <= b.len:
    var e = b.find('\n', start)
    if e < 0: e = b.len
    let eq = b.find('=', start)
    if eq >= 0 and eq < e and eq - start == key.len and b.continuesWith(key, start):
      found = true
      return b[eq + 1 ..< e]
    start = e + 1
  ""

proc has*(i: Info, key: string): bool =
  var f: bool
  discard i.get(key, f)
  f

proc getOr*(i: Info, key, dflt: string): string =
  var f: bool
  result = i.get(key, f)
  if not f: result = dflt

proc num*(i: Info, key: string): float64 =
  ## Remote text: non-finite values are treated as absent.
  var f: bool
  let s = i.get(key, f)
  if not f or s.len == 0: return noVal
  try:
    let v = parseFloat(s)
    if classify(v) in {fcNan, fcInf, fcNegInf}: return noVal
    v
  except ValueError: noVal

iterator lines*(i: Info): string =
  for l in i.buf.split('\n'): yield l

# ---------------------------------------------------------------- lookups

type
  FLook* = object
    ## One bucket of a result frame as a value lookup.
    f*: ptr RFrame
    idx*: ptr Table[string, int]
    i*: int

proc indexOf*(f: RFrame): Table[string, int] =
  for k in countdown(f.series.len - 1, 0): result[f.series[k].name] = k  # first wins, as RFrame.find

proc get*(l: FLook, name: string): float64 =
  let k = l.idx[].getOrDefault(name, -1)
  if k < 0: return noVal
  let s = addr l.f.series[k]
  if l.i >= s.b.len: return noVal
  let bk = s.b[l.i]
  if bk.n == 0: return noVal
  float64(bk.avg) / float64(if s.scale == 0: 1'u32 else: s.scale)

# ---------------------------------------------------------------- GPUs and power

type
  GpuKind* = enum gkNvidia, gkAmd, gkApple
  GpuDesc* = object
    prefix*: string
    kind*: GpuKind
    name*: string

  PowerPart* = object
    label*: string
    w*, limit*: float64
  Power* = object
    total*: float64
    label*: string
    parts*: seq[PowerPart]
    note*: string

proc add(p: var Power, label: string, w, limit: float64) =
  if p.parts.len < 8: p.parts.add PowerPart(label: label, w: w, limit: limit)

proc gpusOf*(info: Info): seq[GpuDesc] =
  for line in info.lines:
    if not line.startsWith("gpu."): continue
    let eq = line.find('=')
    if eq < 0: continue
    if result.len == maxGpus: break
    let pre = line[4 ..< max(4, eq)]
    # "gpu.=x" from a peer has no prefix (Zig indexes pre[0] unchecked)
    let kind = if pre.len > 0 and pre[0] == 'g': gkNvidia elif pre.len > 0 and pre[0] == 'a': gkAmd else: gkApple
    result.add GpuDesc(prefix: pre[0 ..< min(pre.len, 8)], kind: kind, name: line[eq + 1 .. ^1])

proc powerOf*[L](info: Info, look: L): Power =
  ## Power breakdown from a host's info and a value lookup.
  mixin get
  var p = Power(total: noVal)
  let sysw = look.get("p.sys")
  if sysw.has:
    # macOS: whole machine from the battery controller
    p.add("CPU", look.get("p.cpu"), noVal)
    p.add("GPU", look.get("p.gpu"), noVal)
    let a = look.get("p.ane")
    if a.has and a > 0.05: p.add("ANE", a, noVal)
    let dr = look.get("p.dram")
    if dr.has: p.add("DRAM", dr, noVal)
    let di = look.get("p.display")
    if di.has and di > 0.05: p.add("Display", di, noVal)
    var known = 0.0
    for pt in p.parts: known += pt.w.orElse(0)
    if sysw - known > 0.05: p.add("Other", sysw - known, noVal)
    p.total = sysw
    p.label = "whole Mac"
    return p
  let apu = look.get("p.apu")
  if apu.has:
    let gfx = look.get("p.apu.gfx")
    p.add("CPU", look.get("p.apu.cpu"), noVal)
    if gfx.has:
      p.add("GPU", gfx, noVal)
      p.add("SoC", look.get("p.apu.soc"), noVal)
    else:
      p.add("GPU+SoC", look.get("p.apu.soc"), noVal)
    p.total = apu
    p.label = "chip"
    return p
  let cpuw = look.get("p.cpu")
  if cpuw.has:
    p.add("CPU", cpuw, noVal)
    p.add("GPU", look.get("p.gpu"), noVal)
    p.total = cpuw + look.get("p.gpu").orElse(0) + look.get("p.ane").orElse(0)
    p.label = "chip"
    return p
  let pkg = look.get("p.pkg")
  p.add("CPU", pkg, noVal)
  var gsum = 0.0
  var ng = 0
  for g in gpusOf(info):
    let w = look.get(g.prefix & ".pw")
    let lim = look.get(g.prefix & ".pl")
    p.add("GPU", w, lim)
    if w.has:
      gsum += w
      inc ng
  if pkg.has and ng > 0:
    p.total = pkg + gsum
    p.label = "CPU+GPU"
  elif ng > 0:
    p.total = gsum
    p.label = "GPU only"
    p.note = info.getOr("note.rapl", "CPU power: RAPL is root-only (install vitals-rapl)")
  elif pkg.has:
    p.total = pkg
    p.label = "CPU"
  p

proc midName*(name: string, pre, suf: int): string =
  ## name[pre .. len-suf], "" when the name is too short (Zig slices
  ## unchecked and panics on e.g. "n.rx" or "d.u").
  if name.len < pre + suf: return ""
  name[pre ..< name.len - suf]

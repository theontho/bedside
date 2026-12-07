## Colours and options for the btop-style view, read from the user's btop
## setup so the view matches their btop: `btop.conf` names a theme
## (`color_theme`), and theme files hold `theme[key]="#rrggbb"` lines.
## "Default" is btop's built-in palette. Only btop.conf options that change
## what this view draws are read.

import std/[strutils, posix, os]
import sys, term, graph

type
  Theme* = object
    mainBg*, mainFg*, title*, hiFg*, inactiveFg*, graphText*, meterBg*, divLine*: Ink
    cpuBox*, memBox*, netBox*, procBox*: Ink
    temp*, cpu*, free*, cached*, available*, used*, download*, upload*, process*: Grad

  BOpts* = object
    background*: bool    ## theme_background: paint main_bg
    rounded*: bool       ## rounded_corners
    singleGraph*: bool   ## cpu_single_graph: no lower half
    invertLower*: bool   ## cpu_invert_lower
    coretemp*: bool      ## show_coretemp
    cpuFreq*: bool       ## show_cpu_freq
    battery*: bool       ## show_battery
    batteryWatts*: bool  ## show_battery_watts
    netSync*: bool       ## net_sync (the initial state of the s toggle)
    swapDisk*: bool      ## swap_disk
    ioStat*: bool        ## show_io_stat
    uptime*: bool        ## show_uptime
    updateMs*: uint32

proc h(v: uint32): Ink = Ink(kind: ikRgb, v: v)
proc g3(a, b, c: uint32): Grad = Grad(s: h(a), m: h(b), e: h(c))

const defaultTheme* = Theme(
  mainBg: h(0x000000), mainFg: h(0xcccccc), title: h(0xeeeeee), hiFg: h(0xb54040),
  inactiveFg: h(0x404040), graphText: h(0x606060), meterBg: h(0x404040), divLine: h(0x303030),
  cpuBox: h(0x556d59), memBox: h(0x6c6c4b), netBox: h(0x5c588d), procBox: h(0x805252),
  temp: g3(0x4897d4, 0x5474e8, 0xff40b6),
  cpu: g3(0x77ca9b, 0xcbc06c, 0xdc4c4c),
  free: g3(0x384f21, 0xb5e685, 0xdcff85),
  cached: g3(0x163350, 0x74e6fc, 0x26c5ff),
  available: g3(0x4e3f0e, 0xffd77a, 0xffb814),
  used: g3(0x592b26, 0xd9626d, 0xff4769),
  download: g3(0x291f75, 0x4f43a3, 0xb0a9de),
  upload: g3(0x620665, 0x7d4180, 0xdcafde),
  process: g3(0x80d0a3, 0xdcd179, 0xd45454))

proc defaultOpts*(): BOpts =
  BOpts(background: true, rounded: true, singleGraph: false, invertLower: true, coretemp: true,
        cpuFreq: true, battery: true, batteryWatts: true, netSync: true, swapDisk: true,
        ioStat: true, uptime: true, updateMs: 2000)

var cur*: Theme = defaultTheme
var opts*: BOpts = defaultOpts()
var source*: string = "Default"  ## where the theme came from

proc parseHex(s: string, outp: var uint32): bool =
  if s.len == 0: return false
  var v = 0'u32
  for c in s:
    let d = case c
      of '0'..'9': ord(c) - ord('0')
      of 'a'..'f': ord(c) - ord('a') + 10
      of 'A'..'F': ord(c) - ord('A') + 10
      else: return false
    v = v * 16 + uint32(d)
  outp = v
  true

proc parseU8(s: string, outp: var uint8): bool =
  if s.len == 0 or s.len > 3: return false
  var v = 0
  for c in s:
    if c notin {'0'..'9'}: return false
    v = v * 10 + ord(c) - ord('0')
  if v > 255: return false
  outp = uint8(v)
  true

proc parseColor*(v: string, outp: var Ink): bool =
  ## "#rrggbb", "#gg" (grey) or "r g b" (decimal); false for anything else,
  ## including "" (unset in the theme).
  let t = v.strip(chars = {' ', '\t'})
  var x: uint32
  if t.len == 7 and t[0] == '#':
    if not parseHex(t[1 .. ^1], x): return false
    outp = rgb(uint8(x shr 16), uint8((x shr 8) and 0xff), uint8(x and 0xff))
    return true
  if t.len == 3 and t[0] == '#':
    if not parseHex(t[1 .. ^1], x): return false
    outp = rgb(uint8(x), uint8(x), uint8(x))
    return true
  var parts: seq[string]
  for p in t.split({' ', '\t'}):
    if p.len > 0: parts.add p
  if parts.len != 3: return false
  var c: array[3, uint8]
  for k in 0..2:
    if not parseU8(parts[k], c[k]): return false
  outp = rgb(c[0], c[1], c[2])
  true

proc avg8(a, b: uint8): uint8 = uint8((int(a) + int(b) + 1) div 2)

proc parseTheme*(t: var Theme, text: string) =
  ## Apply a theme file over t. An unset mid makes a two-stop gradient, an
  ## unset end a flat colour (as btop does).
  const grads = ["temp", "cpu", "free", "cached", "available", "used", "download", "upload", "process"]
  var stops: array[9, array[3, Ink]]
  var have: array[9, array[3, bool]]
  var seen: array[9, bool]
  for raw in text.split('\n'):
    let line = raw.strip(chars = {' ', '\t', '\r'})
    if not line.startsWith("theme["): continue
    let close = line.find(']')
    if close < 0: continue
    let key = line[6 ..< close]
    let eq = line.find('=', close)
    if eq < 0: continue
    let val = line[eq + 1 .. ^1].strip(chars = {' ', '\t', '"', '\''})
    var col: Ink
    let ok = parseColor(val, col)
    if ok:
      case key
      of "main_bg": t.mainBg = col
      of "main_fg": t.mainFg = col
      of "title": t.title = col
      of "hi_fg": t.hiFg = col
      of "inactive_fg": t.inactiveFg = col
      of "graph_text": t.graphText = col
      of "meter_bg": t.meterBg = col
      of "div_line": t.divLine = col
      of "cpu_box": t.cpuBox = col
      of "mem_box": t.memBox = col
      of "net_box": t.netBox = col
      of "proc_box": t.procBox = col
      else: discard
    for gi, g in grads:
      if not key.startsWith(g) or key.len <= g.len or key[g.len] != '_': continue
      let part = key[g.len + 1 .. ^1]
      let k = case part
        of "start": 0
        of "mid": 1
        of "end": 2
        else: -1
      if k < 0: continue
      have[gi][k] = ok
      stops[gi][k] = col
      seen[gi] = true
  for gi in 0 ..< 9:
    if not seen[gi] or not have[gi][0]: continue
    let s0 = stops[gi][0]
    let e = if have[gi][2]: stops[gi][2] else: s0
    let m = if have[gi][1]: stops[gi][1]
            else: rgb(avg8(s0.r8, e.r8), avg8(s0.g8, e.g8), avg8(s0.b8, e.b8))
    let gr = Grad(s: s0, m: m, e: e)
    case gi
    of 0: t.temp = gr
    of 1: t.cpu = gr
    of 2: t.free = gr
    of 3: t.cached = gr
    of 4: t.available = gr
    of 5: t.used = gr
    of 6: t.download = gr
    of 7: t.upload = gr
    else: t.process = gr

proc parseConf*(o: var BOpts, text: string, theme: var string): bool =
  ## Read btop.conf: fills the options; true with color_theme when present.
  for raw in text.split('\n'):
    let line = raw.strip(chars = {' ', '\t', '\r'})
    if line.len == 0 or line[0] == '#': continue
    let eq = line.find('=')
    if eq < 0: continue
    let key = line[0 ..< eq].strip(chars = {' ', '\t'})
    let val = line[eq + 1 .. ^1].strip(chars = {' ', '\t', '"'})
    let yes = val == "true" or val == "True"
    case key
    of "color_theme":
      theme = val
      result = true
    of "theme_background": o.background = yes
    of "rounded_corners": o.rounded = yes
    of "cpu_single_graph": o.singleGraph = yes
    of "cpu_invert_lower": o.invertLower = yes
    of "show_coretemp": o.coretemp = yes
    of "show_cpu_freq": o.cpuFreq = yes
    of "show_battery": o.battery = yes
    of "show_battery_watts": o.batteryWatts = yes
    of "net_sync": o.netSync = yes
    of "swap_disk": o.swapDisk = yes
    of "show_io_stat": o.ioStat = yes
    of "show_uptime": o.uptime = yes
    of "update_ms":
      var v = 0'u64
      var ok = val.len > 0
      for c in val:
        if c notin {'0'..'9'}:
          ok = false
          break
        v = v * 10 + uint64(ord(c) - ord('0'))
        if v > uint64(high(uint32)):
          ok = false
          break
      if ok: o.updateMs = uint32(v)
    else: discard

proc readUpTo(path: string, cap: int, outp: var string): bool =
  ## Up to cap bytes of a file (Zig reads into a fixed 64 KiB buffer).
  let fd = posix.open(path.cstring, O_RDONLY or O_CLOEXEC)
  if fd < 0: return false
  outp = newString(cap)
  var n = 0
  while n < cap:
    let r = posix.read(fd, addr outp[n], cap - n)
    if r <= 0: break
    n += r
  discard posix.close(fd)
  outp.setLen(n)
  true

proc load*(override: string) =
  ## Options from btop.conf and the theme it names; `override` (vitals config
  ## btop_theme) is a theme name or path that wins over btop.conf.
  cur = defaultTheme
  opts = defaultOpts()
  source = "Default"
  var dir = ""
  let x = getenvOr("XDG_CONFIG_HOME", "")
  if x.len > 0: dir = x & "/btop"
  elif existsEnv("HOME"): dir = getenvOr("HOME", "") & "/.config/btop"
  var name = "Default"
  if dir.len > 0:
    var text: string
    if readUpTo(dir & "/btop.conf", 64 * 1024, text):
      var t: string
      if parseConf(opts, text, t): name = t
  if override.len > 0: name = override
  if name.len == 0 or cmpIgnoreCase(name, "Default") == 0 or cmpIgnoreCase(name, "TTY") == 0: return
  var text: string
  if name.find('/') >= 0:
    if not readUpTo(name, 64 * 1024, text): return
    source = name
  else:
    var found = false
    for d in [dir, "/usr/share/btop", "/usr/local/share/btop", "/opt/homebrew/share/btop"]:
      if d.len == 0: continue
      let p = d & "/themes/" & name & ".theme"
      if readUpTo(p, 64 * 1024, text):
        source = p
        found = true
        break
    if not found: return
  parseTheme(cur, text)

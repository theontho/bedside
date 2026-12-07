## Fleet view: every host in the hosts table at once, one btop-style box
## each. The view keeps its own connections (one per host, opened while it
## is shown) with the same reconnect backoff as the main view, and a short
## in-memory history per host from live frames.

import std/[posix, strutils, tables, math]
import sys, term, proto, graph, btheme, tuidata, config

const
  maxHosts* = 16
  maxGpuRows = 2
  prefillSamples = 300
  prefillNames = ["cpu", "mem.used", "mem.total", "p.sys", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.display",
                  "p.apu", "p.apu.cpu", "p.apu.soc", "p.apu.gfx", "p.pkg"]

type
  State* = enum sIdle, sConnecting, sLive, sDown

  FHost* = ref object
    name*, address*: string
    idx*: int              ## app host index (the key that opens it in the main view)
    conn*: Conn
    hasConn*: bool
    pendFd*: cint          ## non-blocking connect in progress
    pendUntilNs*: uint64
    state*: State
    dir*: SDir
    info*: Info
    have*: bool
    lastT*: int64
    lastFrameNs*: uint64
    reconnectAtNs*: uint64
    backoffMs*: uint64
    intervalS*: uint32
    dup*: bool             ## same machine as an earlier entry: hidden
    prefilled*, filled*: bool
    hCpu*: Hist
    hGpu*: array[maxGpuRows, Hist]
    hRam*, hWatts*: Hist

  Fleet* = ref object
    hosts*: seq[FHost]
    fdHost: array[maxHosts, int]
    fdN: int
    isOpen*: bool

proc label(h: FHost): string =
  masked(1, "host ", h.idx + 1, h.info.getOr("host", h.name))

proc newFleet*(hosts: openArray[Host]): Fleet =
  result = Fleet()
  for i in 0 ..< min(hosts.len, maxHosts):
    result.hosts.add FHost(name: hosts[i].name, address: hosts[i].address, idx: i, pendFd: -1,
                           dir: newDir(), intervalS: 1)

proc closeConn(h: FHost) =
  if h.hasConn: h.conn.close()
  h.hasConn = false

proc close*(f: Fleet) =
  ## Close every connection (values and history stay for the next open).
  f.isOpen = false
  for h in f.hosts:
    h.closeConn()
    if h.pendFd >= 0: discard posix.close(h.pendFd)
    h.pendFd = -1
    h.reconnectAtNs = 0
    h.state = sIdle

# ---------------------------------------------------------------- connections

proc schedule(h: FHost) =
  h.backoffMs = if h.backoffMs == 0: 1000'u64 else: min(h.backoffMs * 2, 10_000'u64)
  h.reconnectAtNs = monoNs() + h.backoffMs * 1_000_000'u64
  h.state = sDown

proc failed(h: FHost) =
  if h.pendFd >= 0: discard posix.close(h.pendFd)
  h.pendFd = -1
  schedule(h)

proc lost(h: FHost) =
  h.closeConn()
  schedule(h)

proc established(h: FHost, fd: cint) =
  h.conn = initConn(fd)
  h.hasConn = true
  var b = ""
  var at = frameBegin(b, reqInfo)
  frameEnd(b, at)
  at = frameBegin(b, reqSubscribe)
  frameEnd(b, at)
  if not h.conn.send(b):
    lost(h)
    return
  h.state = sLive
  h.prefilled = false
  h.filled = false
  h.backoffMs = 0
  h.reconnectAtNs = 0
  h.lastFrameNs = monoNs()

proc startConnect(h: FHost) =
  h.state = sConnecting
  let address = h.address
  var path = address
  if address.startsWith("unix:"): path = address[5 .. ^1]
  if path.len > 0 and (path[0] == '/' or path[0] == '.'):
    let fd = protoConnect(address)
    if fd < 0: failed(h) else: established(h, fd)
    return
  var host = address
  var port = "7777"
  let colon = address.rfind(':')
  if colon >= 0:
    host = address[0 ..< colon]
    port = address[colon + 1 .. ^1]
  host = host.strip(chars = {'[', ']'})
  if host.len >= 256 or port.len >= 16 or host.find('\0') >= 0 or port.find('\0') >= 0:
    failed(h)
    return
  var hints: AddrInfo
  hints.ai_socktype = SOCK_STREAM
  var res: ptr AddrInfo
  if getaddrinfo(host.cstring, port.cstring, addr hints, res) != 0 or res == nil:
    failed(h)
    return
  defer: freeaddrinfo(res)
  let fd = cint(socket(res.ai_family, SOCK_STREAM, 0))
  if fd < 0:
    failed(h)
    return
  discard fcntl(fd, F_SETFD, FD_CLOEXEC)
  let fl = fcntl(fd, F_GETFL)
  discard fcntl(fd, F_SETFL, fl or O_NONBLOCK)
  if connect(SocketHandle(fd), res.ai_addr, res.ai_addrlen) == 0:
    discard fcntl(fd, F_SETFL, fl)
    established(h, fd)
    return
  if errno != EINPROGRESS:
    discard posix.close(fd)
    failed(h)
    return
  h.pendFd = fd
  h.pendUntilNs = monoNs() + 3_000_000_000'u64

proc open*(f: Fleet) =
  ## Start connecting to every host (non-blocking).
  f.isOpen = true
  for h in f.hosts:
    h.backoffMs = 0
    h.reconnectAtNs = 0
    if not h.hasConn and h.pendFd < 0 and not h.dup: startConnect(h)

proc fds*(f: Fleet, outp: var openArray[TPollfd]): int =
  ## The pollfds to wait on (connections and pending connects).
  f.fdN = 0
  if not f.isOpen: return 0
  for i, h in f.hosts:
    if f.fdN == outp.len: break
    if h.hasConn:
      outp[f.fdN] = TPollfd(fd: h.conn.fd, events: POLLIN, revents: 0)
    elif h.pendFd >= 0:
      outp[f.fdN] = TPollfd(fd: h.pendFd, events: POLLOUT, revents: 0)
    else: continue
    f.fdHost[f.fdN] = i
    inc f.fdN
  f.fdN

proc pushHist*(h: FHost) =
  ## Append the current values to the host's history rings.
  let d = h.dir
  h.hCpu.push(d.get("cpu"))
  let gd = gpusOf(h.info)
  for i in 0 ..< maxGpuRows:
    h.hGpu[i].push(if i < gd.len: d.get(gd[i].prefix & ".u") else: noVal)
  let u = d.get("mem.used")
  let t = d.get("mem.total")
  h.hRam.push(if u.has and t.has and t > 0: 100 * u / t else: noVal)
  h.hWatts.push(powerOf(h.info, d).total)

proc prefill(h: FHost) =
  ## Ask for the last few minutes so the histories start full.
  h.prefilled = true
  if not h.hasConn: return
  var names: seq[string]
  for x in prefillNames: names.add x
  for g in gpusOf(h.info):
    if names.len + 2 > 24: break
    names.add g.prefix & ".u"
    names.add g.prefix & ".pw"
  let step = h.intervalS
  let stop = nowS()
  var b = ""
  encodeQuery(b, stop - int64(prefillSamples) * int64(step), stop, step, names)
  discard h.conn.send(b)

proc onResult(h: FHost, payload: openArray[char]) =
  var r: RFrame
  try: r = decodeResult(payload)
  except CorruptError: return
  let idx = indexOf(r)
  let gd = gpusOf(h.info)
  h.hCpu.clear()
  h.hRam.clear()
  h.hWatts.clear()
  for g in h.hGpu.mitems: g.clear()
  for i in 0 ..< int(r.nb):
    let lk = FLook(f: addr r, idx: unsafeAddr idx, i: i)
    h.hCpu.push(lk.get("cpu"))
    for gi in 0 ..< maxGpuRows:
      h.hGpu[gi].push(if gi < gd.len: lk.get(gd[gi].prefix & ".u") else: noVal)
    let u = lk.get("mem.used")
    let t = lk.get("mem.total")
    h.hRam.push(if u.has and t.has and t > 0: 100 * u / t else: noVal)
    h.hWatts.push(powerOf(h.info, lk).total)
  # the newest live value, so the rings end where the meters are
  if h.have: pushHist(h)
  h.filled = true

proc markDup(f: Fleet, h: FHost) =
  ## Hide a host that reports the same name as an earlier, visible one.
  var found: bool
  let name = h.info.get("host", found)
  if not found: return
  for o in f.hosts:
    if o == h: break
    if o.dup: continue
    var of2: bool
    let on = o.info.get("host", of2)
    if not of2: continue
    if on == name:
      h.dup = true
      h.closeConn()
      h.state = sIdle
      return

proc onDirectory(h: FHost, p: openArray[char]) =
  var r = initReader(p)
  try:
    discard r.u32()
    let n = int(r.u16())
    h.dir.reset(n)
    for i in 0 ..< n:
      var name: string
      var scale: uint32
      try:
        name = r.str16()
        scale = r.u32()
      except CorruptError:
        h.dir.truncate(i)  # truncated frame: keep what arrived
        return
      h.dir.set(i, name, scale)
  except CorruptError: discard

proc onLive(h: FHost, p: openArray[char]) =
  var r = initReader(p)
  try:
    let t = r.i64()
    let n = int(r.u16())
    for i in 0 ..< n:
      let v = r.i32()
      if i < h.dir.vals.len: h.dir.vals[i] = (if v == NONE: MISSING else: int64(v))
    h.lastT = t
    h.have = true
    pushHist(h)
  except CorruptError: discard

proc drain(f: Fleet, h: FHost) =
  while h.hasConn:
    var ty: char
    var p: Slice[int]
    try:
      if not h.conn.pollFrame(ty, p): break
    except CorruptError:
      lost(h)
      return
    let a = p.a
    let b = p.b
    template pl: untyped = h.conn.inp.toOpenArray(a, b)
    case ty
    of respDirectory:
      onDirectory(h, pl)
      if not h.prefilled: prefill(h)
    of respLive: onLive(h, pl)
    of respResult: onResult(h, pl)
    of respInfo:
      h.info.set(pl)
      let iv = h.info.num("interval")
      if iv.has: h.intervalS = uint32(max(1, clampU(iv, 3600)))
      f.markDup(h)
      # a duplicate's connection is closed: stop reading it
      if not h.hasConn: return
    else: discard

proc handle*(f: Fleet, pfds: openArray[TPollfd]): bool =
  ## Handle poll results for the fds() set; true when something changed.
  for k in 0 ..< min(pfds.len, f.fdN):
    let p = pfds[k]
    if p.revents == 0: continue
    let h = f.hosts[f.fdHost[k]]
    result = true
    if h.pendFd >= 0 and p.fd == h.pendFd:
      var err: cint = 0
      var elen = SockLen(sizeof(cint))
      discard getsockopt(SocketHandle(h.pendFd), SOL_SOCKET, SO_ERROR, addr err, addr elen)
      if err != 0 or (p.revents and (POLLERR or POLLHUP or POLLNVAL)) != 0:
        failed(h)
        continue
      let fd = h.pendFd
      h.pendFd = -1
      let fl = fcntl(fd, F_GETFL)
      discard fcntl(fd, F_SETFL, fl and not O_NONBLOCK)
      established(h, fd)
      continue
    if h.hasConn and p.fd == h.conn.fd:
      var alive = true
      try: alive = h.conn.fill(0)
      except TimeoutError: continue
      if not alive:
        lost(h)
        continue
      h.lastFrameNs = monoNs()
      f.drain(h)

proc tick*(f: Fleet): bool =
  ## Timers: slow connects, silent connections, due reconnects.
  if not f.isOpen: return false
  let now = monoNs()
  for h in f.hosts:
    if h.dup: continue
    if h.pendFd >= 0 and now >= h.pendUntilNs:
      failed(h)
      result = true
    if h.hasConn:
      let quiet = max(3'u64 * uint64(h.intervalS) * 1_000_000_000'u64, 10_000_000_000'u64)
      if now > h.lastFrameNs and now - h.lastFrameNs > quiet:
        lost(h)
        result = true
    if not h.hasConn and h.pendFd < 0 and h.reconnectAtNs != 0 and now >= h.reconnectAtNs:
      h.reconnectAtNs = 0
      startConnect(h)
      result = true

proc timeoutMs*(f: Fleet): cint =
  ## Milliseconds until the next timer (capped at 1000).
  if not f.isOpen: return 1000
  let now = monoNs()
  var t = 1000'u64 * 1_000_000'u64
  for h in f.hosts:
    if h.reconnectAtNs != 0: t = min(t, (if h.reconnectAtNs > now: h.reconnectAtNs - now else: 0'u64))
    if h.pendFd >= 0: t = min(t, (if h.pendUntilNs > now: h.pendUntilNs - now else: 0'u64))
  cint(t div 1_000_000'u64 + 1)

proc gather*(f: Fleet, ms: uint64) =
  ## Headless: wait until every visible host has a live frame (or failed).
  let until = monoNs() + ms * 1_000_000'u64
  while monoNs() < until:
    var done = true
    for h in f.hosts:
      if not h.dup and not (h.have and h.filled) and h.state != sDown: done = false
    if done: break
    var pfds: array[maxHosts, TPollfd]
    let n = f.fds(pfds)
    if n == 0: break
    discard poll(addr pfds[0], Tnfds(n), 100)
    discard f.handle(pfds.toOpenArray(0, n - 1))
    # only pending-connect timeouts here: no reconnects in a dump
    let now = monoNs()
    for h in f.hosts:
      if h.pendFd >= 0 and now >= h.pendUntilNs: failed(h)

# ---------------------------------------------------------------- drawing

proc T(): ptr Theme {.inline.} = addr btheme.cur
proc st(k: Ink): Style {.inline.} = Style(fg: k)
proc titleSt(): Style = Style(fg: T().title, bold: true)
proc hiSt(): Style = Style(fg: T().hiFg, bold: true)
proc gtext(): Style = st(T().graphText)
proc warnSt(): Style = st(T().available.e)
proc pctStyle(p: float64): Style =
  if p.isNaN: st(T().inactiveFg) else: st(T().cpu.at(p / 100))

type
  Rect = object
    x, y, w, h: int
  Reg = object
    s: Screen
    r: Rect

proc put(g: Reg, x, y: int, ch: uint32, sty: Style) =
  if x >= g.r.w or y >= g.r.h:
    inc g.s.clipped
    return
  g.s.put(g.r.x + x, g.r.y + y, ch, sty)

proc text(g: Reg, x, y: int, str: string, sty: Style): int =
  if str.len == 0: return 0
  if x >= g.r.w or y >= g.r.h:
    inc g.s.clipped
    return 0
  g.s.text(g.r.x + x, g.r.y + y, str, sty, g.r.w - x)

proc textR(g: Reg, e, y: int, str: string, sty: Style) =
  let n = ulen(str)
  if n == 0 or n > e: return
  discard g.text(e - n, y, str, sty)

proc sub(g: Reg, x, y, w, h: int): Reg =
  let cx = min(x, g.r.w)
  let cy = min(y, g.r.h)
  Reg(s: g.s, r: Rect(x: g.r.x + cx, y: g.r.y + cy, w: min(w, g.r.w - cx), h: min(h, g.r.h - cy)))

proc graphAt[S](g: Reg, x, y, w, h: int, src: S, o: Opts) =
  if w <= 0 or h <= 0: return
  if x + w > g.r.w or y + h > g.r.h:
    inc g.s.clipped
    return
  graph.draw(g.s, g.r.x + x, g.r.y + y, w, h, src, o)

proc meter(g: Reg, x, w: int, pct: float64, grad: Grad) =
  if w <= 0: return
  if x + w > g.r.w or g.r.h == 0:
    inc g.s.clipped
    return
  graph.meter(g.s, g.r.x + x, g.r.y, w, pct, meterOpts(grad = grad, empty = T().meterBg))

proc frame(s: Screen, r: Rect, col: Ink) =
  let g = Reg(s: s, r: r)
  if r.w < 2 or r.h < 2: return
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

proc tagWidth(segs: openArray[Seg]): int =
  result = 2
  for sg in segs: result += ulen(sg.t)

proc tag(s: Screen, r: Rect, x, y: int, col: Ink, segs: openArray[Seg]): int =
  ## "┐text┌" in row y of r at column x; skipped when it does not fit.
  let w = tagWidth(segs)
  if x < 1 or x + w + 1 > r.w or w == 2: return 0
  let g = Reg(s: s, r: r)
  let bottom = y > 0
  g.put(x, y, (if bottom: 0x2518'u32 else: 0x2510'u32), st(col))
  var cx = x + 1
  for sg in segs: cx += g.text(cx, y, sg.t, sg.st)
  g.put(cx, y, (if bottom: 0x2514'u32 else: 0x250C'u32), st(col))
  w

proc tagR(s: Screen, r: Rect, e, y: int, col: Ink, segs: openArray[Seg]): int =
  let w = tagWidth(segs)
  if e < w + 1: return 0
  tag(s, r, e - w, y, col, segs)

proc paintTheme(s: Screen) =
  let fg = T().mainFg
  let bgk = T().mainBg
  for cl in s.back.mitems:
    if cl.st.fg.kind == ikDefault: cl.st.fg = fg
    if btheme.opts.background and cl.st.bg.kind == ikDefault: cl.st.bg = bgk

proc boxInk(i: int): Ink =
  case i mod 4
  of 0: T().cpuBox
  of 1: T().memBox
  of 2: T().netBox
  else: T().procBox

const superscript = ["¹", "²", "³", "⁴", "⁵", "⁶", "⁷", "⁸", "⁹"]

proc stateLabel(h: FHost, warn: var bool): string =
  let now = monoNs()
  warn = false
  case h.state
  of sLive:
    if h.have:
      let age = (if now > h.lastFrameNs: now - h.lastFrameNs else: 0'u64) div 1_000_000_000'u64
      if age > 2'u64 * uint64(h.intervalS):
        warn = true
        return $age & "s ago"
      return "live"
    "loading…"
  of sConnecting: "connecting…"
  of sIdle: (if h.have: "paused" else: "")
  of sDown:
    let left = if h.reconnectAtNs > now: h.reconnectAtNs - now else: 0'u64
    let secs = max(1'u64, (left + 1_000_000_000'u64 - 1) div 1_000_000_000'u64)
    warn = true
    if h.have: "lost · retrying in " & $secs & "s" else: "unreachable, retrying in " & $secs & "s"

proc meterRow(g: Reg, label: string, pct: float64, hist: ptr Hist, rightIn: string, grad: Grad) =
  let w = g.r.w
  let lw = max(ulen(label), 3) + 1
  if w < lw + 5:
    discard g.text(0, 0, label, stBold)
    g.textR(w, 0, (if pct.has: fmt0(pct) & "%" else: "n/a"), pctStyle(pct))
    return
  var right = rightIn
  if w < lw + 5 + 4 + ulen(right) + 1: right = ""
  let rw = if right.len > 0: ulen(right) + 1 else: 0
  let room = w - lw - 5 - rw
  let spark = if room >= 24: room div 3 else: 0
  let mw = max(0, room - (if spark > 0: spark + 1 else: 0))
  discard g.text(0, 0, label, stBold)
  if mw > 0: g.meter(lw, mw, pct, grad)
  g.textR(lw + mw + 5, 0, (if pct.has: fmt0(pct) & "%" else: "n/a"), pctStyle(pct))
  if spark > 0: g.graphAt(lw + mw + 6, 0, spark, 1, hist, opts(top = 100, color = cbValue, grad = grad, baseline = T().inactiveFg))
  if right.len > 0: g.textR(w, 0, right, stPlain)

proc memInks(): array[4, Ink] =
  let t = T()
  let u = t.used.e
  let cc = t.cached.e
  let comp = rgb(uint8((int(u.r8) + int(cc.r8)) div 2), uint8((int(u.g8) + int(cc.g8)) div 2),
                 uint8((int(u.b8) + int(cc.b8)) div 2))
  [u, t.available.e, comp, t.cached.m]

proc ramRow(g: Reg, d: SDir) =
  let total = d.get("mem.total")
  if total.isNaN: return
  let compName = if d.has("mem.comp"): "mem.comp" elif d.has("zram.mem"): "zram.mem" else: ""
  var v = [d.get("mem.app").orElse(0), d.get("mem.wired").orElse(0),
           (if compName.len > 0: d.get(compName).orElse(0) else: 0.0), 0.0]
  # hosts without the split: everything used is "app"
  if v[0] == 0 and v[1] == 0: v[0] = d.get("mem.used").orElse(0)
  let free = d.get("mem.free").orElse(0)
  let rest = zmax(0, total - v[0] - v[1] - v[2] - free)
  v[3] = zmin(d.get("mem.cache").orElse(rest), rest)
  let used = v[0] + v[1] + v[2]
  let pct = 100 * used / zmax(total, 1)
  let w = g.r.w
  var right = human(used * 1048576, "") & "/" & human(total * 1048576, "")
  if w < 4 + 5 + 4 + ulen(right) + 1: right = ""
  let rw = if right.len > 0: ulen(right) + 1 else: 0
  discard g.text(0, 0, "RAM", stBold)
  let bw = max(0, w - (4 + 5 + rw))
  let inks = memInks()
  if bw > 0:
    var acc = 0.0
    var drawn = 0
    for k in 0..3:
      acc += v[k]
      let upto = toIdx(round(zclamp(acc / total, 0, 1) * float64(bw)))
      while drawn < upto:
        g.put(4 + drawn, 0, 0x25A0, Style(fg: inks[k]))
        inc drawn
    while drawn < bw:
      g.put(4 + drawn, 0, 0x25A0, Style(fg: T().meterBg))
      inc drawn
  if w >= 4 + bw + 5: g.textR(4 + bw + 5, 0, fmt0(pct) & "%", pctStyle(pct))
  if right.len > 0: g.textR(w, 0, right, stPlain)

proc infoRow(g: Reg, h: FHost) =
  let d = h.dir
  var parts: seq[string]
  var rx, tx = 0.0
  var anyNet = false
  var disk = noVal
  var tmax = noVal
  for name in d.names:
    if name.startsWith("n."):
      let isRx = name.endsWith(".rx")
      if not isRx and not name.endsWith(".tx"): continue
      if name.len < 5: continue  # "n.rx": Zig slices name[2 .. len-3] unchecked
      let kind = h.info.getOr("if." & name[2 ..< name.len - 3], "")
      if kind != "ether" and kind != "wifi": continue
      let v = d.get(name)
      if v.isNaN: continue
      anyNet = true
      if isRx: rx += v * 1024 else: tx += v * 1024
    elif name.startsWith("d.") and name.endsWith(".u"):
      let u = d.get(name)
      if u.has: disk = zmax(disk.orElse(0), u)
    elif name.startsWith("t.") or (name.len > 3 and name[1] in {'0'..'9'} and name.endsWith(".t")):
      let t = d.get(name)
      if t.has and t > 0 and t < 150: tmax = zmax(tmax.orElse(0), t)
  if anyNet: parts.add "▼" & human(rx, "/s") & " ▲" & human(tx, "/s")
  if disk.has: parts.add "disk " & fmt0(disk) & "%"
  if tmax.has: parts.add "max " & fmt0(tmax) & "°C"
  let l = d.get("load1")
  if l.has: parts.add "load " & zfmt(l, 1)
  var x = 0
  for i, t in parts:
    let sep = if i > 0: 3 else: 0
    if x + sep + ulen(t) > g.r.w: continue
    if i > 0 and x > 0: x += g.text(x, 0, " · ", gtext())
    x += g.text(x, 0, t, stPlain)

proc body(inr: Reg, h: FHost) =
  let d = h.dir
  let gd = gpusOf(h.info)
  let H = inr.r.h
  let hasRam = d.has("mem.total")
  var wantGpu = min(gd.len, maxGpuRows)
  var left = H
  left = max(0, left - 1)  # cpu
  let ramOn = hasRam and left > 0
  if ramOn: dec left
  let infoOn = left > 0
  if infoOn: dec left
  wantGpu = min(wantGpu, left)
  left -= wantGpu
  var y = 0
  # spare rows: CPU history above the meters, GPU mirrored below it
  if left >= 2:
    let gh = left
    let w = inr.r.w
    let mirror = wantGpu > 0 and gh >= 4
    let upH = if mirror: gh - gh div 2 else: gh
    inr.graphAt(0, 0, w, upH, addr h.hCpu, opts(grad = T().cpu))
    if mirror: inr.graphAt(0, upH, w, gh - upH, addr h.hGpu[0], opts(grad = T().cpu, dir = dDown))
    discard inr.text(0, 0, "cpu", gtext())
    if mirror: discard inr.text(0, gh - 1, "gpu", gtext())
    y = gh
  block:
    let t = d.get("t.cpu")
    let right = if t.has: fmt0(t) & "°C" else: ""
    meterRow(inr.sub(0, y, inr.r.w, 1), "CPU", d.get("cpu"), addr h.hCpu, right, T().cpu)
    inc y
  for gi in 0 ..< wantGpu:
    let g = gd[gi]
    let pre = g.prefix
    let used = d.get(pre & "." & (if g.kind == gkAmd: "vram" else: "mem"))
    let total = d.get(pre & "." & (if g.kind == gkAmd: "vramt" else: "memt"))
    let right = if used.has and total.has and total > 0: human(used * 1048576, "") & "/" & human(total * 1048576, "") else: ""
    let label = if gd.len > 1: "GPU" & $gi else: "GPU"
    meterRow(inr.sub(0, y, inr.r.w, 1), label, d.get(pre & ".u"), addr h.hGpu[gi], right, T().cpu)
    inc y
  if ramOn:
    ramRow(inr.sub(0, y, inr.r.w, 1), d)
    inc y
  if infoOn: infoRow(inr.sub(0, y, inr.r.w, 1), h)

proc hostBox(s: Screen, r: Rect, h: FHost, i: int) =
  if r.w < 4 or r.h < 2: return
  let col = boxInk(i)
  frame(s, r, col)
  let num = if h.idx < superscript.len: superscript[h.idx] else: ""
  let name = h.label()
  let nm = ucut(name, max(0, r.w - 6))
  var x = 2
  x += tag(s, r, x, 0, col, [Seg(t: num, st: hiSt()), Seg(t: nm, st: titleSt())])
  var warn: bool
  let sl = stateLabel(h, warn)
  var pw = noVal
  if h.have: pw = powerOf(h.info, h.dir).total
  var e = r.w - 1
  if pw.has:
    let t = "↯" & wattsStr(pw)
    if e > x + ulen(t) + 4: e = max(0, e - tagR(s, r, e, 0, col, [Seg(t: t, st: st(T().available.e))]))
  # battery, as the host view shows it: BAT▼ 82% with a short meter
  if h.have:
    let bp = h.dir.get("batt")
    if bp.has:
      let charging = h.dir.get("ac").orElse(0) > 0
      let sym = if bp >= 99.5 and charging: "■" elif charging: "▲" else: "▼"
      let bt = "BAT" & sym & " " & fmt0(bp) & "%"
      let bst = if bp < 20 and not charging: warnSt() else: titleSt()
      let mw = 8
      if e > x + ulen(bt) + mw + 3 + 12:
        let w = ulen(bt) + 1 + mw + 2
        let bx = e - w
        discard tag(s, r, bx, 0, col, [Seg(t: bt, st: bst)])
        let mx = bx + 1 + ulen(bt)
        s.put(r.x + mx, r.y, 32, Style())
        graph.meter(s, r.x + mx + 1, r.y, mw, bp, meterOpts(grad = T().cpu, empty = T().meterBg, reverse = true))
        s.put(r.x + mx + 1 + mw, r.y, 0x250C, st(col))
        e = bx
      elif e > x + ulen(bt) + 4 + 12:
        e = max(0, e - tagR(s, r, e, 0, col, [Seg(t: bt, st: bst)]))
  if sl.len > 0 and e > x + ulen(sl) + 3:
    discard tagR(s, r, e, 0, col, [Seg(t: sl, st: (if warn: warnSt() else: gtext()))])
  # bottom border: CPU model
  var hasModel: bool
  let model = h.info.get("cpu", hasModel)
  if hasModel and r.h > 2 and privacy < 2:
    let mc = ucut(model, max(0, r.w - 8))
    if ulen(mc) > 4: discard tag(s, r, 2, r.h - 1, col, [Seg(t: mc, st: gtext())])
  let inr = Reg(s: s, r: r).sub(1, 1, r.w - 2, r.h - 2)
  if inr.r.w == 0 or inr.r.h == 0: return
  if not h.have:
    let msg = if sl.len > 0: sl else: "waiting…"
    let m = ucut(msg, inr.r.w)
    discard inr.text(max(0, inr.r.w - ulen(m)) div 2, inr.r.h div 2, m, (if warn: warnSt() else: gtext()))
    return
  body(inr, h)

proc draw*(f: Fleet, s: Screen, status: string) =
  ## The whole fleet view: boxes in a grid, then the footer (or `status`).
  var vis: seq[FHost]
  for h in f.hosts:
    if not h.dup: vis.add h
  let nv = vis.len
  let footer = s.h >= 12
  let availH = if footer: max(0, s.h - 1) else: s.h
  var shown = nv
  let cols =
    if nv == 0: 1
    elif s.h < 24: clamp(s.w div 32, 1, nv)
    elif nv >= 2 and (s.w >= 160 or (s.w >= 100 and availH div nv < 6)): 2
    else: 1
  var rows = (shown + cols - 1) div max(cols, 1)
  # drop hosts that do not fit (each box needs 3 rows)
  while rows > 0 and availH div rows < 3:
    shown -= min(shown, cols)
    rows = (shown + cols - 1) div cols
  var y = 0
  for ri in 0 ..< rows:
    let bh = availH div rows + (if ri < availH mod rows: 1 else: 0)
    let first = ri * cols
    let inRow = min(cols, shown - first)
    var x = 0
    for ci in 0 ..< inRow:
      let bw = s.w div inRow + (if ci < s.w mod inRow: 1 else: 0)
      hostBox(s, Rect(x: x, y: y, w: bw, h: bh), vis[first + ci], first + ci)
      x += bw
    y += bh
  if footer:
    let fy = s.h - 1
    if status.len > 0:
      discard s.text(0, fy, status, st(T().available.e), s.w)
    else:
      let more = if shown < nv: " · +" & $(nv - shown) & " not shown" else: ""
      let t = "q quits · f host view · 1-" & $max(min(f.hosts.len, 9), 1) & " open a host · " & $nv & " hosts" & more
      discard s.text(0, fy, t, stDim, s.w)
  paintTheme(s)

## `vitals` TUI: the btop-style view (default) and the classic one, history
## zoom and scrollback from the daemon's rollups, a jobs view, a fleet view,
## host switching with a per-host cache, automatic reconnection, privacy
## levels, and local sampling when no daemon runs. `--dump WxH` renders one
## frame as text for tests and screenshots.

import std/[posix, strutils, math, os, tables]
import sys, term, proto, config, graph, btheme, tuiapp, btop, tui_classic, fleet, jobsview

export tuiapp

type TuiOpts* = object
  dumpSpec*: string      ## "" or "WxH" from --dump / --dump-ansi
  dumpAnsi*: bool
  dumpZoom*: int         ## --zoom N (0 = none)
  dumpJobs*: bool        ## --jobs
  styleOverride*: string ## --style
  privacy*: int          ## --privacy (0..2)
  fleetStart*: bool      ## --fleet
  noMouse*: bool         ## --no-mouse
  dumpKeys*: string      ## --keys: keys applied before a --dump screenshot
  hasKeys*: bool
  dumpScroll*: int       ## --scroll N: card rows (fleet) or page rows (host view)

var SIGWINCH {.importc, header: "<signal.h>".}: cint

var quitFlag {.volatile.}: bool = false
var wakeFd: cint = -1

proc onSignal(sig: cint) {.noconv.} =
  if sig == SIGTERM or sig == SIGINT: quitFlag = true
  if wakeFd >= 0:
    var c = 'x'
    discard posix.write(wakeFd, addr c, 1)

# ---------------------------------------------------------------- drawing

proc draw*(app: App) =
  let s = app.scr
  s.clear()
  let tiny = if app.style == asBtop and not app.showJobs: s.w < 16 or s.h < 2 else: s.w < 20 or s.h < 5
  if tiny:
    discard s.text(0, 0, "vitals: too small", stDim, s.w)
    return
  if app.showFleet and app.fleet != nil:
    fleet.draw(app.fleet, s, app.statusMsg)
    return
  if app.showJobs:
    app.jobs.price = app.info.num("price_per_kwh")
    app.jobs.currency = app.info.getOr("currency", "$")
    let lm = app.loadingMsg()
    if lm.len > 0 and app.connecting:
      discard s.text(0, 0, app.hostName(), stBold, s.w)
      discard s.text(0, 2, lm, stDim, s.w)
      return
    # the daemon advertises job tracking with jobs=1 (Linux cgroups only);
    # only judge once the host's info has arrived
    let tracked = if not app.info.has("host"): -1 elif app.info.has("jobs"): 1 else: 0
    app.jobs.draw(s, app.hostName(), app.hasConn, tracked)
    return
  if app.style == asBtop and btop.fits(s.w, s.h):
    btop.draw(app)
    return
  drawClassic(app)

proc paintNow(app: App) =
  ## Draw and flush now (connect progress, before the event loop runs).
  if not app.tty: return
  let (w, h) = app.t.size()
  if w != app.scr.w or h != app.scr.h: app.scr.resize(w, h)
  app.draw()
  app.bytesOut += uint64(app.scr.flush(app.t.fdOut))

# ---------------------------------------------------------------- connection

proc closeConn(app: App) =
  if app.hasConn: app.conn.close()
  app.hasConn = false

proc scheduleReconnect(app: App): uint64 =
  ## Arm the next reconnection attempt; returns the wait in seconds.
  app.backoffMs = if app.backoffMs == 0: 1000'u64 else: min(app.backoffMs * 2, 10_000'u64)
  app.reconnectAtNs = monoNs() + app.backoffMs * 1_000_000'u64
  app.backoffMs div 1000

proc connLost(app: App, why: string) =
  app.closeConn()
  let wait = app.scheduleReconnect()
  app.setStatus("daemon connection " & why & "; reconnecting in " & $wait & "s (r now)")

proc awaitFrame(app: App, want: char, timeoutMs: cint, outp: var string): bool =
  ## Wait for one frame of type `want` and copy its payload. Directory, info
  ## and jobs frames received meanwhile are applied; the newest live frame
  ## is kept for after the history so it stays in time order.
  if not app.hasConn: return false
  try:
    while true:
      var ty: char
      var p: Slice[int]
      while app.conn.pollFrame(ty, p):
        if ty == want:
          outp = app.conn.inp[p]
          return true
        let a = p.a
        let b = p.b
        template pl: untyped = app.conn.inp.toOpenArray(a, b)
        case ty
        of respDirectory: app.onDirectory(pl)
        of respInfo: app.info.set(pl)
        of respJobs: app.jobs.onJobs(pl)
        of respLive: app.pendLive = app.conn.inp[p]
        of respErr: return false
        else: discard
      if not app.conn.fill(timeoutMs): return false
  except CatchableError:
    return false

proc drainFrames(app: App) =
  ## Process every buffered frame from the daemon.
  while app.hasConn:
    var ty: char
    var p: Slice[int]
    try:
      if not app.conn.pollFrame(ty, p): break
    except CorruptError:
      app.connLost("closed")  # a bad frame length: the stream cannot be resynced
      return
    let a = p.a
    let b = p.b
    template pl: untyped = app.conn.inp.toOpenArray(a, b)
    case ty
    of respDirectory: app.onDirectory(pl)
    of respLive: app.onLive(pl)
    of respInfo: app.info.set(pl)
    of respJobs: app.jobs.onJobs(pl)
    of respResult: app.onResult(pl)
    else: discard

proc prefill(app: App, restored: bool, since: int64) =
  ## Load history for every graphed series (the whole ring, or only the gap
  ## since `since` for a restored host), then seed values still missing
  ## from the newest bucket so bars show numbers at once.
  if not app.hasConn: return
  var pl: string
  if not app.awaitFrame(respInfo, 3000, pl): return
  app.info.set(pl)
  app.intervalS = uint32(clampU(app.info.num("interval").orElse(1), 3600))
  if app.intervalS == 0: app.intervalS = 1
  if app.dir.names.len == 0:
    if not app.awaitFrame(respDirectory, 3000, pl): return
    app.onDirectory(pl)
  let names = app.graphNames()
  let now = nowS()
  let iv = int64(app.intervalS)
  var start = now - histLen * iv
  if restored:
    if satSub(now, since) < iv: return
    start = max(start, since)
  var b = ""
  encodeQuery(b, start, now, uint32(iv), names)
  if not app.conn.send(b): return
  if not app.awaitFrame(respResult, 5000, pl): return
  var f: RFrame
  try: f = decodeResult(pl)
  except CorruptError: return
  let idx = indexOf(f)
  for i in 0 ..< int(f.nb):
    let look = FLook(f: addr f, idx: unsafeAddr idx, i: i)
    let d = app.derive(look)
    app.pushDerived(d)
    app.tracks.push(look)
  for di, name in app.dir.names:
    if app.dir.vals[di] != MISSING: continue
    let si = idx.getOrDefault(name, -1)
    if si < 0: continue
    let sr = addr f.series[si]
    var k = int(f.nb)
    while k > 0:
      dec k
      let bk = sr.b[k]
      if bk.n == 0: continue
      let v = float64(bk.avg) / float64(sr.scale)
      app.dir.vals[di] = satI64(round(v * float64(app.dir.scales[di])))
      app.haveData = true
      break

proc connectHost(app: App) =
  app.closeConn()
  var since: int64
  let restored = app.switchState(since)
  app.connecting = true
  app.paintNow()
  defer: app.connecting = false
  let h = app.hosts[app.hostI]
  let fd = protoConnect(h.address)
  if fd < 0:
    let wait = app.scheduleReconnect()
    if app.hostI == 0:
      discard app.startLocal()
      app.setStatus("no daemon on " & (if privacy >= 1: "this host" else: h.address) &
                    ": sampling locally, retrying in " & $wait & "s")
    else:
      if privacy >= 1:
        app.setStatus("cannot connect to " & app.hostName() & "; retrying in " & $wait & "s (r now)")
      else:
        app.setStatus("cannot connect to " & h.name & " (" & h.address & "); retrying in " & $wait & "s (r now)")
      if not app.haveData:
        app.info.set("")
        app.dir.reset(0)
    return
  app.reconnectAtNs = 0
  app.backoffMs = 0
  app.lastFrameNs = monoNs()
  app.stopLocal()
  app.conn = initConn(fd)
  app.hasConn = true
  var b = ""
  var at = frameBegin(b, reqInfo)
  frameEnd(b, at)
  at = frameBegin(b, reqSubscribe)
  frameEnd(b, at)
  discard app.conn.send(b)
  app.statusMsg = ""
  app.pendLive.setLen(0)
  app.connecting = false
  app.paintNow()
  app.prefill(restored, since)
  if app.pendLive.len > 0:
    app.onLive(app.pendLive)
    app.pendLive.setLen(0)

proc refreshZoom(app: App, width: int) =
  app.zDirty = false
  app.zLastNs = monoNs()
  app.zWidth = width
  if not app.hasConn:
    app.z.n = 0
    app.setStatus("history needs the daemon (vitals daemon)")
    return
  let span = modeSpan[ord(app.mode)]
  let stop = satSub(nowS(), app.offset)
  let start = satSub(stop, span)
  # braille graphs show two samples per cell
  let want = if app.style == asBtop: 2 * app.scr.w else: width
  let nb = max(min(want, ZCAP), 8)
  let step = uint32(max(floorDiv64(span, int64(nb)), 1))
  var b = ""
  encodeQuery(b, start, stop, step, app.graphNames())
  discard app.conn.send(b)
  # the answer arrives through drainFrames -> onResult

proc appGraphWidth(app: App): int = graphWidth(app.scr.w)

# ---------------------------------------------------------------- keys

proc toggleFleet*(app: App) =
  ## Show or leave the fleet view; its connections are open only while shown.
  if app.showFleet:
    app.showFleet = false
    if app.fleet != nil: app.fleet.close()
    app.layout.valid = false
    return
  if app.fleet == nil: app.fleet = newFleet(app.hosts)
  app.fleet.open()
  app.showFleet = true

proc nextHost(app: App) =
  if app.hosts.len < 2: return
  app.hostI = (app.hostI + 1) mod app.hosts.len
  app.connectHost()

proc prevHost(app: App) =
  if app.hosts.len < 2: return
  app.hostI = (app.hostI + app.hosts.len - 1) mod app.hosts.len
  app.connectHost()

proc zoom(app: App, dir: int) =
  app.mode = ViewMode(clamp(ord(app.mode) + dir, 0, modeSpan.len - 1))
  if app.mode == mLive: app.offset = 0
  app.zDirty = true

proc scroll(app: App, dir: int) =
  if app.mode == mLive:
    if dir > 0:
      app.mode = mH1
      app.offset = 0
      app.zDirty = true
    return
  let span = modeSpan[ord(app.mode)]
  app.offset = max(0'i64, satAdd(app.offset, (span div 2) * int64(dir)))
  app.zDirty = true

proc onKeys(app: App, keys: openArray[char]): bool =
  ## True when the screen needs a redraw.
  var i = 0
  while i < keys.len:
    let k = keys[i]
    if k == '\e' and i + 2 < keys.len and keys[i + 1] == '[':
      let a = keys[i + 2]
      i += 2
      if a == 'D': app.scroll(1)
      elif a == 'C': app.scroll(-1)
      elif a == 'Z': app.prevHost()
      else:
        inc i
        continue
      result = true
      inc i
      continue
    var handled = true
    case k
    of 'q', 'Q', '\x03': quitFlag = true
    of '\t': app.nextHost()
    of '+', '=', 'z': app.zoom(-1)
    of '-', '_', 'Z': app.zoom(1)
    of 'h': app.scroll(1)
    of 'l': app.scroll(-1)
    of 'L', 'g':
      app.mode = mLive
      app.offset = 0
    of 'j', 'J':
      app.showJobs = not app.showJobs
      app.jobs.lastReqNs = 0
    of 'r':
      app.backoffMs = 0
      app.reconnectAtNs = 0
      app.connectHost()
    of 'b', 'B':
      app.style = if app.style == asClassic: asBtop else: asClassic
      app.layout.valid = false
      if app.mode != mLive: app.zDirty = true
    of 's', 'S': app.netSync = not app.netSync
    of 'f', 'F': app.toggleFleet()
    of 'p', 'P':
      privacy = (privacy + 1) mod 3
      app.layout.valid = false
    of '1'..'9':
      let idx = ord(k) - ord('1')
      # in the fleet view a number opens that host
      if app.showFleet and idx < app.hosts.len: app.toggleFleet()
      if idx < app.hosts.len and idx != app.hostI:
        app.hostI = idx
        app.connectHost()
    else: handled = false
    if handled: result = true
    inc i

# ---------------------------------------------------------------- main loop

proc pollMs(until, now: uint64): cint =
  if until <= now: return 0
  let ms = (until - now) div 1_000_000'u64 + 1
  if ms > 1_000_000'u64: 1_000_000.cint else: cint(ms)

proc run(app: App) =
  app.t.enter()
  app.tty = true
  defer:
    app.t.leave()
    wakeFd = -1
  var pfdw: array[2, cint]
  if pipe(pfdw) == 0:
    app.wake = pfdw
    wakeFd = pfdw[1]
    var act: Sigaction
    act.sa_handler = onSignal
    discard sigemptyset(act.sa_mask)
    discard sigaction(SIGWINCH, act, nil)
    discard sigaction(SIGTERM, act, nil)
    # Ctrl-C with ISIG on: quit cleanly (the Zig TUI dies on SIGINT and
    # leaves the terminal in the alternate screen)
    discard sigaction(SIGINT, act, nil)
    discard fcntl(pfdw[1], F_SETFL, fcntl(pfdw[1], F_GETFL) or O_NONBLOCK)
    discard fcntl(pfdw[0], F_SETFD, FD_CLOEXEC)
    discard fcntl(pfdw[1], F_SETFD, FD_CLOEXEC)
  app.connectHost()
  var nextLocalNs = monoNs() + 300_000_000'u64
  var dirty = true
  var lastAgeS = 0'i64
  while not quitFlag:
    let (w, h) = app.t.size()
    if w != app.scr.w or h != app.scr.h:
      app.scr.resize(w, h)
      dirty = true
      if app.mode != mLive: app.zDirty = true
    if app.mode != mLive and (app.zDirty or monoNs() - app.zLastNs > 30_000_000_000'u64):
      app.refreshZoom(app.appGraphWidth())
    let now0 = monoNs()
    if not app.haveData and app.hasConn and not app.slowPainted and now0 > app.connectNs and
       now0 - app.connectNs > 10_000_000_000'u64:
      app.slowPainted = true
      dirty = true
    if (app.cachedAt != 0 or app.jobs.cachedAt != 0 or app.showFleet) and nowS() != lastAgeS:
      lastAgeS = nowS()
      dirty = true
    if dirty:
      app.draw()
      app.bytesOut += uint64(app.scr.flush(app.t.fdOut))
      inc app.frames
      dirty = false
    var pfds: array[3 + maxHosts, TPollfd]
    var np = 0
    pfds[0] = TPollfd(fd: 0, events: POLLIN)
    pfds[1] = TPollfd(fd: app.wake[0], events: POLLIN)
    pfds[2] = TPollfd(fd: (if app.hasConn: app.conn.fd else: -1), events: POLLIN)
    np = 3
    if app.fleet != nil: np += app.fleet.fds(pfds.toOpenArray(3, pfds.len - 1))
    var timeout: cint = 1000
    if app.fleet != nil: timeout = min(timeout, app.fleet.timeoutMs())
    if app.local != nil: timeout = pollMs(nextLocalNs, monoNs())
    if app.reconnectAtNs != 0: timeout = min(timeout, pollMs(app.reconnectAtNs, monoNs()))
    discard poll(addr pfds[0], Tnfds(np), timeout)
    # the terminal went away (hangup, closed or invalid fd): leave instead of
    # spinning on a poll that returns at once
    if (pfds[0].revents and (POLLHUP or POLLERR or POLLNVAL)) != 0 and (pfds[0].revents and POLLIN) == 0: break
    if (pfds[0].revents and POLLIN) != 0:
      var kb: array[64, char]
      let n = posix.read(0, addr kb[0], kb.len)
      if n <= 0: break
      if app.onKeys(kb.toOpenArray(0, n - 1)): dirty = true
    if (pfds[1].revents and POLLIN) != 0:
      var wb: array[64, char]
      discard posix.read(app.wake[0], addr wb[0], wb.len)
      dirty = true
    if app.fleet != nil:
      if app.fleet.handle(pfds.toOpenArray(3, np - 1)) and app.showFleet: dirty = true
      if app.fleet.tick() and app.showFleet: dirty = true
    if app.hasConn and (pfds[2].revents and (POLLIN or POLLHUP)) != 0:
      try:
        if not app.conn.fill(0):
          app.connLost("closed")
        else:
          app.lastFrameNs = monoNs()
          app.drainFrames()
      except TimeoutError: discard  # nothing new yet: the liveness check decides
      dirty = true
    # a connection that silently died sends nothing: live frames arrive every
    # interval, so give up after 3 intervals or 10 s, whichever is longer
    if app.hasConn:
      let quiet = max(3'u64 * uint64(app.intervalS) * 1_000_000_000'u64, 10_000_000_000'u64)
      let now = monoNs()
      if now > app.lastFrameNs and now - app.lastFrameNs > quiet:
        app.connLost("went silent")
        dirty = true
    if app.reconnectAtNs != 0 and monoNs() >= app.reconnectAtNs:
      app.reconnectAtNs = 0
      app.connectHost()
      dirty = true
    if app.local != nil and monoNs() >= nextLocalNs:
      app.localSample()
      nextLocalNs = monoNs() + uint64(app.intervalS) * 1_000_000_000'u64
      dirty = true
    if app.showJobs and app.hasConn: app.jobs.maybeRequest(app.conn)

# ---------------------------------------------------------------- dump

proc parseDim(s: string, v: var int): bool =
  if s.len == 0 or s.len > 9: return false
  for c in s:
    if c notin {'0'..'9'}: return false
  v = parseInt(s)
  true

proc parseDumpSize*(spec: string, w, h: var int): bool =
  ## `WxH` for --dump: at most 900x1000; 0x0 is an empty frame.
  let x = spec.find('x')
  x >= 0 and parseDim(spec[0 ..< x], w) and parseDim(spec[x + 1 .. ^1], h) and w <= 900 and h <= 1000

proc dump(app: App, spec: string, ansi: bool): bool =
  ## Render one frame as plain text (`vitals --dump 120x40`).
  var w, h: int
  if not parseDumpSize(spec, w, h):
    # Zig main caps the size too (a row must fit its line buffer); it ends
    # with an unhandled `error: BadSize` (rc 1) where this says why
    eprint("vitals: bad --dump size '" & spec & "' (want WxH)\n")
    return false
  app.scr.resize(w, h)
  if not app.showFleet: app.connectHost()
  # fleet: one live frame from every host, at most 3 s
  if app.showFleet and app.fleet != nil: app.fleet.gather(3000)
  # gather ~2 samples
  let until = monoNs() + 2_500_000_000'u64
  while not app.showFleet and monoNs() < until:
    if app.local != nil:
      app.localSample()
      sleepMs(uint64(app.intervalS) * 1000)
    elif app.hasConn:
      if app.showJobs: app.jobs.maybeRequest(app.conn)
      var alive = true
      try: alive = app.conn.fill(200)
      except TimeoutError: discard
      app.drainFrames()
      if not alive: sleepMs(50)   # closed: Zig spins here
    else:
      sleepMs(50)                 # no daemon and no local sampling: Zig spins here
  if app.mode != mLive:
    app.refreshZoom(app.appGraphWidth())
    if app.hasConn:
      let tEnd = monoNs() + 3_000_000_000'u64
      while app.z.n == 0 and app.hasConn and monoNs() < tEnd:
        var alive = true
        try: alive = app.conn.fill(200)
        except TimeoutError: discard
        app.drainFrames()
        if not alive: sleepMs(50)
  app.draw()
  var line = ""
  for y in 0 ..< h:
    line.setLen(0)
    var have = false
    var cur: Style
    for xx in 0 ..< w:
      let c = app.scr.back[y * w + xx]
      if ansi and (not have or cur != c.st):
        sgr(line, c.st)
        cur = c.st
        have = true
      discard utf8Put(line, c.ch)
    if ansi: line.add "\e[0m"
    else:
      var n = line.len
      while n > 0 and line[n - 1] == ' ': dec n
      line.setLen(n)
    outWrite(line)
    outWrite("\n")
  outWrite("----\n")
  outFlush()
  true

# ---------------------------------------------------------------- entry

proc newTuiApp*(cfg: Config): App =
  ## An App set up from the config (style, theme, hosts) without connecting.
  result = newApp(cfg)
  result.style = if cfg.style == "classic": asClassic else: asBtop
  result.memSplit = cfg.memGraphs == "split"
  result.cacheTtl = cfg.cacheTtl
  btheme.load(cfg.btopTheme)
  result.netSync = btheme.opts.netSync

proc runTui*(cfg: Config, host: string, o: TuiOpts) =
  colorMode = if o.dumpAnsi: cmTruecolor else: detectColorMode()
  privacy = clamp(o.privacy, 0, 2)
  let app = newTuiApp(cfg)
  if o.styleOverride.len > 0: app.style = if o.styleOverride == "classic": asClassic else: asBtop
  app.hosts.add Host(name: "local", address: cfg.socket)
  # a hosts entry for this machine (its tailnet address) would be a second
  # tab of the same host: the local socket already is it
  var selfName = ""
  var haveSelf = false
  for h in cfg.hosts:
    if isLocalAddr(h.address):
      selfName = h.name
      haveSelf = true
      continue
    app.hosts.add h
  if host.len > 0:
    var found = haveSelf and selfName == host
    for i, x in app.hosts:
      if x.name == host:
        app.hostI = i
        found = true
    if not found:
      app.hosts.add Host(name: host, address: host)
      app.hostI = app.hosts.len - 1
  if o.fleetStart: app.toggleFleet()
  var rc = 0
  if o.dumpSpec.len > 0:
    # Zig: @enumFromInt(--zoom) panics above 4
    if o.dumpZoom > 0: app.mode = ViewMode(min(o.dumpZoom, 4))
    if o.dumpJobs: app.showJobs = true
    if not app.dump(o.dumpSpec, o.dumpAnsi): rc = 2
  else:
    let t0 = monoNs()
    app.run()
    if existsEnv("VITALS_STATS"):
      var ru: Rusage
      discard getrusage(RUSAGE_SELF, addr ru)
      let cpuUs = (int64(ru.ru_utime.tv_sec) + int64(ru.ru_stime.tv_sec)) * 1_000_000 +
                  int64(ru.ru_utime.tv_usec) + int64(ru.ru_stime.tv_usec)
      let wallS = float64(monoNs() - t0) / 1e9
      let rssKib = when isMacos: int64(ru.ru_maxrss) div 1024 else: int64(ru.ru_maxrss)
      eprint("tui: " & zfmt(wallS, 1) & "s wall, " & $(cpuUs div 1000) & " ms CPU (" &
             zfmt(float64(cpuUs) / 1e4 / wallS, 3) & "% of a core), max RSS " & $rssKib & " KiB, " &
             $app.frames & " frames, " & $app.bytesOut & " bytes out\n")
  app.closeConn()
  app.stopLocal()
  if app.fleet != nil: app.fleet.close()
  if rc != 0: quit(rc)

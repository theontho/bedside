## `vitals` TUI: the btop-style view (default) and the classic one, history
## zoom and scrollback from the daemon's rollups, a jobs view, a fleet view,
## host switching with a per-host cache, automatic reconnection, privacy
## levels, and local sampling when no daemon runs. `--dump WxH` renders one
## frame as text for tests and screenshots.

import std/[strutils, math, os, tables]
import sys, term, proto, config, btheme, tuiapp, btop, tui_classic, fleet, jobsview, keys
when isWindows:
  import winapi
else:
  import std/posix

export tuiapp, keys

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

var quitFlag {.volatile.}: bool = false
var wakeFd: SockFd = -1
var activeTerm: ptr Term = nil
  ## the terminal set up by run (restored by the signal and crash paths)
var redrawAll {.volatile.}: bool = false
  ## set on SIGCONT: repaint every cell

proc satSubU(a, b: uint64): uint64 {.inline.} = (if a > b: a - b else: 0)

proc wakeUp() =
  if wakeFd >= 0:
    var c = 'x'
    when isWindows:
      discard wsaSend(WinSocket(wakeFd), addr c, 1, 0)
    else:
      discard posix.write(wakeFd, addr c, 1)

proc emergencyRestore*() =
  ## Leave the TUI's terminal modes (mouse reporting first) from a signal or
  ## crash path; nothing when the TUI is not running.
  if activeTerm != nil: activeTerm[].leave()

when isWindows:
  proc onCtrl(ctrlType: DWORD): WINBOOL {.stdcall.} =
    discard ctrlType
    quitFlag = true
    wakeUp()
    1

  proc installSignals() =
    discard SetConsoleCtrlHandler(onCtrl, 1)

  type WinKeyArgs = object
    keyWr: WinSocket
    wakeWr: WinSocket
    isCon: bool

  proc winKeyThread(arg: pointer): DWORD {.stdcall.} =
    let a = cast[ptr WinKeyArgs](arg)[]
    cFree(arg)
    let hi = GetStdHandle(STD_INPUT_HANDLE)
    if hi == nil or hi == INVALID_HANDLE_VALUE:
      discard wsaClose(a.keyWr)
      return 0
    if a.isCon:
      var recs: array[32, INPUT_RECORD]
      var utf8: array[128, char]
      var highSurr: uint16 = 0
      while not quitFlag:
        var n: DWORD = 0
        if ReadConsoleInputW(hi, addr recs[0], DWORD(recs.len), addr n) == 0 or n == 0:
          break
        var outN = 0
        for i in 0 ..< int(n):
          case recs[i].EventType
          of WINDOW_BUFFER_SIZE_EVENT:
            var c = 'r'
            if a.wakeWr != INVALID_SOCKET: discard wsaSend(a.wakeWr, addr c, 1, 0)
          of KEY_EVENT:
            if recs[i].bKeyDown == 0: continue
            let ch = recs[i].UnicodeChar
            if ch == 0: continue
            var cp: uint32 = 0
            if ch >= 0xD800'u16 and ch <= 0xDBFF'u16:
              highSurr = ch
              continue
            elif ch >= 0xDC00'u16 and ch <= 0xDFFF'u16 and highSurr != 0:
              cp = 0x10000'u32 + ((uint32(highSurr - 0xD800'u16) shl 10) or uint32(ch - 0xDC00'u16))
              highSurr = 0
            else:
              highSurr = 0
              cp = uint32(ch)
            let rep = max(1, int(recs[i].wRepeatCount))
            for _ in 0 ..< rep:
              if outN + 4 > utf8.len:
                if wsaSend(a.keyWr, addr utf8[0], int32(outN), 0) <= 0:
                  discard wsaClose(a.keyWr)
                  return 0
                outN = 0
              if cp < 0x80'u32:
                utf8[outN] = char(cp); inc outN
              elif cp < 0x800'u32:
                utf8[outN] = char(0xC0'u32 or (cp shr 6)); inc outN
                utf8[outN] = char(0x80'u32 or (cp and 0x3F'u32)); inc outN
              elif cp < 0x10000'u32:
                utf8[outN] = char(0xE0'u32 or (cp shr 12)); inc outN
                utf8[outN] = char(0x80'u32 or ((cp shr 6) and 0x3F'u32)); inc outN
                utf8[outN] = char(0x80'u32 or (cp and 0x3F'u32)); inc outN
              else:
                utf8[outN] = char(0xF0'u32 or (cp shr 18)); inc outN
                utf8[outN] = char(0x80'u32 or ((cp shr 12) and 0x3F'u32)); inc outN
                utf8[outN] = char(0x80'u32 or ((cp shr 6) and 0x3F'u32)); inc outN
                utf8[outN] = char(0x80'u32 or (cp and 0x3F'u32)); inc outN
          else: discard
        if outN > 0:
          if wsaSend(a.keyWr, addr utf8[0], int32(outN), 0) <= 0: break
    else:
      var buf: array[256, char]
      while not quitFlag:
        var n: DWORD = 0
        if ReadFile(hi, addr buf[0], DWORD(buf.len), addr n, nil) == 0 or n == 0: break
        if wsaSend(a.keyWr, addr buf[0], int32(n), 0) <= 0: break
    discard wsaClose(a.keyWr)
    0
else:
  var SIGWINCH {.importc, header: "<signal.h>".}: cint
  proc cRaise(sig: cint): cint {.importc: "raise", header: "<signal.h>".}
  proc cSigprocmask(how: cint, st, old: ptr Sigset): cint {.importc: "sigprocmask", header: "<signal.h>".}

  proc onSignal(sig: cint) {.noconv.} =
    if sig != SIGWINCH: quitFlag = true   # TERM, INT, HUP, QUIT
    wakeUp()

  proc retake() =
    if activeTerm != nil and not activeTerm.active: activeTerm[].enterTty(isatty(activeTerm.fdOut) != 0)
    redrawAll = true
    wakeUp()

  proc onTstp(sig: cint) {.noconv.} =
    ## ^Z: give the terminal back (mouse reporting off, main screen, the saved
    ## mode), stop as the default action would, and take it again on fg. When
    ## the stop is discarded (an orphaned process group) the terminal is taken
    ## back at once.
    if activeTerm != nil: activeTerm[].leave()
    var act: Sigaction
    act.sa_handler = SIG_DFL
    discard sigemptyset(act.sa_mask)
    discard sigaction(SIGTSTP, act, nil)
    var st: Sigset
    discard sigemptyset(st)
    discard sigaddset(st, SIGTSTP)
    discard cSigprocmask(SIG_UNBLOCK, addr st, nil)
    discard cRaise(SIGTSTP)   # stops here until fg
    act.sa_handler = onTstp
    discard sigaction(SIGTSTP, act, nil)
    retake()

  proc onCont(sig: cint) {.noconv.} =
    ## fg (also a SIGCONT after an outside SIGSTOP): repaint, and take the
    ## terminal again if it was given back.
    retake()

  proc onCrash(sig: cint) {.noconv.} =
    ## A crash: restore the terminal, then die of the same signal.
    emergencyRestore()
    var dfl: Sigaction
    dfl.sa_handler = SIG_DFL
    discard sigemptyset(dfl.sa_mask)
    discard sigaction(sig, dfl, nil)
    discard cRaise(sig)

  proc installSignals() =
    var act: Sigaction
    discard sigemptyset(act.sa_mask)
    act.sa_handler = onSignal
    for sg in [SIGWINCH, SIGTERM, SIGINT, SIGHUP, SIGQUIT]: discard sigaction(sg, act, nil)
    act.sa_handler = onTstp
    discard sigaction(SIGTSTP, act, nil)
    act.sa_handler = onCont
    discard sigaction(SIGCONT, act, nil)
    act.sa_handler = onCrash
    for sg in [SIGSEGV, SIGBUS, SIGILL, SIGFPE, SIGABRT]: discard sigaction(sg, act, nil)

# ---------------------------------------------------------------- drawing

proc draw*(app: App) =
  let s = app.scr
  s.clear()
  app.hits.clear()
  # only the btop host view has a page taller than the window
  app.vmax = 0
  app.vpage = 0
  app.procsOnScreen = false
  # the boxes drawn below ask again: none shown (classic, jobs, fleet, `o`,
  # too small) means no process or sensor requests
  app.pv.wantProcs = false
  app.pv.wantSensors = false
  let tiny = if app.style == asBtop and not app.showJobs: s.w < 16 or s.h < 2 else: s.w < 20 or s.h < 5
  if tiny:
    discard s.text(0, 0, "vitals: too small", stDim, s.w)
    return
  if app.showFleet and app.fleet != nil:
    fleet.draw(app.fleet, s, app.statusMsg, addr app.hits)
    return
  if app.showJobs:
    app.jobs.price = app.info.num("price_per_kwh")
    app.jobs.currency = app.info.getOr("currency", "$")
    app.jobs.macos = app.info.getOr("os", "") == "macos"
    let lm = app.loadingMsg()
    if lm.len > 0 and app.connecting:
      discard s.text(0, 0, app.hostName(), stBold, s.w)
      discard s.text(0, 2, lm, stDim, s.w)
      return
    # the daemon advertises job tracking with jobs=1 (Linux and macOS;
    # jobs=0: off in its config); only judge once the host's info has arrived
    var jok: bool
    let jv = app.info.get("jobs", jok)
    app.jobs.off = jok and jv == "0"
    let tracked = if not app.info.has("host"): -1 elif jok and jv == "1": 1 else: 0
    app.jobs.draw(s, app.hostName(), app.hasConn, tracked)
    # its footer, when drawn, starts with "j back"
    if s.w >= 6:
      var ok = true
      for i, ch in "j back": ok = ok and s.back[(s.h - 1) * s.w + i].ch == uint32(ord(ch))
      if ok: app.hits.add(0, s.h - 1, 6, 1, keyAct('j'))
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
    of respProcs: app.pv.onProcs(pl)
    of respSensors: app.pv.onSensors(pl)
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
  # a retry after a lost or failed connection (the status line says so):
  # keep saying it until data arrives, not a plain "loading…"
  let retry = app.statusMsg.len > 0 and app.loaded >= 0 and app.loaded == app.hostI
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
  app.awaitLive = retry
  if retry: app.setStatus("reconnected; waiting for data from " & app.hostName() & "…")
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
  # no further back than the longest retention (the 15m tier: 10 years by
  # default): beyond it there is never data
  let oldest = max(max(app.cfg.tiers.m15.retention, app.cfg.tiers.m1.retention), app.cfg.tiers.raw.retention)
  app.offset = clamp(satAdd(app.offset, (span div 2) * int64(dir)), 0'i64, max(int64(oldest), 0'i64))
  app.zDirty = true

proc panelsAvail(app: App): bool = tuiapp.panelsAvail(app)

proc nav*(app: App, n: Nav, page: bool): bool =
  ## Scrolling by keys, wheel, swipe or a "more" count. The fleet view
  ## scrolls by card rows. The host view: the process list when its box is
  ## on screen (unless `page`), else the page when it is taller than the
  ## window; at either end of the list, the page goes on (as nested scroll
  ## areas do in a browser). True when something moved.
  if app.showJobs: return false
  if app.showFleet:
    let f = app.fleet
    if f == nil: return false
    let g = f.grid
    if not g.scrolls(): return false
    let step = case n
      of navUp, navDown: 1
      of navPageUp, navPageDown: max(g.vis, 2) - 1
      of navHome, navEnd: g.rows
    let old = f.scroll
    f.scroll = case n
      of navUp, navPageUp, navHome: max(0, f.scroll - step)
      of navDown, navPageDown, navEnd: min(f.scroll + step, g.maxFirst())
    return f.scroll != old
  if not page and app.pv.wantProcs and app.procsOnScreen and n notin {navHome, navEnd}:
    let before = app.pv.scroll
    let pstep = case n
      of navUp, navDown: 1
      else: max(app.pv.visible, 2) - 1
    app.pv.scrollBy(if n in {navUp, navPageUp}: -pstep else: pstep)
    if app.pv.scroll != before or app.vmax == 0: return true
  if app.vmax == 0: return false
  let step = case n
    of navUp, navDown: 1
    of navPageUp, navPageDown: max(app.vpage, 2) - 1
    of navHome, navEnd: app.vmax
  let old = app.vscroll
  app.vscroll = case n
    of navUp, navPageUp, navHome: max(0, app.vscroll - step)
    of navDown, navPageDown, navEnd: min(app.vscroll + step, app.vmax)
  app.vscroll != old

proc onSequence(app: App, key: TermKey): bool =
  ## Arrows, shift-tab, page keys and Home/End; every other complete
  ## sequence (F1, F2, modified arrows, ...) is ignored rather than read as
  ## its bytes.
  let a = key.final
  let params = if key.kind == kCsi: key.params else: ""
  if params.len == 0:
    case a
    of 'D': app.scroll(1)
    of 'C': app.scroll(-1)
    of 'Z':
      if key.kind == kCsi: app.prevHost() else: return false
    of 'A': return app.nav(navUp, false)
    of 'B': return app.nav(navDown, false)
    of 'H': return app.nav(navHome, true)
    of 'F': return app.nav(navEnd, true)
    else: return false
    return true
  if key.kind != kCsi: return false
  # shift+arrows and shift+PgUp/PgDn: the page, never the process list
  if params == "1;2" and a in {'A', 'B'}: return app.nav((if a == 'A': navUp else: navDown), true)
  if a != '~': return false
  case params
  of "5": app.nav(navPageUp, false)
  of "6": app.nav(navPageDown, false)
  of "5;2": app.nav(navPageUp, true)
  of "6;2": app.nav(navPageDown, true)
  of "1", "7": app.nav(navHome, true)
  of "4", "8": app.nav(navEnd, true)
  else: false

proc onKeys*(app: App, keysIn: openArray[char]): bool

proc act*(app: App, a: Act): bool =
  ## A click on a target: the key it stands for, the host, or scrolling.
  case a.kind
  of akKey: app.onKeys([a.key])
  of akHost:
    if a.host >= app.hosts.len: return false
    # as its number key does in the fleet view
    if app.showFleet: app.toggleFleet()
    if a.host != app.hostI:
      app.hostI = a.host
      app.connectHost()
    true
  of akNav: app.nav(a.nav, true)
  of akProcs: false

proc dragBy(app: App, d: int): bool =
  ## Drag scrolling: the fleet by whole card rows, the page or the process
  ## list (when the drag started on it) by lines.
  if app.showFleet:
    let f = app.fleet
    if f == nil: return false
    app.pressAcc += d
    let rh = max(f.grid.rowH(0), 1)
    var moved = false
    while app.pressAcc >= rh:
      moved = app.nav(navDown, false) or moved
      app.pressAcc -= rh
    while app.pressAcc <= -rh:
      moved = app.nav(navUp, false) or moved
      app.pressAcc += rh
    return moved
  let onProcs = app.pressHasTarget and app.pressTarget.kind == akProcs
  var moved = false
  for _ in 0 ..< abs(d): moved = app.nav((if d > 0: navDown else: navUp), not onProcs) or moved
  moved

proc onMouse*(app: App, m: Mouse): bool =
  ## Wheel (and phone swipes, which arrive as wheel events): over the
  ## process list it scrolls the list, elsewhere the page or the fleet. A
  ## left click acts on release where it was pressed; a press that moves is
  ## a drag, which scrolls like a swipe (finger up = down).
  case m.ev
  of meWheelUp, meWheelDown:
    let up = m.ev == meWheelUp
    if app.showFleet: return app.nav((if up: navUp else: navDown), false)
    var over: Act
    let onProcs = app.hits.at(m.x, m.y, over) and over.kind == akProcs
    var moved = false
    for _ in 0 ..< wheelLines:
      if app.nav((if up: navUp else: navDown), not onProcs): moved = true
    moved
  of mePress:
    if m.button != 0: return false
    app.pressed = true
    app.pressX = m.x
    app.pressY = m.y
    app.pressLastY = m.y
    app.pressMoved = false
    app.pressAcc = 0
    app.pressHasTarget = app.hits.at(m.x, m.y, app.pressTarget)
    false
  of meDrag:
    if not app.pressed: return false
    if m.button != 0 or m.y == app.pressLastY: return false
    let d = app.pressLastY - m.y
    app.pressLastY = m.y
    app.pressMoved = true
    app.dragBy(d)
  of meRelease:
    if not app.pressed: return false
    app.pressed = false
    if app.pressMoved: return false
    # a click: pressed and released on the same target
    if not app.pressHasTarget: return false
    var r: Act
    if not app.hits.at(m.x, m.y, r): return false
    if app.pressTarget != r: return false
    app.act(app.pressTarget)
  of meMove, meOther: false

proc onKeys*(app: App, keysIn: openArray[char]): bool =
  ## True when the screen needs a redraw.
  var keys: string
  # a lone ESC held from a read long ago was typed: drop it, so the next key
  # is not read as alt+key
  if app.keyPend.len == 1 and satSubU(monoNs(), app.keyPendNs) > escJoinNs: app.keyPend.setLen(0)
  # a sequence cut by the previous read comes first
  if app.keyPend.len > 0:
    let n = min(keysIn.len, keyPendMax + readMax - app.keyPend.len)
    keys = app.keyPend
    for j in 0 ..< n: keys.add keysIn[j]
    app.keyPend.setLen(0)
  else:
    keys = newString(keysIn.len)
    for j, c in keysIn: keys[j] = c
  var i = 0
  var changed = false
  while i < keys.len:
    # a read that ends in ESC may have cut a sequence (a burst of wheel
    # reports): keep the ESC for the next read, which joins it if it comes
    # at once (a typed ESC does nothing either way)
    if keys[i] == '\e' and i + 1 == keys.len:
      app.keyPend = "\e"
      app.keyPendNs = monoNs()
      break
    var plen: int
    let pk = parseKey(keys.toOpenArray(i, keys.len - 1), plen)
    case pk.kind
    of kByte: discard
    of kMouse:
      i += plen
      if app.onMouse(pk.mouse): changed = true
      continue
    of kIncomplete:
      # wait for the rest (terminals write a sequence at once, so this is a
      # read boundary, not a typed ESC)
      if plen <= keyPendMax: app.keyPend = keys[i ..< i + plen]
      break
    of kIgnored:
      i += plen
      continue
    of kCsi, kSs3:
      i += plen
      if app.onSequence(pk): changed = true
      continue
    let k = pk.b
    i += plen
    # process box sort keys (only those the host offers, only while shown)
    if app.pv.wantProcs and not app.showJobs and not app.showFleet and app.pv.onKey(k, app.info):
      changed = true
      continue
    case k
    of 'q', 'Q', '\x03': quitFlag = true
    of '\t': app.nextHost()
    # + zooms in (shorter span), - zooms out (longer span)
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
    of 'o', 'O':
      if app.style != asBtop or not app.panelsAvail(): continue
      app.panelsFlip = not app.panelsFlip
      app.pv.scroll = 0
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
    else: continue
    changed = true
  changed

# ---------------------------------------------------------------- main loop

proc pollMs(until, now: uint64): cint =
  if until <= now: return 0
  let ms = (until - now) div 1_000_000'u64 + 1
  if ms > 1_000_000'u64: 1_000_000.cint else: cint(ms)

proc run(app: App) =
  app.t.enter()
  app.tty = true
  activeTerm = addr app.t
  when isWindows:
    var keyRd: SockFd = -1
    var keyTh: HANDLE = nil
  defer:
    activeTerm = nil
    app.t.leave()
    wakeFd = -1
    when isWindows:
      if keyRd >= 0: closeSock(keyRd)
      if app.wake[0] >= 0: closeSock(app.wake[0])
      if app.wake[1] >= 0: closeSock(app.wake[1])
      app.wake = [SockFd(-1), SockFd(-1)]
      if keyTh != nil: discard CloseHandle(keyTh)
  when isWindows:
    let (wr0, ww0) = tcpPair()
    if wr0 >= 0 and ww0 >= 0:
      app.wake = [SockFd(wr0), SockFd(ww0)]
      wakeFd = SockFd(ww0)
      var nb: DWORD = 1
      discard wsaIoctl(WinSocket(ww0), FIONBIO, addr nb)
    let (kr, kw) = tcpPair()
    if kr >= 0 and kw >= 0:
      keyRd = SockFd(kr)
      let args = cast[ptr WinKeyArgs](cCalloc(1, csize_t(sizeof(WinKeyArgs))))
      args.keyWr = WinSocket(kw)
      args.wakeWr = (if wakeFd >= 0: WinSocket(wakeFd) else: INVALID_SOCKET)
      args.isCon = isTty(0)
      keyTh = CreateThread(nil, 65536, winKeyThread, args, 0, nil)
      if keyTh == nil:
        cFree(args)
        discard wsaClose(WinSocket(kw))
        closeSock(keyRd)
        keyRd = -1
  else:
    var pfdw: array[2, cint]
    if pipe(pfdw) == 0:
      app.wake = pfdw
      wakeFd = pfdw[1]
      discard fcntl(pfdw[1], F_SETFL, fcntl(pfdw[1], F_GETFL) or O_NONBLOCK)
      discard fcntl(pfdw[0], F_SETFD, FD_CLOEXEC)
      discard fcntl(pfdw[1], F_SETFD, FD_CLOEXEC)
  installSignals()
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
    if redrawAll:
      # back from ^Z: the terminal was in another state meanwhile
      redrawAll = false
      app.scr.full = true
      dirty = true
    if dirty:
      app.draw()
      app.bytesOut += uint64(app.scr.flush(app.t.fdOut))
      inc app.frames
      dirty = false
    # ask for what the frame just drawn shows (the drawing decides which
    # boxes are on screen) before waiting: right after connecting the
    # daemon's cached process scan and sensors then arrive at once instead
    # of after the next live sample, up to a second later
    if app.showJobs and app.hasConn: app.jobs.maybeRequest(app.conn)
    if not app.showJobs and not app.showFleet and app.hasConn:
      app.pv.maybeRequest(app.conn, app.info, app.intervalS)
    var pfds: array[3 + maxHosts, PollFd]
    var np = 0
    let inFd = when isWindows: keyRd else: SockFd(0)
    pfds[0] = makePollFd(inFd, pollIn)
    pfds[1] = makePollFd(app.wake[0], pollIn)
    pfds[2] = makePollFd((if app.hasConn: app.conn.fd else: SockFd(-1)), pollIn)
    np = 3
    if app.fleet != nil: np += app.fleet.fds(pfds.toOpenArray(3, pfds.len - 1))
    var timeout: cint = 1000
    if app.fleet != nil: timeout = min(timeout, app.fleet.timeoutMs())
    if app.local != nil: timeout = pollMs(nextLocalNs, monoNs())
    if app.reconnectAtNs != 0: timeout = min(timeout, pollMs(app.reconnectAtNs, monoNs()))
    discard pollFds(addr pfds[0], np, timeout)
    # the terminal went away (hangup, closed or invalid fd): leave instead of
    # spinning on a poll that returns at once
    if inFd >= 0 and (pfds[0].revents and (pollHup or pollErr or pollNval)) != 0 and (pfds[0].revents and pollIn) == 0: break
    if inFd >= 0 and (pfds[0].revents and pollIn) != 0:
      var kb: array[readMax, char]
      when isWindows:
        let n = wsaRecv(WinSocket(inFd), addr kb[0], int32(kb.len), 0)
        if n <= 0: break
      else:
        let n = posix.read(0, addr kb[0], kb.len)
        if n < 0 and errno == EINTR: continue   # ^Z and back, a resize
        if n <= 0: break
      if app.onKeys(kb.toOpenArray(0, int(n) - 1)): dirty = true
    if app.wake[0] >= 0 and (pfds[1].revents and pollIn) != 0:
      var wb: array[64, char]
      when isWindows:
        discard wsaRecv(WinSocket(app.wake[0]), addr wb[0], int32(wb.len), 0)
      else:
        discard posix.read(app.wake[0], addr wb[0], wb.len)
      dirty = true
    if app.fleet != nil:
      if app.fleet.handle(pfds.toOpenArray(3, np - 1)) and app.showFleet: dirty = true
      if app.fleet.tick() and app.showFleet: dirty = true
    if app.hasConn and app.conn.broken:
      app.connLost("closed")
      dirty = true
    if app.hasConn and (pfds[2].revents and (pollIn or pollHup)) != 0:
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

proc dump(app: App, spec: string, ansi: bool, o: TuiOpts): bool =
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
  # --scroll N: card rows (fleet) or page rows (host view) scrolled
  if o.dumpScroll > 0:
    if app.showFleet:
      if app.fleet != nil: app.fleet.scroll = o.dumpScroll
    else: app.vscroll = o.dumpScroll
    app.draw()
  # --keys: keys pressed before the screenshot (o, sort keys, arrows, mouse
  # reports such as "\e[<65;10;5M" for a wheel step down)
  if o.hasKeys:
    let ks = o.dumpKeys
    var i = 0
    while i < ks.len:
      var n: int
      discard parseKey(ks.toOpenArray(i, ks.len - 1), n)
      discard app.onKeys(ks.toOpenArray(i, i + n - 1))
      app.draw()
      i += n
  # the process and sensors boxes ask once they are on screen
  if not app.showFleet and not app.showJobs and (app.pv.wantProcs or app.pv.wantSensors):
    if app.local != nil:
      app.localPanels()
      if app.pv.wantProcs:
        sleepMs(1000)   # a second scan: rates
        app.localPanels()
    elif app.hasConn:
      app.pv.maybeRequest(app.conn, app.info, app.intervalS)
      let tEnd = monoNs() + 4_000_000_000'u64
      while monoNs() < tEnd and app.hasConn and
            ((app.pv.wantProcs and supportsProcs(app.info) and (not app.pv.haveProcs or app.pv.hdr.window == 0)) or
             (app.pv.wantSensors and supportsSensors(app.info) and not app.pv.haveSensors)):
        var alive = true
        try: alive = app.conn.fill(200)
        except TimeoutError: discard   # keep waiting
        except CatchableError: alive = false
        if not alive: break
        app.drainFrames()
        app.pv.maybeRequest(app.conn, app.info, app.intervalS)   # rates: a second answer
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
  app.t.mouse = cfg.mouse and not o.noMouse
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
    if not app.dump(o.dumpSpec, o.dumpAnsi, o): rc = 2
  else:
    let t0 = monoNs()
    app.run()
    if existsEnv("VITALS_STATS"):
      let cpuUs = procCpuUs()
      let wallS = float64(monoNs() - t0) / 1e9
      let rssKib = procMaxRssKib()
      eprint("tui: " & zfmt(wallS, 1) & "s wall, " & $(cpuUs div 1000) & " ms CPU (" &
             zfmt(float64(cpuUs) / 1e4 / wallS, 3) & "% of a core), max RSS " & $rssKib & " KiB, " &
             $app.frames & " frames, " & $app.bytesOut & " bytes out\n")
  app.closeConn()
  app.stopLocal()
  if app.fleet != nil: app.fleet.close()
  if rc != 0: quit(rc)

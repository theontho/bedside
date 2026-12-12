## TUI application state (tui.zig's App): the shown host's directory, info
## and history rings, zoom buckets, the per-host cache, and the derived
## values the views draw. Connection handling and the event loop are in
## tui.nim; the views are btop.nim, tui_classic.nim, fleet.nim, jobsview.nim.

import std/[strutils, tables, math]
import sys, term, proto, series, config, graph, tuidata, jobsview, fleet, tuilocal, hits, panelstate
from procs import keysText

export tuidata, hits, panelstate

const
  ZCAP* = 2048
  maxCached* = 10
  modeSpan* = [0'i64, 3600, 86400, 7 * 86400, 30 * 86400]
  modeName* = ["live", "1h", "1d", "1w", "1mo"]

type
  AppStyle* = enum asClassic, asBtop
  ViewMode* = enum mLive, mH1, mD1, mW1, mMo1

  Tracks* = object
    ## Per-series history for the btop view (cores, memory parts, disk busy,
    ## temperatures): a live ring and zoom buckets per wanted directory name.
    names*: seq[string]
    hist*: seq[Hist]
    z*: seq[seq[float32]]
    map*: Table[string, int]

  Derived* = object
    cpu*: float64
    gpu*: array[maxGpus, float64]
    watts*, ram*, rx*, tx*: float64

  LayoutKey* = object
    w*, h*, host*, np*, ng*: int
    style*: int

  Layout* = object
    ## Sticky classic panel layout (see tui_classic.plan).
    valid*: bool
    key*: LayoutKey
    gh*: int
    side*: array[16, int]

  ZoomData* = object
    n*: int
    cpu*: array[ZCAP, float32]
    gpu*: array[maxGpus, array[ZCAP, float32]]
    watts*, ram*, rx*, tx*: array[ZCAP, float32]
    kwh*: float64
    start*, stop*: int64
    tier*: string

  HostCache = ref object
    saved, lastT: int64
    intervalS: uint32
    dir: SDir
    info: Info
    tracks: Tracks
    hCpu: Hist
    hGpu: array[maxGpus, Hist]
    hWatts, hRam, hRx, hTx: Hist
    jobs: string

  App* = ref object
    cfg*: Config
    scr*: Screen
    t*: Term
    dir*: SDir
    info*: Info
    local*: LocalSrc
    hasConn*: bool
    conn*: Conn
    hosts*: seq[Host]
    hostI*: int
    hCpu*: Hist
    hGpu*: array[maxGpus, Hist]
    hWatts*, hRam*, hRx*, hTx*: Hist
    mode*: ViewMode
    offset*: int64          ## seconds back from now (scrollback)
    z*: ZoomData
    zDirty*: bool
    zLastNs*: uint64
    zWidth*: int
    lastT*: int64
    statusMsg*: string
    showJobs*: bool
    memSplit*: bool         ## btop memory box: one graph per kind
    jobs*: View
    intervalS*: uint32
    wake*: array[2, SockFd]
    frames*, bytesOut*: uint64
    layout*: Layout
    style*: AppStyle
    tracks*: Tracks
    netSync*: bool          ## btop net graph: one scale for down and up
    narrow*: bool           ## single-column classic layout this frame
    cache: array[maxCached, HostCache]
    loaded*: int            ## host whose state is loaded (-1 before the first connect)
    cacheTtl*: int64
    haveData*: bool         ## values for the loaded host have arrived
    cachedAt*: int64        ## shown values come from the host cache, saved then
    connecting*: bool
    connectNs*: uint64
    reconnectAtNs*, backoffMs*, lastFrameNs*: uint64
    tty*, slowPainted*: bool
    pendLive*: string       ## live frame received while waiting for the prefill
    fleet*: Fleet
    showFleet*: bool
    keyPend*: string        ## an escape sequence cut at the end of a read
    keyPendNs*: uint64      ## when a lone ESC at the end of a read was held back
    awaitLive*: bool        ## status says "reconnected; waiting for data" until a live frame
    pv*: PanelState         ## process and sensors boxes (btop view)
    panelsFlip*: bool       ## `o`: the boxes off where on by default, on where off
    hits*: Hits             ## clickable areas of the last frame
    vscroll*, vmax*, vpage*: int   ## host view page taller than the window
    vscr*: Screen           ## the tall page is drawn here, then its rows copied
    procsOnScreen*: bool    ## the process box has rows on screen this frame
    pressed*: bool          ## a left-button press: click on release, drag if it moved
    pressX*, pressY*, pressLastY*, pressAcc*: int
    pressMoved*: bool
    pressTarget*: Act
    pressHasTarget*: bool

proc newApp*(cfg: Config): App =
  App(cfg: cfg, scr: newScreen(), vscr: newScreen(), t: initTerm(), dir: newDir(), jobs: newView(), intervalS: 1,
      wake: [SockFd(-1), SockFd(-1)], loaded: -1, cacheTtl: 900, zDirty: true, style: asBtop, pv: initPanelState(),
      hits: initHits())

# ---------------------------------------------------------------- tracks

proc wanted*(name: string): bool =
  let digit1 = name.len > 2 and name[1] in {'0'..'9'}
  if name.startsWith("c.") and name.len > 2 and name[2] in {'0'..'9'}: return true
  if name.startsWith("d.") and name.endsWith(".u"): return true
  if name.startsWith("t.c.") or name == "t.cpu": return true
  if digit1 and name[0] in {'g', 'm'} and name.endsWith(".t"): return true
  if digit1 and name[0] in {'g', 'a', 'm'} and
     (name.endsWith(".mem") or name.endsWith(".vram") or name.endsWith(".gtt")): return true
  name in ["mem.used", "mem.avail", "mem.cache", "mem.free", "mem.app", "mem.wired", "mem.comp", "zram.mem", "swap.used"]

proc clear*(t: var Tracks) =
  t.names.setLen(0)
  t.hist.setLen(0)
  t.z.setLen(0)
  t.map.clear()

proc sync*(t: var Tracks, names: openArray[string]) =
  ## Add tracks for wanted names new in the directory.
  for name in names:
    if not wanted(name) or t.map.hasKey(name): continue
    t.names.add name
    t.hist.add Hist()
    t.z.add @[]
    t.map[name] = t.names.len - 1

proc push*[L](t: var Tracks, look: L) =
  for i in 0 ..< t.names.len: t.hist[i].push(look.get(t.names[i]))

proc find*(t: Tracks, name: string): int = t.map.getOrDefault(name, -1)

# ---------------------------------------------------------------- host cache

proc freeCached(app: App, i: int) = app.cache[i] = nil

proc saveHost(app: App) =
  ## Move the loaded host's state into the cache, leaving the app empty.
  let i = app.loaded
  if i < 0: return
  app.loaded = -1
  if i >= maxCached or app.dir.names.len == 0: return
  app.cache[i] = HostCache(saved: nowS(), lastT: app.lastT, intervalS: app.intervalS, dir: app.dir,
                           info: app.info, tracks: move app.tracks, hCpu: app.hCpu, hGpu: app.hGpu,
                           hWatts: app.hWatts, hRam: app.hRam, hRx: app.hRx, hTx: app.hTx,
                           jobs: move app.jobs.raw)
  app.jobs.raw = ""
  app.dir = newDir()
  app.tracks = Tracks()

proc restoreHost(app: App, i: int, saved: var int64): bool =
  ## Restore host i from the cache if it is younger than the TTL.
  if i < 0 or i >= maxCached: return false
  let hc = app.cache[i]
  if hc == nil: return false
  if nowS() - hc.saved > app.cacheTtl:
    app.freeCached(i)
    return false
  app.dir = hc.dir
  app.tracks = move hc.tracks
  app.info = hc.info
  app.lastT = hc.lastT
  app.intervalS = hc.intervalS
  app.hCpu = hc.hCpu
  app.hGpu = hc.hGpu
  app.hWatts = hc.hWatts
  app.hRam = hc.hRam
  app.hRx = hc.hRx
  app.hTx = hc.hTx
  saved = hc.saved
  if hc.jobs.len > 0: app.jobs.restore(hc.jobs, saved)
  app.cache[i] = nil
  true

proc switchState*(app: App, since: var int64): bool =
  ## Swap the shown state to hostI: save the old host's, then restore the
  ## new one's from the cache (marked cached) or start empty (loading).
  ## True (with the snapshot's time) when restored.
  app.saveHost()
  app.jobs.reset()
  app.pv.reset()
  let restored = app.restoreHost(app.hostI, since)
  app.cachedAt = if restored: since else: 0
  if not restored:
    app.hCpu.clear()
    for h in app.hGpu.mitems: h.clear()
    app.hWatts.clear()
    app.hRx.clear()
    app.hTx.clear()
    app.hRam.clear()
    app.tracks.clear()
    app.dir.reset(0)
    app.info.set("")
    app.lastT = 0
  app.loaded = app.hostI
  app.zDirty = true
  app.haveData = restored
  app.connectNs = monoNs()
  app.slowPainted = false
  app.statusMsg = ""
  restored

const statusMax* = 512
  ## Bytes kept of a status line message: a longer one keeps its first
  ## statusMax - 3 bytes (cut on a character boundary) and "…".

proc setStatus*(app: App, msg: string) =
  ## Cut, not dropped (Zig fmtCut into a 512-byte buffer): "cannot connect
  ## to …" must show for a long address.
  app.statusMsg = cutText(msg, statusMax)

# ---------------------------------------------------------------- derivations

proc gpus*(app: App): seq[GpuDesc] = gpusOf(app.info)

proc ifaceKind*(app: App, name: string): string =
  if name.len + 3 > 64: return ""
  app.info.getOr("if." & name, "")

proc power*[L](app: App, look: L): Power = powerOf(app.info, look)

proc derive*[L](app: App, look: L): Derived =
  ## Derived values from a lookup (current values or one history bucket).
  var d = Derived(cpu: look.get("cpu"), watts: noVal, ram: noVal, rx: noVal, tx: noVal)
  for g in d.gpu.mitems: g = noVal
  let u = look.get("mem.used")
  let t = look.get("mem.total")
  if u.has and t.has and t > 0: d.ram = 100 * u / t
  let gd = app.gpus()
  for i, g in gd: d.gpu[i] = look.get(g.prefix & ".u")
  d.watts = app.power(look).total
  var rx, tx = 0.0
  var anyNet = false
  for name in app.dir.names:
    if not name.startsWith("n."): continue
    let isRx = name.endsWith(".rx")
    if not isRx and not name.endsWith(".tx"): continue
    let kind = app.ifaceKind(midName(name, 2, 3))
    if kind != "ether" and kind != "wifi": continue
    let v = look.get(name)
    if v.isNaN: continue
    anyNet = true
    if isRx: rx += v * 1024 else: tx += v * 1024
  if anyNet:
    d.rx = rx
    d.tx = tx
  d

proc pushDerived*(app: App, d: Derived) =
  app.hCpu.push(d.cpu)
  for i in 0 ..< maxGpus: app.hGpu[i].push(d.gpu[i])
  app.hWatts.push(d.watts)
  app.hRam.push(d.ram)
  app.hRx.push(d.rx)
  app.hTx.push(d.tx)

proc pushHist*(app: App) =
  let d = app.derive(app.dir)
  app.pushDerived(d)
  app.tracks.push(app.dir)

proc graphNames*(app: App): seq[string] =
  ## Names of the underlying series needed for graphs (history queries).
  const cap = 512
  result = @["cpu", "mem.used", "mem.total", "p.pkg", "p.core", "p.apu", "p.apu.cpu", "p.apu.soc", "p.apu.gfx",
             "p.sys", "p.cpu", "p.gpu", "p.ane", "p.dram", "p.display", "p.wall"]
  for name in app.dir.names:
    if result.len + 1 >= cap: break
    let isGpu = name.len > 2 and name[0] in {'g', 'a', 'm'} and name[1] in {'0'..'9'} and
                (name.endsWith(".u") or name.endsWith(".pw"))
    let isNet = name.startsWith("n.") and (name.endsWith(".rx") or name.endsWith(".tx"))
    if isGpu or isNet: result.add name
  for name in app.tracks.names:
    if result.len >= cap: break
    result.add name

# ---------------------------------------------------------------- frames

proc onDirectory*(app: App, p: openArray[char]) =
  var r = initReader(p)
  var n: int
  try:
    discard r.u32()
    n = int(r.u16())
  except CorruptError: return
  # the same directory again (resubscribe, restored host): keep values
  if n == app.dir.names.len and n > 0:
    var r2 = r
    var same = true
    try:
      for i in 0 ..< n:
        let name = r2.str16()
        let scale = r2.u32()
        if name != app.dir.names[i] or (if scale == 0: 1'u32 else: scale) != app.dir.scales[i]:
          same = false
          break
    except CorruptError: same = false
    if same:
      app.tracks.sync(app.dir.names)
      return
  app.dir.reset(n)
  for i in 0 ..< n:
    var name: string
    var scale: uint32
    try:
      name = r.str16()
      scale = r.u32()
    except CorruptError:
      app.dir.truncate(i)  # truncated: keep what arrived (Zig leaves the rest undefined)
      break
    app.dir.set(i, name, scale)
  app.tracks.sync(app.dir.names)

proc onLive*(app: App, p: openArray[char]) =
  var r = initReader(p)
  try:
    let t = r.i64()
    let n = int(r.u16())
    for i in 0 ..< n:
      let v = r.i32()
      if i < app.dir.vals.len: app.dir.vals[i] = (if v == NONE: MISSING else: int64(v))
    app.lastT = t
  except CorruptError: return
  app.haveData = true
  app.cachedAt = 0
  if app.awaitLive:
    app.awaitLive = false
    app.statusMsg = ""
  app.pushHist()

proc onResult*(app: App, payload: openArray[char]) =
  var f: RFrame
  try: f = decodeResult(payload)
  except CorruptError: return
  let idx = indexOf(f)
  let n = min(int(f.nb), ZCAP)
  app.z.n = n
  app.z.start = f.start
  # a hostile start near i64 max must not overflow (Zig panics)
  app.z.stop = satAdd(f.start, satMul(int64(f.nb), int64(f.step)))
  app.z.tier = f.tier[0 ..< min(f.tier.len, 8)]
  var kwh = 0.0
  for i in 0 ..< n:
    let look = FLook(f: addr f, idx: unsafeAddr idx, i: i)
    let d = app.derive(look)
    template f32(x: float64): float32 = (if x.isNaN: NaN.float32 else: float32(x))
    app.z.cpu[i] = f32(d.cpu)
    for g in 0 ..< maxGpus: app.z.gpu[g][i] = f32(d.gpu[g])
    app.z.watts[i] = f32(d.watts)
    app.z.rx[i] = f32(d.rx)
    app.z.tx[i] = f32(d.tx)
    app.z.ram[i] = f32(d.ram)
    if d.watts.has: kwh += d.watts * float64(f.step) / 3.6e6
  app.z.kwh = kwh
  for k in 0 ..< app.tracks.names.len:
    app.tracks.z[k].setLen(0)
    let si = idx.getOrDefault(app.tracks.names[k], -1)
    if si < 0: continue
    let sr = addr f.series[si]
    var outp = newSeq[float32](n)
    for i in 0 ..< n:
      let bk = sr.b[i]
      outp[i] = if bk.n == 0: NaN.float32
                else: float32(float64(bk.avg) / float64(if sr.scale == 0: 1'u32 else: sr.scale))
    app.tracks.z[k] = outp

# ---------------------------------------------------------------- local sampling

proc startLocal*(app: App): bool =
  if app.local != nil: return true
  let l = newLocal()
  if l == nil: return false
  app.local = l
  app.intervalS = app.cfg.interval
  var ib = "host=" & hostnameShort() & "\nsource=local\n"
  discard l.sampleNow()
  ib.add l.infoText()
  ib.add "procs=" & l.procs.keysText() & "\n"
  if app.cfg.hasPrice:
    ib.add "price_per_kwh=" & zfmt(app.cfg.pricePerKwh) & "\ncurrency=" & app.cfg.currency & "\n"
  ib.add "baseline_watts=" & zfmt(app.cfg.baselineWatts) & "\npsu_efficiency=" & zfmt(app.cfg.psuEfficiency) & "\n"
  app.info.set(ib)
  true

proc stopLocal*(app: App) =
  if app.local == nil: return
  app.local.close()
  app.local = nil

proc localPanels*(app: App) =
  ## Standalone mode: the process and sensors boxes from in-process readers.
  let l = app.local
  if l == nil: return
  if not app.pv.wantProcs and not app.pv.wantSensors: return
  var cpuW = app.dir.get("p.pkg")
  if cpuW.isNaN: cpuW = app.dir.get("p.apu.cpu")
  l.refreshPanels(app.pv, cpuW)

proc localSample*(app: App) =
  let l = app.local
  if l == nil: return
  if not l.sampleNow(): return
  if app.dir.names.len != l.reg.count:
    app.dir.reset(l.reg.count)
    for i, s in l.reg.list: app.dir.set(i, s.name, s.scale)
    app.tracks.sync(app.dir.names)
  for i, v in l.sample.vals:
    if i < app.dir.vals.len: app.dir.vals[i] = v
  app.haveData = true
  app.lastT = l.sample.t
  app.pushHist()
  app.localPanels()

# ---------------------------------------------------------------- labels

proc zoomed*(app: App): bool = app.mode != mLive and app.z.n > 0

proc lastZ*(v: openArray[float32]): float64 =
  var i = v.len
  while i > 0:
    dec i
    if not v[i].isNaN: return float64(v[i])
  noVal

proc hostName*(app: App): string =
  masked(1, "host ", app.hostI + 1, app.info.getOr("host", app.hosts[app.hostI].name))

proc cpuModel*(app: App): string =
  ## The CPU model, or "CPU" at privacy 2.
  if privacy >= 2: "CPU" else: app.info.getOr("cpu", "CPU")

proc cachedLabel*(app: App): string =
  ## " · cached 12s ago" while the shown values come from the host cache.
  if app.cachedAt == 0: return ""
  " · cached " & $max(0'i64, nowS() - app.cachedAt) & "s ago"

proc loadingMsg*(app: App): string =
  ## What panels show while the loaded host has no data yet, or "".
  if app.haveData or app.local != nil: return ""
  let host = masked(1, "host ", app.hostI + 1, app.hosts[app.hostI].name)
  if app.connecting:
    let m = "connecting to " & host & "…"
    return (if m.len > 96: "connecting…" else: m)
  if not app.hasConn: return ""  # failed: the status line explains
  let now = monoNs()
  if now > app.connectNs and now - app.connectNs > 10_000_000_000'u64:
    let m = "still waiting for data from " & host & "…"
    return (if m.len > 96: "still waiting…" else: m)
  "loading…"

proc panelsAvail*(app: App): bool =
  ## The host offers process or sensor lists and the btop layout at this
  ## size can show them (every layout but the ticker, under 6 rows).
  if not supportsProcs(app.info) and not supportsSensors(app.info): return false
  app.scr.h >= 6

proc footer*(app: App, y, w: int) =
  let s = app.scr
  if y >= s.h: return
  # a page taller than the window: rows above and below, kept in view
  let up = if app.vscroll > 0: "▲ " & $app.vscroll & " rows" else: ""
  let down = if app.vscroll < app.vmax: "▼ " & $(app.vmax - app.vscroll) & " rows" else: ""
  if app.statusMsg.len > 0:
    let segs = [hint(app.statusMsg, fgc(cYellow)), hint(up, navAct(navPageUp)), hint(down, navAct(navPageDown))]
    hintLine(s, y, w, segs, 1, addr app.hits)
    return
  let m = modeName[ord(app.mode)]
  let mode = if app.offset > 0: m & " -" & $floorDiv64(app.offset, 3600) & "h" else: m
  let btop = app.style == asBtop
  let segs = [
    hint("q quits"), hint(mode),
    hint("+", keyAct('+')), hintJ("/"), hint("-", keyAct('-'), true), hintJ(" zoom"),
    hint("←", keyAct('h')), hint("→", keyAct('l'), true), hintJ(" scroll"),
    hint((if btop: "b classic" else: "b btop"), keyAct('b')),
    hint((if not btop: "" elif app.netSync: "s unsync" else: "s sync"), keyAct('s')),
    hint((if not (btop and app.panelsAvail()): "" elif app.pv.wantProcs or app.pv.wantSensors: "o hide procs"
          else: "o procs"), keyAct('o')),
    hint((if app.hosts.len > 1: "tab host" else: ""), keyAct('\t')),
    hint("j jobs", keyAct('j')),
    hint((case privacy
          of 0: "p privacy"
          of 1: "p privacy:names"
          else: "p privacy:all"), keyAct('p')),
    hint($app.intervalS & "s"),
    hint(up, navAct(navPageUp)), hint(down, navAct(navPageDown))]
  hintLine(s, y, w, segs, segs.len - 2, addr app.hits)

proc clockStr*(app: App): string =
  let tm = localTm(if app.lastT > 0: app.lastT else: nowS())
  align($tm.tm_hour, 2, '0') & ":" & align($tm.tm_min, 2, '0') & ":" & align($tm.tm_sec, 2, '0')

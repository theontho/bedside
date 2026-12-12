## `vitals daemon`: sample every interval, append to the store, serve the
## read-only API on a Unix socket and optional TCP listeners.

import std/strutils
import sys, series, store, db, proto, config, collect, plug, procs
import jobs
when isWindows:
  import winapi
else:
  import std/posix

var stopFlag {.volatile.}: bool

when isWindows:
  proc onWinCtrl(ctrlType: DWORD): WINBOOL {.stdcall.} =
    stopFlag = true
    1

  proc installSignals*() =
    discard SetConsoleCtrlHandler(onWinCtrl, 1)
else:
  proc onSignal(sig: cint) {.noconv.} = stopFlag = true

  proc installSignals*() =
    var act: Sigaction
    act.sa_handler = onSignal
    discard sigemptyset(act.sa_mask)
    discard sigaction(SIGTERM, act, nil)
    discard sigaction(SIGINT, act, nil)
    var ign: Sigaction
    ign.sa_handler = SIG_IGN
    discard sigemptyset(ign.sa_mask)
    discard sigaction(SIGPIPE, ign, nil)

proc stopping*(): bool = stopFlag

const
  maxClients* = 64
  maxOut* = 8 shl 20
    ## requests are not answered while more than this much output is unread;
    ## one answer (at most maxFrame) may go beyond it
  maxOutHard* = maxOut + int(maxFrame) + (1 shl 20)
    ## a client whose unread output passes this is dropped
  maxReq* = 1 shl 20     ## largest request frame (type + payload)
  idleNs* = 30_000_000_000'u64
    ## a client that has not subscribed and has neither sent a request nor
    ## taken output for this long is closed

type
  Client* = ref object
    fd*: SockFd
    inp*: string
    outp*: string
    outPos*: int          ## bytes of outp already written to the socket
    subscribed*: bool
    dirGen: uint32
    tcp: bool
    dead*: bool
    activeNs*: uint64     ## last accept, complete request or successful write

  Server* = object
    listeners: seq[SockFd]
    tcpListeners: seq[bool]
    clients*: seq[Client]
    socketPath: string
    when isWindows:
      pipeListener: WinPipeListener

  Frame* = object
    ty*: char
    first*, last*: int    ## payload index range in inp (last < first: empty)
    size*: int

  DaemonError = object of CatchableError

proc setNonblock(fd: SockFd) =
  when isWindows:
    setSockNonblock(cast[WinSocket](fd), true)
  else:
    let fl = fcntl(fd, F_GETFL)
    discard fcntl(fd, F_SETFL, fl or O_NONBLOCK)

proc addListener(s: var Server, fd: SockFd, tcp: bool) =
  when not isWindows:
    discard fcntl(fd, F_SETFD, FD_CLOEXEC)
  setNonblock(fd)
  s.listeners.add fd
  s.tcpListeners.add tcp

proc listenUnix(s: var Server, path: string) =
  when isWindows:
    var already = false
    let pl = winPipeListen(path, already)
    if pl == nil:
      if already: raise newException(DaemonError, "AlreadyRunning")
      raise newException(DaemonError, "Bind")
    s.pipeListener = pl
    s.addListener(pl.notifyFd, false)
    s.socketPath = path
  else:
    # a stale socket from a crashed daemon: remove it if nobody answers
    let probe = protoConnect(path)
    if probe >= 0:
      discard close(probe)
      raise newException(DaemonError, "AlreadyRunning")
    discard posixUnlink(path)
    let slash = path.rfind('/')
    if slash > 0: discard mkdirp(path[0 ..< slash])
    var sa: UnixSockAddr
    if not unixAddr(path, sa): raise newException(DaemonError, "NameTooLong")
    let fd = cint(socket(AF_UNIX, SOCK_STREAM, 0))
    if fd < 0: raise newException(DaemonError, "Socket")
    if bindSocket(SocketHandle(fd), cast[ptr SockAddr](addr sa), SockLen(sizeof(sa))) != 0:
      discard close(fd)
      raise newException(DaemonError, "Bind")
    discard chmod(path.cstring, 0o600)
    if listen(SocketHandle(fd), 16) != 0:
      discard close(fd)
      raise newException(DaemonError, "Listen")
    s.addListener(fd, false)
    s.socketPath = path

proc listenTcp(s: var Server, address: string) =
  var host = address
  var port = "7777"
  let colon = address.rfind(':')
  if colon >= 0:
    host = address[0 ..< colon]
    port = address[colon + 1 .. ^1]
  host = host.strip(chars = {'[', ']'})
  when isWindows:
    wsaInit()
    var hints: WinAddrInfo
    hints.ai_socktype = SOCK_STREAM
    hints.ai_flags = AI_PASSIVE or AI_NUMERICHOST
    var res: ptr WinAddrInfo = nil
    if wsaGetAddrInfo(host.cstring, port.cstring, addr hints, addr res) != 0 or res == nil:
      raise newException(DaemonError, "Resolve")
    defer: wsaFreeAddrInfo(res)
    let sock = wsaSocket(res.ai_family, SOCK_STREAM, IPPROTO_TCP)
    if sock == INVALID_SOCKET: raise newException(DaemonError, "Socket")
    var one: int32 = 1
    discard wsaSetsockopt(sock, SOL_SOCKET, SO_REUSEADDR, addr one, int32(sizeof(one)))
    if wsaBind(sock, res.ai_addr, int32(res.ai_addrlen)) != 0:
      discard wsaClose(sock)
      raise newException(DaemonError, "Bind")
    if wsaListen(sock, 16) != 0:
      discard wsaClose(sock)
      raise newException(DaemonError, "Listen")
    s.addListener(cast[SockFd](sock), true)
  else:
    var hints: AddrInfo
    hints.ai_socktype = SOCK_STREAM
    hints.ai_flags = AI_PASSIVE or AI_NUMERICHOST
    var res: ptr AddrInfo
    if getaddrinfo(host.cstring, port.cstring, addr hints, res) != 0: raise newException(DaemonError, "Resolve")
    defer: freeaddrinfo(res)
    let fd = cint(socket(res.ai_family, SOCK_STREAM, 0))
    if fd < 0: raise newException(DaemonError, "Socket")
    var one: cint = 1
    discard setsockopt(SocketHandle(fd), SOL_SOCKET, SO_REUSEADDR, addr one, SockLen(sizeof(cint)))
    if bindSocket(SocketHandle(fd), res.ai_addr, res.ai_addrlen) != 0:
      discard close(fd)
      raise newException(DaemonError, "Bind")
    if listen(SocketHandle(fd), 16) != 0:
      discard close(fd)
      raise newException(DaemonError, "Listen")
    s.addListener(fd, true)

proc close(s: var Server) =
  when isWindows:
    for i, fd in s.listeners:
      if s.tcpListeners[i]: closeSock(fd)
    if s.pipeListener != nil:
      winPipeClose(s.pipeListener)
      s.pipeListener = nil
  else:
    for fd in s.listeners: discard close(fd)
    if s.socketPath.len > 0: discard posixUnlink(s.socketPath)
  for cl in s.clients: closeSock(cl.fd)
  s.listeners.setLen(0)
  s.tcpListeners.setLen(0)
  s.clients.setLen(0)

proc pending*(cl: Client): int {.inline.} = cl.outp.len - cl.outPos

proc reap*(s: var Server) =
  var i = 0
  while i < s.clients.len:
    if s.clients[i].dead:
      closeSock(s.clients[i].fd)
      s.clients.del(i)
    else: inc i

proc oldestIdle(s: Server): int =
  result = -1
  for i, cl in s.clients:
    if cl.subscribed: continue
    if result < 0 or cl.activeNs < s.clients[result].activeNs: result = i

proc addClient*(s: var Server, fd: SockFd, tcp: bool, now: uint64): bool =
  ## Serve a new connection. When all slots are taken, the client that has
  ## been idle longest (not subscribed) makes room; if every client is
  ## subscribed, the new one is closed (false).
  s.reap()
  if s.clients.len >= maxClients:
    let victim = s.oldestIdle()
    if victim < 0:
      closeSock(fd)
      return false
    closeSock(s.clients[victim].fd)
    s.clients.del(victim)
  when not isWindows:
    discard fcntl(fd, F_SETFD, FD_CLOEXEC)
  setNonblock(fd)
  s.clients.add Client(fd: fd, tcp: tcp, dirGen: high(uint32), activeNs: now)
  true

proc sweepIdle*(s: var Server, now: uint64) =
  ## Close clients that have not subscribed and have been idle for idleNs
  ## (no request, no output taken): idle or half-open connections must not
  ## hold the 64 slots.
  for cl in s.clients:
    if not cl.subscribed and (if now > cl.activeNs: now - cl.activeNs else: 0'u64) >= idleNs: cl.dead = true

proc accept(s: var Server, lfd: SockFd, tcp: bool) =
  when isWindows:
    if not tcp and s.pipeListener != nil:
      while true:
        let fd = winPipeAccept(s.pipeListener)
        if fd < 0: return
        discard s.addClient(fd, false, monoNs())
    else:
      while true:
        let sock = wsaAccept(cast[WinSocket](lfd), nil, nil)
        if sock == INVALID_SOCKET: return
        setNoDelay(sock)
        discard s.addClient(cast[SockFd](sock), true, monoNs())
  else:
    while true:
      let fd = cint(accept(SocketHandle(lfd), nil, nil))
      if fd < 0: return
      discard s.addClient(fd, tcp, monoNs())

proc flushClient*(cl: Client) =
  while cl.pending > 0:
    when isWindows:
      let n = int(wsaSend(cast[WinSocket](cl.fd), addr cl.outp[cl.outPos], int32(min(cl.pending, 1 shl 20)), 0))
      if n < 0:
        let e = WSAGetLastError()
        if e == WSAEWOULDBLOCK or e == WSAEINTR: break
        cl.dead = true
        return
    else:
      let n = write(cl.fd, addr cl.outp[cl.outPos], cl.pending)
      if n < 0:
        if errno == EAGAIN or errno == EWOULDBLOCK or errno == EINTR: break
        cl.dead = true
        return
    if n > 0: cl.activeNs = monoNs()
    cl.outPos += n
  if cl.outPos == cl.outp.len:
    cl.outp.setLen(0)
    cl.outPos = 0
  elif cl.outPos >= 1 shl 20:
    let rest = cl.pending
    moveMem(addr cl.outp[0], addr cl.outp[cl.outPos], rest)
    cl.outp.setLen(rest)
    cl.outPos = 0
  if cl.pending > maxOutHard: cl.dead = true

proc readInput*(cl: Client) =
  ## Read what the socket has, keeping at most one full request frame
  ## buffered beyond what has been answered. While the client's unread
  ## output is over maxOut nothing is read (back-pressure).
  var buf {.noinit.}: array[16384, char]
  while cl.pending <= maxOut and cl.inp.len < 4 + maxReq:
    let room = min(buf.len, 4 + maxReq - cl.inp.len)
    when isWindows:
      let n = int(wsaRecv(cast[WinSocket](cl.fd), addr buf[0], int32(room), 0))
      if n == 0:
        cl.dead = true
        return
      if n < 0:
        let e = WSAGetLastError()
        if e == WSAEWOULDBLOCK or e == WSAEINTR: break
        cl.dead = true
        return
    else:
      let n = read(cl.fd, addr buf[0], room)
      if n == 0:
        cl.dead = true
        return
      if n < 0:
        if errno == EAGAIN or errno == EWOULDBLOCK or errno == EINTR: break
        cl.dead = true
        return
    cl.inp.addBytes buf.toOpenArray(0, n - 1)
    # whole frames are taken out by nextFrame between reads
    if cl.inp.len >= 4:
      let len = rdLe32(cl.inp, 0)
      if len == 0 or len > uint32(maxReq):
        cl.dead = true
        return
      if uint64(cl.inp.len) >= 4'u64 + len: break

proc nextFrame*(cl: Client, f: var Frame): bool =
  ## The next complete request, if the client may be answered now (its
  ## unread output is at most maxOut). Call consume after handling.
  if cl.dead or cl.pending > maxOut or cl.inp.len < 4: return false
  let len = rdLe32(cl.inp, 0)
  if len == 0 or len > uint32(maxReq):
    cl.dead = true
    return false
  if uint64(cl.inp.len) < 4'u64 + len: return false
  f = Frame(ty: cl.inp[4], first: 5, last: 3 + int(len), size: 4 + int(len))
  true

proc consume*(cl: Client, f: Frame) =
  let rest = cl.inp.len - f.size
  if rest > 0: moveMem(addr cl.inp[0], addr cl.inp[f.size], rest)
  cl.inp.setLen(rest)
  cl.activeNs = monoNs()

type
  Daemon = ref object
    cfg: Config
    reg: Registry
    db: Db
    col: Collector
    sample: Sample
    server: Server
    info: string
    tracker: Tracker
    plug: Plug
    host: string
    lockFd: OsFile
    lastInfoNs: uint64
    ticks: uint64
    sampleNsTotal: uint64
    pendingListen: seq[string]   ## TCP addresses that failed to bind; retried every 30 s
    lastListenTryNs: uint64
    procs: Scanner               ## process panel: scanned while a client asked within 10 s
    procsUntilNs: uint64
    procsW: PowerMean   ## CPU package power over the current scan window (energy split)

proc newDaemon(cfg: Config): Daemon =
  let d = Daemon(cfg: cfg, reg: newRegistry(), host: hostnameShort(), lockFd: invalidFile, procs: newScanner())
  if not mkdirp(cfg.dataDir): raise newException(DaemonError, "cannot create " & cfg.dataDir)
  var already = false
  d.lockFd = openLockFile(cfg.dataDir & "/lock", already)
  if not fileValid(d.lockFd):
    if already: raise newException(DaemonError, "AlreadyRunning")
    raise newException(DaemonError, errnoStr())
  d.db = newDb(cfg.dataDir, cfg.tiers, d.reg)
  d.db.syncEveryNs = uint64(cfg.fsyncSeconds) * 1_000_000_000'u64
  d.col = newCollector(d.reg)
  if cfg.plug.url.len > 0: d.plug = newPlug(cfg.plug, d.reg)
  if cfg.jobs: d.tracker = newTracker(cfg, d.col)
  d

proc buildInfo(d: Daemon) =
  d.info = "host=" & d.host & "\nversion=" & versionString & "\nproto=" & $protoVersion & "\ninterval=" &
    $d.cfg.interval & "\nsource=daemon\n"
  d.col.info(d.info)
  if d.cfg.hasPrice: d.info.add "price_per_kwh=" & zfmt(d.cfg.pricePerKwh) & "\ncurrency=" & d.cfg.currency & "\n"
  d.info.add "baseline_watts=" & zfmt(d.cfg.baselineWatts) & "\npsu_efficiency=" & zfmt(d.cfg.psuEfficiency) & "\n"
  d.info.add(if d.tracker != nil: "jobs=1\n" else: "jobs=0\n")
  d.info.add "procs=" & d.procs.keysText() & "\n"

proc writeDirectory(d: Daemon, b: var string) =
  let at = frameBegin(b, respDirectory)
  b.addU32(d.reg.generation)
  let n = min(d.reg.count, 0xffff)
  b.addU16(uint16(n))
  for i in 0 ..< n:
    b.addStr16(d.reg.list[i].name)
    b.addU32(d.reg.list[i].scale)
  frameEnd(b, at)

proc writeLive(d: Daemon, b: var string) =
  let at = frameBegin(b, respLive)
  b.addI64(d.sample.t)
  let n = min(d.sample.vals.len, 0xffff)
  b.addU16(uint16(n))
  for i in 0 ..< n:
    let v = d.sample.vals[i]
    b.addI32(if v == MISSING: NONE else: clamp32(v))
  frameEnd(b, at)

proc cpuWatts(d: Daemon, w: var float64): bool =
  ## CPU package power for the Linux per-process energy estimate.
  for name in ["p.pkg", "p.apu.cpu"]:
    let id = d.reg.find(name)
    if id < 0: continue
    let v = d.sample.get(id)
    if v == MISSING: continue
    w = float64(v) / float64(d.reg.get(id).scale)
    return true
  false

proc procScan(d: Daemon, now: uint64) =
  var w = 0.0
  let has = d.cpuWatts(w)
  d.procs.scan(now, w, has)

proc procScanMean(d: Daemon, now: uint64) =
  ## A scan whose energy split uses the mean package power of the window.
  var w0 = 0.0
  let has0 = d.cpuWatts(w0)
  var w = 0.0
  let has = d.procsW.take(w0, has0, w)
  d.procs.scan(now, w, has)

proc answerProcs(d: Daemon, cl: Client, payload: openArray[char]) =
  ## A cold start (nobody asked in the last 10 s) scans once and answers
  ## without rates (window=0); clients ask again a second later. The daemon
  ## never sleeps for a client.
  var r = initReader(payload)
  var kraw = 0
  var n = 20
  try: kraw = int(r.readByte())
  except CorruptError: kraw = 0
  try: n = int(r.u16())
  except CorruptError: n = 20
  var key = kraw
  if kraw >= keyNames.len or not d.procs.keys()[kraw]: key = 0
  let now = monoNs()
  if key == keyNet: d.procs.wantNet(now)
  if now >= d.procsUntilNs or d.procs.lastNs == 0:
    d.procs.reset()
    d.procsW = PowerMean()
    d.procScan(now)
  elif d.procs.due(now, 0):
    # a request before the next tick: fresh rates
    d.procScanMean(now)
  d.procsUntilNs = monoNs() + 10_000_000_000'u64
  let args = if d.cfg.procArgs == "all": true elif d.cfg.procArgs == "none": false else: not cl.tcp
  let at = frameBegin(cl.outp, respProcs)
  d.procs.write(cl.outp, key, max(n, 1), args)
  frameEnd(cl.outp, at)

proc handle(d: Daemon, cl: Client, ty: char, payload: openArray[char]): string =
  ## "" on success, else the error name for an E frame.
  var r = initReader(payload)
  try:
    case ty
    of reqInfo:
      let at = frameBegin(cl.outp, respInfo)
      cl.outp.add d.info
      frameEnd(cl.outp, at)
    of reqSubscribe:
      cl.subscribed = true
      d.writeDirectory(cl.outp)
      cl.dirGen = d.reg.generation
      if d.sample.t != 0: d.writeLive(cl.outp)
    of reqQuery:
      let start = r.i64()
      let stop = r.i64()
      let step = max(r.u32(), 1'u32)
      let n = int(r.u16())
      var names = newSeq[string](n)
      for i in 0 ..< n: names[i] = r.str16()
      let e = checkQuery(start, stop, step, names)
      if e.len > 0: return e
      let res = d.db.query(names, start, stop, step)
      encodeResult(cl.outp, res)
    of reqJobs:
      var since = 0'i64
      try: since = r.i64()
      except CorruptError: since = 0
      let at = frameBegin(cl.outp, respJobs)
      if d.tracker != nil: d.tracker.writeJson(cl.outp, since)
      else: cl.outp.add "{\"live\":[],\"done\":[]}"
      frameEnd(cl.outp, at)
    of reqJobSeries:
      let key = r.str16()
      if d.tracker == nil: return "NoJobs"
      var res: QResult
      if not d.tracker.series(key, res): return "NotFound"
      encodeResult(cl.outp, res)
    of reqProcs:
      d.answerProcs(cl, payload)
    of reqSensors:
      let at = frameBegin(cl.outp, respSensors)
      cl.outp.add "t=" & $d.sample.t & "\n\n"
      d.col.sensorList(cl.outp, d.sample)
      frameEnd(cl.outp, at)
    else:
      return "UnknownRequest"
  except CorruptError:
    return "Corrupt"
  ""

proc sendError(cl: Client, msg: string) =
  let at = frameBegin(cl.outp, respErr)
  cl.outp.add msg
  frameEnd(cl.outp, at)

proc answer(d: Daemon, cl: Client) =
  ## Answer buffered requests while the client's unread output allows.
  var f: Frame
  while nextFrame(cl, f):
    let err = d.handle(cl, f.ty, cl.inp.toOpenArray(f.first, f.last))
    if err.len > 0: sendError(cl, err)
    consume(cl, f)
  flushClient(cl)

proc readClient(d: Daemon, cl: Client) =
  while not cl.dead:
    let before = cl.inp.len
    readInput(cl)
    d.answer(cl)
    # stop when the socket had nothing new or output is over the cap
    if cl.inp.len == before or cl.pending > maxOut: break

proc retryListeners(d: Daemon) =
  var i = 0
  while i < d.pendingListen.len:
    let a = d.pendingListen[i]
    try:
      d.server.listenTcp(a)
      eprint("vitals: now listening on " & a & "\n")
      d.pendingListen.del(i)
    except DaemonError:
      inc i

proc tick(d: Daemon, t: int64) =
  let t0 = monoNs()
  d.sample.reset(d.reg.count, t)
  d.col.sample(d.sample)
  if d.plug != nil: d.plug.sample(d.sample)
  if d.tracker != nil:
    try: d.tracker.tick(t, d.col)
    except CatchableError as e: eprint("vitals: jobs: " & e.msg & "\n")
  # processes: while asked, every 2 s, or 4 s on hosts with many processes
  # (procs.nextPeriod; a scan reads a file or two per process)
  if monoNs() < d.procsUntilNs:
    var w = 0.0
    let has = d.cpuWatts(w)
    d.procsW.add(w, has)
    let mn = monoNs()
    if d.procs.due(mn, 100_000_000'u64): d.procScanMean(mn)
  # nobody is asking any more: drop the kept /proc fds and old readings
  if monoNs() >= d.procsUntilNs and d.procs.lastNs != 0:
    d.procs.reset()
    d.procsW = PowerMean()
  d.db.append(t, d.sample.vals)
  d.sampleNsTotal += monoNs() - t0
  inc d.ticks
  if d.pendingListen.len > 0 and monoNs() - d.lastListenTryNs >= 30_000_000_000'u64:
    d.lastListenTryNs = monoNs()
    d.retryListeners()
  if monoNs() - d.lastInfoNs > 60_000_000_000'u64:
    d.buildInfo()
    d.lastInfoNs = monoNs()
  # live stream
  for cl in d.server.clients:
    if not cl.subscribed or cl.dead: continue
    # a subscriber that stopped reading
    if cl.pending > maxOut:
      cl.dead = true
      continue
    if cl.dirGen != d.reg.generation:
      d.writeDirectory(cl.outp)
      cl.dirGen = d.reg.generation
    d.writeLive(cl.outp)
    flushClient(cl)
  d.server.reap()

proc run(d: Daemon) =
  let now = nowS()
  d.db.recover(now)
  try:
    d.server.listenUnix(d.cfg.socket)
  except DaemonError as e:
    eprint("vitals: cannot listen on " & d.cfg.socket & ": " & e.msg & "\n")
    if e.msg == "AlreadyRunning": raise
  for a in d.cfg.listen:
    try: d.server.listenTcp(a)
    except DaemonError as e:
      eprint("vitals: cannot listen on " & a & ": " & e.msg & "; retrying every 30 s\n")
      d.pendingListen.add a
  d.lastListenTryNs = monoNs()
  # prime rate counters
  d.sample.reset(d.reg.count, now)
  d.col.sample(d.sample)
  d.buildInfo()
  d.lastInfoNs = monoNs()
  let ivNs = int64(d.cfg.interval) * 1_000_000_000
  var nextNs = floorDiv64(nowNs(), ivNs) * ivNs + ivNs
  when isWindows:
    var pfds: seq[WSAPOLLFD]
  else:
    var pfds: seq[TPollfd]
  while not stopping():
    let waitNs = nextNs - nowNs()
    if waitNs <= 0:
      let t = floorDiv64(nextNs, 1_000_000_000)
      try: d.tick(t)
      except CatchableError as e: eprint("vitals: tick failed: " & e.msg & "\n")
      nextNs += ivNs
      let behind = nowNs() - nextNs
      if behind > 0: nextNs += floorDiv64(behind, ivNs) * ivNs + ivNs
      continue
    pfds.setLen(0)
    when isWindows:
      for fd in d.server.listeners: pfds.add WSAPOLLFD(fd: cast[WinSocket](fd), events: POLLIN, revents: 0)
      for cl in d.server.clients:
        var ev: int16 = if cl.pending > maxOut: 0'i16 else: POLLIN
        if cl.pending > 0: ev = ev or POLLOUT
        pfds.add WSAPOLLFD(fd: cast[WinSocket](cl.fd), events: ev, revents: 0)
      let ms = int32(min(waitNs div 1_000_000 + 1, 1000))
      var n: int32 = 0
      if pfds.len == 0:
        sleepMs(uint64(ms))
      else:
        n = WSAPoll(addr pfds[0], DWORD(pfds.len), ms)
    else:
      for fd in d.server.listeners: pfds.add TPollfd(fd: fd, events: POLLIN, revents: 0)
      for cl in d.server.clients:
        # over the output cap: only write until the client catches up
        var ev: cshort = if cl.pending > maxOut: 0 else: POLLIN
        if cl.pending > 0: ev = ev or POLLOUT
        pfds.add TPollfd(fd: cl.fd, events: ev, revents: 0)
      let ms = cint(min(waitNs div 1_000_000 + 1, 1000))
      # no listener and no client (the socket could not be bound): just wait
      let n = if pfds.len == 0: poll(nil, Tnfds(0), ms) else: poll(addr pfds[0], Tnfds(pfds.len), ms)
    d.server.sweepIdle(monoNs())
    if n <= 0:
      d.server.reap()
      continue
    let nl = d.server.listeners.len
    # clients first: accepting may evict one and reorder the list
    let ncl = pfds.len - nl
    for i in 0 ..< ncl:
      let p = pfds[nl + i]
      let cl = d.server.clients[i]
      if (p.revents and (POLLIN or POLLHUP or POLLERR)) != 0: d.readClient(cl)
      if (p.revents and POLLOUT) != 0:
        flushClient(cl)
        # requests held back by the output cap
        d.answer(cl)
      # the peer is gone while output is held back: nothing to read
      if (p.revents and (POLLHUP or POLLERR)) != 0 and cl.pending > maxOut: cl.dead = true
    d.server.reap()
    for i in 0 ..< nl:
      if (pfds[i].revents and POLLIN) != 0: d.server.accept(d.server.listeners[i], d.server.tcpListeners[i])
  d.db.sync()

proc close(d: Daemon) =
  d.db.close()
  if d.tracker != nil: d.tracker.close()
  if d.plug != nil: d.plug.close()
  d.server.close()
  if d.col != nil: d.col.close()
  if d.procs != nil: d.procs.close()
  closeLockFile(d.lockFd)

proc daemonMain*(cfg: Config): bool =
  installSignals()
  var d: Daemon
  try:
    d = newDaemon(cfg)
  except DaemonError as e:
    if e.msg == "AlreadyRunning": eprint("vitals: another daemon already uses " & cfg.dataDir & "\n")
    else: eprint("vitals: " & e.msg & "\n")
    return false
  eprint("vitals: daemon on " & d.host & ": " & $d.reg.count & " series, data in " & cfg.dataDir & ", socket " &
         cfg.socket & "\n")
  try:
    d.run()
  except CatchableError as e:
    if e.msg != "AlreadyRunning": eprint("vitals: " & e.msg & "\n")
    d.close()
    return false
  eprint("vitals: stopping after " & $d.ticks & " samples (avg " &
         $(if d.ticks > 0: d.sampleNsTotal div d.ticks div 1000 else: 0) & " us/sample)\n")
  d.close()
  true

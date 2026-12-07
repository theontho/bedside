## `vitals daemon`: sample every interval, append to the store, serve the
## read-only API on a Unix socket and optional TCP listeners.

import std/[posix, strutils]
import sys, series, store, db, proto, config, collect, plug
when defined(stubJobs): import jobs_stub as jobs
else: import jobs

var stopFlag {.volatile.}: bool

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
  maxClients = 64
  maxOut = 8 shl 20
  maxIn = 1 shl 20

type
  Client = ref object
    fd: cint
    inp: string
    outp: string
    subscribed: bool
    dirGen: uint32
    tcp: bool
    dead: bool

  Server = object
    listeners: seq[cint]
    tcpListeners: seq[bool]
    clients: seq[Client]
    socketPath: string

  DaemonError = object of CatchableError

proc setNonblock(fd: cint) =
  let fl = fcntl(fd, F_GETFL)
  discard fcntl(fd, F_SETFL, fl or O_NONBLOCK)

proc addListener(s: var Server, fd: cint, tcp: bool) =
  discard fcntl(fd, F_SETFD, FD_CLOEXEC)
  setNonblock(fd)
  s.listeners.add fd
  s.tcpListeners.add tcp

proc listenUnix(s: var Server, path: string) =
  # a stale socket from a crashed daemon: remove it if nobody answers
  let probe = protoConnect(path)
  if probe >= 0:
    discard close(probe)
    raise newException(DaemonError, "AlreadyRunning")
  discard posixUnlink(path)
  let slash = path.rfind('/')
  if slash > 0: discard mkdirp(path[0 ..< slash])
  var sa: Sockaddr_un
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
  for fd in s.listeners: discard close(fd)
  for cl in s.clients: discard close(cl.fd)
  s.listeners.setLen(0)
  s.clients.setLen(0)
  if s.socketPath.len > 0: discard posixUnlink(s.socketPath)

proc accept(s: var Server, lfd: cint, tcp: bool) =
  while true:
    let fd = cint(accept(SocketHandle(lfd), nil, nil))
    if fd < 0: return
    if s.clients.len >= maxClients:
      discard close(fd)
      continue
    discard fcntl(fd, F_SETFD, FD_CLOEXEC)
    setNonblock(fd)
    s.clients.add Client(fd: fd, tcp: tcp, dirGen: high(uint32))

proc flushClient(cl: Client) =
  var off = 0
  while off < cl.outp.len:
    let n = write(cl.fd, addr cl.outp[off], cl.outp.len - off)
    if n < 0:
      if errno == EAGAIN or errno == EWOULDBLOCK or errno == EINTR: break
      cl.dead = true
      return
    off += n
  if off > 0: cl.outp.delete(0 .. off - 1)
  if cl.outp.len > maxOut: cl.dead = true

proc reap(s: var Server) =
  var i = 0
  while i < s.clients.len:
    if s.clients[i].dead:
      discard close(s.clients[i].fd)
      s.clients.del(i)
    else: inc i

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
    lockFd: cint
    lastInfoNs: uint64
    ticks: uint64
    sampleNsTotal: uint64
    pendingListen: seq[string]   ## TCP addresses that failed to bind; retried every 30 s
    lastListenTryNs: uint64

proc flock(fd: cint, op: cint): cint {.importc, header: "<sys/file.h>".}
var LOCK_EX {.importc, header: "<sys/file.h>".}: cint
var LOCK_NB {.importc, header: "<sys/file.h>".}: cint

proc newDaemon(cfg: Config): Daemon =
  let d = Daemon(cfg: cfg, reg: newRegistry(), host: hostnameShort(), lockFd: -1)
  if not mkdirp(cfg.dataDir): raise newException(DaemonError, "cannot create " & cfg.dataDir)
  d.lockFd = posix.open(cstring(cfg.dataDir & "/lock"), O_RDWR or O_CREAT or O_CLOEXEC, 0o600)
  if d.lockFd < 0: raise newException(DaemonError, errnoStr())
  if flock(d.lockFd, LOCK_EX or LOCK_NB) != 0: raise newException(DaemonError, "AlreadyRunning")
  d.db = newDb(cfg.dataDir, cfg.tiers, d.reg)
  d.db.syncEveryNs = uint64(cfg.fsyncSeconds) * 1_000_000_000'u64
  d.col = newCollector(d.reg)
  if cfg.plug.url.len > 0: d.plug = newPlug(cfg.plug, d.reg)
  if isLinux and cfg.jobs: d.tracker = newTracker(cfg, d.col)
  d

proc buildInfo(d: Daemon) =
  d.info = "host=" & d.host & "\nversion=" & versionString & "\nproto=" & $protoVersion & "\ninterval=" &
    $d.cfg.interval & "\nsource=daemon\n"
  d.col.info(d.info)
  if d.cfg.hasPrice: d.info.add "price_per_kwh=" & zfmt(d.cfg.pricePerKwh) & "\ncurrency=" & d.cfg.currency & "\n"
  d.info.add "baseline_watts=" & zfmt(d.cfg.baselineWatts) & "\npsu_efficiency=" & zfmt(d.cfg.psuEfficiency) & "\n"
  if d.tracker != nil: d.info.add "jobs=1\n"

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
      # Zig computes stop - start unchecked: an extreme range panics it
      if not saneTime(start) or not saneTime(stop) or stop <= start or
          floorDiv64(stop - start, int64(step)) > 200_000:
        return "BadRange"
      # bound the response (16 bytes per bucket per series) by the 16 MiB
      # frame limit before allocating anything
      if floorDiv64(stop - start + int64(step) - 1, int64(step)) * int64(n) > 1_000_000: return "TooLarge"
      var names = newSeq[string](n)
      for i in 0 ..< n: names[i] = r.str16()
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
    else:
      return "UnknownRequest"
  except CorruptError:
    return "Corrupt"
  ""

proc sendError(cl: Client, msg: string) =
  let at = frameBegin(cl.outp, respErr)
  cl.outp.add msg
  frameEnd(cl.outp, at)

proc readClient(d: Daemon, cl: Client) =
  var buf = newString(16384)
  while true:
    let n = read(cl.fd, addr buf[0], buf.len)
    if n == 0:
      cl.dead = true
      return
    if n < 0:
      if errno == EAGAIN or errno == EWOULDBLOCK or errno == EINTR: break
      cl.dead = true
      return
    cl.inp.addBytes buf.toOpenArray(0, n - 1)
    if cl.inp.len > maxIn:
      cl.dead = true
      return
  var start = 0
  while cl.inp.len - start >= 4:
    let len = rdLe32(cl.inp, start)
    if len == 0 or len > uint32(maxIn):
      cl.dead = true
      return
    if uint64(cl.inp.len - start) < 4'u64 + len: break
    let ty = cl.inp[start + 4]
    let err = d.handle(cl, ty, cl.inp.toOpenArray(start + 5, start + 3 + int(len)))
    if err.len > 0: sendError(cl, err)
    start += 4 + int(len)
  if start > 0: cl.inp.delete(0 .. start - 1)
  flushClient(cl)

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
    for fd in d.server.listeners: pfds.add TPollfd(fd: fd, events: POLLIN, revents: 0)
    for cl in d.server.clients:
      var ev = POLLIN
      if cl.outp.len > 0: ev = ev or POLLOUT
      pfds.add TPollfd(fd: cl.fd, events: ev, revents: 0)
    let ms = cint(min(waitNs div 1_000_000 + 1, 1000))
    let n = poll(addr pfds[0], Tnfds(pfds.len), ms)
    if n <= 0: continue
    let nl = d.server.listeners.len
    for i in 0 ..< nl:
      if (pfds[i].revents and POLLIN) != 0: d.server.accept(pfds[i].fd, d.server.tcpListeners[i])
    let ncl = pfds.len - nl
    for i in 0 ..< ncl:
      let p = pfds[nl + i]
      let cl = d.server.clients[i]
      if (p.revents and (POLLIN or POLLHUP or POLLERR)) != 0: d.readClient(cl)
      if (p.revents and POLLOUT) != 0: flushClient(cl)
    d.server.reap()
  d.db.sync()

proc close(d: Daemon) =
  d.db.close()
  if d.tracker != nil: d.tracker.close()
  if d.plug != nil: d.plug.close()
  d.server.close()
  if d.col != nil: d.col.close()
  if d.lockFd >= 0: discard posix.close(d.lockFd)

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

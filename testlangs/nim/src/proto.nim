## Daemon wire protocol (read-only), docs/PROTOCOL.md.
## Frame: u32 LE length N, then N bytes: u8 type, payload.

import std/strutils
import sys, store
when isWindows:
  import winapi
else:
  import std/posix

const
  maxFrame* = 16'u32 shl 20
  protoVersion* = 1
  portDefault* = 7777
  NONE* = low(int32)

  reqInfo* = 'i'
  reqSubscribe* = 's'
  reqQuery* = 'q'
  reqJobs* = 'j'
  reqJobSeries* = 'k'
  reqProcs* = 'p'
  reqSensors* = 'n'
  respInfo* = 'I'
  respDirectory* = 'D'
  respLive* = 'L'
  respResult* = 'R'
  respJobs* = 'J'
  respProcs* = 'P'
  respSensors* = 'N'
  respErr* = 'E'

type
  ProtoError* = object of CatchableError
  ServerError* = object of ProtoError
  TimeoutError* = object of ProtoError
  ClosedError* = object of ProtoError

proc frameBegin*(b: var string, ty: char): int =
  ## Start a frame of type ty; returns the offset to pass to frameEnd.
  result = b.len
  b.addU32(0)
  b.add ty

proc frameEnd*(b: var string, at: int) =
  b.wrLe32(at, uint32(b.len - at - 4))

proc encodeResult*(b: var string, res: QResult) =
  let at = frameBegin(b, respResult)
  b.addI64(res.start)
  b.addU32(res.step)
  b.addU32(uint32(res.nb))
  b.addStr16(res.tier)
  let ns = min(res.series.len, 0xffff)
  b.addU16(uint16(ns))
  for k in 0 ..< ns:
    template s: untyped = res.series[k]
    b.addStr16(s.name)
    b.addU32(if s.scale == 0: 1'u32 else: s.scale)
    # the buckets: 16 bytes each, written in place (sized once)
    var o = b.len
    b.setLen(o + 16 * s.aggs.len)
    for a in s.aggs:
      var q: array[4, int32]
      if a.n == 0:
        q = [0'i32, NONE, NONE, NONE]
      else:
        q = [int32(min(a.n, int64(high(int32)))), clamp32(a.min), clamp32(f2i(a.sum / float64(a.n))),
             clamp32(a.max)]
      when cpuEndian == littleEndian:
        copyMem(addr b[o], addr q[0], 16)
        o += 16
      else:
        for x in q:
          b.wrLe32(o, cast[uint32](x))
          o += 4
  frameEnd(b, at)

type
  Bucket* = object
    n*, min*, avg*, max*: int32
  RSeries* = object
    name*: string
    scale*: uint32
    b*: seq[Bucket]
  RFrame* = object
    start*: int64
    step*, nb*: uint32
    tier*: string
    series*: seq[RSeries]

proc find*(f: RFrame, name: string): int =
  for i, s in f.series:
    if s.name == name: return i
  -1

proc decodeResult*(payload: openArray[char]): RFrame =
  ## Decode an 'R' payload (after the type byte). Raises CorruptError.
  var r = initReader(payload)
  result.start = r.i64()
  result.step = r.u32()
  result.nb = r.u32()
  result.tier = r.str16()
  let ns = int(r.u16())
  result.series = newSeq[RSeries](ns)
  for s in result.series.mitems:
    s.name = r.str16()
    s.scale = r.u32()
    if uint64(result.nb) * 16 > uint64(r.rest): corrupt()
    s.b = newSeq[Bucket](result.nb)
    # length checked above: take the buckets straight from the payload
    var o = r.pos
    when cpuEndian == littleEndian and sizeof(Bucket) == 16:
      if s.b.len > 0: copyMem(addr s.b[0], unsafeAddr payload[o], 16 * s.b.len)
      o += 16 * s.b.len
    else:
      for bk in s.b.mitems:
        bk = Bucket(n: cast[int32](rdLe32(payload, o)), min: cast[int32](rdLe32(payload, o + 4)),
                    avg: cast[int32](rdLe32(payload, o + 8)), max: cast[int32](rdLe32(payload, o + 12)))
        o += 16
    r.pos = o

proc resultToFrame*(res: QResult): RFrame =
  ## A local result as if it had come over the wire.
  var b: string
  encodeResult(b, res)
  decodeResult(b.toOpenArray(5, b.len - 1))

proc checkQuery*(start, stop: int64, step: uint32, names: openArray[string]): string =
  ## Zig proto.checkQuery: "" when a query may be answered, else BadRange or
  ## TooLarge. No arithmetic on extreme times, and the answer must fit in one
  ## frame. The CLI applies it too when it reads the data files itself.
  if not saneTime(start) or not saneTime(stop) or stop <= start: return "BadRange"
  let st = int64(max(step, 1'u32))
  let span = stop - start
  if span div st > 200_000: return "BadRange"
  let nb = (span + st - 1) div st
  var size = 1'i64 + 8 + 4 + 4 + 2 + 3 + 2
  for nm in names: size += 2 + int64(nm.len) + 4 + nb * 16
  if size > int64(maxFrame): return "TooLarge"
  ""

proc encodeQuery*(b: var string, start, stop: int64, step: uint32, names: openArray[string]) =
  let at = frameBegin(b, reqQuery)
  b.addI64(start)
  b.addI64(stop)
  b.addU32(step)
  let n = min(names.len, 0xffff)
  b.addU16(uint16(n))
  for i in 0 ..< n: b.addStr16(names[i])
  frameEnd(b, at)

# ---------------------------------------------------------------- connections

when isWindows:
  proc isLocalPipeAddr*(address: string): bool =
    var path = address
    if path.startsWith("unix:"): return true
    if isPipePath(path): return true
    if path.len > 0 and (path[0] == '/' or path[0] == '.' or path[0] == '\\'): return true
    if path.len >= 3 and path[0] in {'A'..'Z', 'a'..'z'} and path[1] == ':' and path[2] in {'/', '\\'}: return true
    false

  proc connectTimeoutWin(s: WinSocket, address: ptr WinSockAddr, len: int32, ms: int32): bool =
    setSockNonblock(s, true)
    defer: setSockNonblock(s, false)
    if wsaConnect(s, address, len) == 0: return true
    let e = WSAGetLastError()
    if e != WSAEWOULDBLOCK and e != WSAEINPROGRESS: return false
    var pfd = WSAPOLLFD(fd: s, events: POLLOUT, revents: 0)
    if WSAPoll(addr pfd, 1, ms) <= 0: return false
    if (pfd.revents and (POLLERR or POLLHUP or POLLNVAL)) != 0: return false
    var err: int32 = 0
    var elen = int32(sizeof(err))
    discard wsaGetsockopt(s, SOL_SOCKET, SO_ERROR, addr err, addr elen)
    err == 0

  proc protoConnect*(address: string): SockFd =
    ## Connect to a named pipe, local path, or "host:port" (default port 7777); -1 on failure.
    if isLocalPipeAddr(address):
      var path = address
      if path.startsWith("unix:"): path = path[5 .. ^1]
      return winPipeConnect(path)
    wsaInit()
    var host = address
    var port = "7777"
    let colon = address.rfind(':')
    if colon >= 0:
      host = address[0 ..< colon]
      port = address[colon + 1 .. ^1]
    host = host.strip(chars = {'[', ']'})
    var hints: WinAddrInfo
    hints.ai_socktype = SOCK_STREAM
    var res: ptr WinAddrInfo = nil
    if wsaGetAddrInfo(host.cstring, port.cstring, addr hints, addr res) != 0 or res == nil: return -1
    defer: wsaFreeAddrInfo(res)
    var it = res
    while it != nil:
      let s = wsaSocket(it.ai_family, SOCK_STREAM, IPPROTO_TCP)
      if s != INVALID_SOCKET:
        if connectTimeoutWin(s, it.ai_addr, int32(it.ai_addrlen), 3000):
          setNoDelay(s)
          return cast[SockFd](s)
        discard wsaClose(s)
      it = it.ai_next
    -1
else:
  proc connectTimeout(fd: cint, address: ptr SockAddr, len: SockLen, ms: cint): bool =
    let fl = fcntl(fd, F_GETFL)
    discard fcntl(fd, F_SETFL, fl or O_NONBLOCK)
    defer: discard fcntl(fd, F_SETFL, fl)
    if connect(SocketHandle(fd), address, len) == 0: return true
    if errno != EINPROGRESS: return false
    var pfd = [TPollfd(fd: fd, events: POLLOUT, revents: 0)]
    if poll(addr pfd[0], 1, ms) <= 0: return false
    var err: cint = 0
    var elen = SockLen(sizeof(cint))
    discard getsockopt(SocketHandle(fd), SOL_SOCKET, SO_ERROR, addr err, addr elen)
    err == 0

  const bsdSun = defined(macosx) or defined(freebsd) or defined(openbsd) or defined(netbsd)
  type
    UnixSockAddr* = object
      ## struct sockaddr_un with the platform's real layout: Nim's posix module
      ## declares sun_path as 92 bytes on macOS, where the kernel allows 104.
      when bsdSun:
        len: uint8
        family: uint8
        path: array[104, char]
      else:
        family: uint16
        path: array[108, char]

  proc unixAddr*(path: string, sa: var UnixSockAddr): bool =
    zeroMem(addr sa, sizeof(sa))
    when bsdSun:
      sa.len = uint8(sizeof(sa))
      sa.family = uint8(AF_UNIX)
    else:
      sa.family = uint16(AF_UNIX)
    if path.len >= sizeof(sa.path): return false
    for i, c in path: sa.path[i] = c
    true

  proc connectUnix(path: string): cint =
    var sa: UnixSockAddr
    if not unixAddr(path, sa): return -1
    let fd = cint(socket(AF_UNIX, SOCK_STREAM, 0))
    if fd < 0: return -1
    if connect(SocketHandle(fd), cast[ptr SockAddr](addr sa), SockLen(sizeof(sa))) != 0:
      discard close(fd)
      return -1
    discard fcntl(fd, F_SETFD, FD_CLOEXEC)
    fd

  proc protoConnect*(address: string): SockFd =
    ## Connect to "unix:/path", "/path" or "host:port" (default port 7777); -1 on failure.
    var path = address
    if address.startsWith("unix:"): path = address[5 .. ^1]
    if path.len > 0 and (path[0] == '/' or path[0] == '.'): return connectUnix(path)
    var host = address
    var port = "7777"
    let colon = address.rfind(':')
    if colon >= 0:
      host = address[0 ..< colon]
      port = address[colon + 1 .. ^1]
    host = host.strip(chars = {'[', ']'})
    var hints: AddrInfo
    hints.ai_socktype = SOCK_STREAM
    var res: ptr AddrInfo
    if getaddrinfo(host.cstring, port.cstring, addr hints, res) != 0: return -1
    defer: freeaddrinfo(res)
    var it = res
    while it != nil:
      let fd = cint(socket(it.ai_family, SOCK_STREAM, 0))
      if fd >= 0:
        if connectTimeout(fd, it.ai_addr, it.ai_addrlen, 3000):
          discard fcntl(fd, F_SETFD, FD_CLOEXEC)
          return fd
        discard close(fd)
      it = it.ai_next
    -1

type
  Conn* = object
    ## Blocking frame reader for clients.
    fd*: SockFd
    inp*: string
    start*: int
    broken*: bool   ## a write failed (EPIPE: the daemon closed first)

proc initConn*(fd: SockFd): Conn = Conn(fd: fd)

proc close*(c: var Conn) =
  if c.fd >= 0:
    closeSock(c.fd)
    c.fd = -1

proc send*(c: var Conn, data: openArray[char]): bool =
  ## False (and the connection marked broken) when the write fails.
  result = writeAllSock(c.fd, data)
  if not result: c.broken = true

proc pollFrame*(c: var Conn, ty: var char, payload: var Slice[int]): bool =
  ## True with the next complete buffered frame: payload is the index range
  ## into c.inp, valid until the next fill. Raises CorruptError.
  let avail = c.inp.len - c.start
  if avail < 4: return false
  let n = rdLe32(c.inp, c.start)
  if n == 0 or n > maxFrame: corrupt()
  if uint64(avail) < 4'u64 + n: return false
  ty = c.inp[c.start + 4]
  payload = (c.start + 5) .. (c.start + 4 + int(n) - 1)
  c.start += 4 + int(n)
  true

proc fill*(c: var Conn, timeoutMs: cint): bool =
  ## Read more bytes (after pollFrame returned false). False on EOF/error;
  ## raises TimeoutError.
  if c.start > 0:
    let rest = c.inp.len - c.start
    if rest > 0: moveMem(addr c.inp[0], addr c.inp[c.start], rest)
    c.inp.setLen(rest)
    c.start = 0
  when isWindows:
    if c.fd < 0: return false
    var pfd = WSAPOLLFD(fd: cast[WinSocket](c.fd), events: POLLIN, revents: 0)
    let pr = WSAPoll(addr pfd, 1, int32(timeoutMs))
    if pr == 0: raise newException(TimeoutError, "Timeout")
    if pr < 0: return WSAGetLastError() == WSAEINTR
    let old = c.inp.len
    c.inp.setLen(old + 65536)
    let k = wsaRecv(cast[WinSocket](c.fd), addr c.inp[old], 65536, 0)
    if k <= 0:
      c.inp.setLen(old)
      return false
    c.inp.setLen(old + int(k))
    true
  else:
    var pfd = [TPollfd(fd: c.fd, events: POLLIN, revents: 0)]
    let pr = poll(addr pfd[0], 1, timeoutMs)
    if pr == 0: raise newException(TimeoutError, "Timeout")
    if pr < 0: return errno == EINTR
    let old = c.inp.len
    c.inp.setLen(old + 65536)
    let k = read(c.fd, addr c.inp[old], 65536)
    if k <= 0:
      c.inp.setLen(old)
      return false
    c.inp.setLen(old + k)
    true

proc await*(c: var Conn, want: char, timeoutMs: cint): string =
  ## Wait for a frame of type `want` (skipping live frames); its payload.
  ## Raises ServerError, ClosedError, TimeoutError or CorruptError.
  while true:
    var ty: char
    var p: Slice[int]
    while c.pollFrame(ty, p):
      if ty == want:
        # one copy of the payload (a slice of a string copies byte by byte)
        result = newString(p.len)
        if p.len > 0: copyMem(addr result[0], addr c.inp[p.a], p.len)
        return
      if ty == respErr:
        eprint("vitals: server error: " & c.inp[p] & "\n")
        raise newException(ServerError, c.inp[p])
    if not c.fill(timeoutMs): raise newException(ClosedError, "Closed")

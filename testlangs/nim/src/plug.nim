## Optional smart plug: whole-machine power at the wall, recorded as `p.wall`.
##
## A background thread polls the plug's local HTTP API (plain HTTP, no auth)
## every `interval` seconds and publishes the last reading atomically;
## readings older than 3 intervals are dropped.
##
##   [plug]
##   type = "shelly"     # shelly (Gen2+/Plus RPC, falls back to Gen1) | tasmota
##   url = "http://192.0.2.10"
##   channel = 0
##   interval = 2

import std/[atomics, strutils, typedthreads]
import sys, config, series, proto
when isWindows:
  import winapi
else:
  import std/posix

type
  PlugKind* = enum
    pkShelly, pkShelly1, pkTasmota

  PlugState = object
    hostport, hostname: string
    kind: PlugKind
    channel, intervalS: uint32
    wattsBits, stampNs: Atomic[uint64]
    stop: Atomic[bool]

  Plug* = ref object
    st: ptr PlugState
    id*: int
    thread: Thread[ptr PlugState]
    started: bool

proc parsePower*(kind: PlugKind, body: string, outp: var float64): bool =
  ## Power in watts from the plug's JSON (number after the kind's key).
  let key = case kind
    of pkShelly: "\"apower\""
    of pkShelly1: "\"power\""
    of pkTasmota: "\"Power\""
  let at = body.find(key)
  if at < 0: return false
  var i = at + key.len
  while i < body.len and body[i] in {' ', ':'}: inc i
  var j = i
  while j < body.len and body[j] in {'0'..'9', '.', '-', 'e', 'E', '+'}: inc j
  var v: float64
  try: v = parseFloat(body[i ..< j])
  except ValueError: return false
  if v != v or v < 0 or v > 100_000: return false
  outp = v
  true

proc httpGet(hostport, hostname, path: string, body: var string): bool =
  ## Minimal HTTP/1.0 GET with 3 s timeouts.
  let fd = protoConnect(hostport)
  if fd < 0: return false
  defer: closeSock(fd)
  when isWindows:
    var ms: DWORD = 3000
    discard wsaSetsockopt(cast[WinSocket](fd), SOL_SOCKET, SO_RCVTIMEO, addr ms, int32(sizeof(ms)))
    discard wsaSetsockopt(cast[WinSocket](fd), SOL_SOCKET, SO_SNDTIMEO, addr ms, int32(sizeof(ms)))
  else:
    var tv = Timeval(tv_sec: posix.Time(3), tv_usec: 0)
    discard setsockopt(SocketHandle(fd), SOL_SOCKET, SO_RCVTIMEO, addr tv, SockLen(sizeof(tv)))
    discard setsockopt(SocketHandle(fd), SOL_SOCKET, SO_SNDTIMEO, addr tv, SockLen(sizeof(tv)))
  let req = "GET " & path & " HTTP/1.0\r\nHost: " & hostname & "\r\nUser-Agent: vitals\r\nConnection: close\r\n\r\n"
  if not writeAllSock(fd, req): return false
  var buf = newString(16 * 1024)
  var n = 0
  while n < buf.len:
    when isWindows:
      let k = int(wsaRecv(cast[WinSocket](fd), addr buf[n], int32(buf.len - n), 0))
    else:
      let k = read(fd, addr buf[n], buf.len - n)
    if k <= 0: break
    n += k
  buf.setLen(n)
  if not buf.startsWith("HTTP/1.") or buf.len < 12 or buf[9] != '2': return false
  let e = buf.find("\r\n\r\n")
  if e < 0: return false
  body = buf[e + 4 .. ^1]
  true

proc readOnce(st: ptr PlugState, w: var float64): bool =
  let path = case st.kind
    of pkShelly: "/rpc/Switch.GetStatus?id=" & $st.channel
    of pkShelly1: "/meter/" & $st.channel
    of pkTasmota: "/cm?cmnd=Status%208"
  var body: string
  if not httpGet(st.hostport, st.hostname, path, body): return false
  parsePower(st.kind, body, w)

proc pollLoop(st: ptr PlugState) {.thread.} =
  var fails = 0'u64
  while not st.stop.load(moAcquire):
    let t0 = monoNs()
    var w: float64
    if readOnce(st, w):
      st.wattsBits.store(cast[uint64](w), moRelease)
      st.stampNs.store(monoNs(), moRelease)
      fails = 0
    else:
      inc fails
      # Shelly Gen1 has no RPC endpoint: switch after a few failures
      if st.kind == pkShelly and fails >= 3: st.kind = pkShelly1
    # sleep in small steps so shutdown is quick; back off when failing
    let periodMs = uint64(st.intervalS) * 1000 * min(fails + 1, 15)
    while not st.stop.load(moAcquire) and (monoNs() - t0) div 1_000_000 < periodMs: sleepMs(100)

proc newPlug*(cfg: PlugCfg, reg: Registry): Plug =
  ## nil when the URL is unusable (https, empty, too long).
  var url = cfg.url
  if url.startsWith("http://"): url = url[7 .. ^1]
  if url.startsWith("https://"): return nil
  let slash = url.find('/')
  if slash >= 0: url = url[0 ..< slash]
  if url.len == 0 or url.len > 200: return nil
  let hasPort = url.rfind(':') >= 0 and url[0] != '['
  let st = cast[ptr PlugState](allocShared0(sizeof(PlugState)))
  st.hostport = url & (if hasPort: "" else: ":80")
  st.hostname = if hasPort: url[0 ..< url.rfind(':')] else: url
  st.kind = if cfg.kind == "tasmota": pkTasmota elif cfg.kind == "shelly1": pkShelly1 else: pkShelly
  st.channel = cfg.channel
  st.intervalS = max(cfg.interval, 1'u32)
  Plug(st: st, id: reg.add("p.wall", 10))

proc sample*(p: Plug, s: var Sample) =
  if not p.started:
    createThread(p.thread, pollLoop, p.st)
    p.started = true
  let stamp = p.st.stampNs.load(moAcquire)
  if stamp == 0 or monoNs() - stamp > 3'u64 * uint64(p.st.intervalS) * 1_000_000_000'u64: return
  s.setF(p.id, 10, cast[float64](p.st.wattsBits.load(moAcquire)))

proc close*(p: Plug) =
  p.st.stop.store(true, moRelease)
  if p.started: joinThread(p.thread)
  reset(p.st.hostport)
  reset(p.st.hostname)
  deallocShared(p.st)

## Shared helpers: byte buffers, a bounds-checked reader, CRC32, files, time,
## Zig-compatible float formatting and buffered stdout.
##
## Byte buffers are plain `string`s (Nim strings may hold any byte), which
## keeps file and socket I/O free of conversions.

import std/[posix, strutils, math, os]

const
  isLinux* = defined(linux)
  isMacos* = defined(macosx)
  versionString* = "0.1.0"
  MISSING* = low(int64)      ## missing slot inside i64 columns
  NONE32* = low(int32)       ## missing value on the wire

when not (isLinux or isMacos):
  {.error: "vitals supports Linux and macOS".}

type
  CorruptError* = object of CatchableError
  SysError* = object of CatchableError

proc cRename*(a, b: cstring): cint {.importc: "rename", header: "<stdio.h>".}

proc corrupt*() {.noreturn, noinline.} =
  raise newException(CorruptError, "Corrupt")

# ---------------------------------------------------------------- integers

template wrapAdd*(a, b: int64): int64 = cast[int64](cast[uint64](a) + cast[uint64](b))
template wrapSub*(a, b: int64): int64 = cast[int64](cast[uint64](a) - cast[uint64](b))
template wrapMul*(a, b: int64): int64 = cast[int64](cast[uint64](a) * cast[uint64](b))

proc zigzag*(v: int64): uint64 {.inline.} =
  cast[uint64](v) shl 1 xor cast[uint64](ashr(v, 63))

proc unzigzag*(u: uint64): int64 {.inline.} =
  cast[int64](u shr 1) xor (0'i64 - cast[int64](u and 1))

proc floorDiv64*(a, b: int64): int64 {.inline.} =
  ## Zig @divFloor for b != 0 (no overflow for b > 0).
  result = a div b
  if (a mod b != 0) and ((a < 0) != (b < 0)): dec result

proc floorMod64*(a, b: int64): int64 {.inline.} = a - floorDiv64(a, b) * b

proc satAdd*(a, b: int64): int64 =
  if b > 0 and a > high(int64) - b: return high(int64)
  if b < 0 and a < low(int64) - b: return low(int64)
  a + b

proc satSub*(a, b: int64): int64 =
  if b < 0 and a > high(int64) + b: return high(int64)
  if b > 0 and a < low(int64) + b: return low(int64)
  a - b

proc satMul*(a, b: int64): int64 =
  if a == 0 or b == 0: return 0
  let r = cast[int64](cast[uint64](a) * cast[uint64](b))
  if r div b != a or (a == -1 and b == low(int64)) or (b == -1 and a == low(int64)):
    return (if (a < 0) == (b < 0): high(int64) else: low(int64))
  r

const saneLimit* = 1'i64 shl 62

proc utf8Prefix*(s: string, n: int): string =
  ## The longest prefix of s of at most n bytes that does not end inside a
  ## UTF-8 sequence (Zig main sys.utf8Prefix).
  if s.len <= n: return s
  var e = n
  while e > 0 and (ord(s[e]) and 0xC0) == 0x80: dec e
  s[0 ..< e]

proc cutText*(s: string, cap: int): string =
  ## Text for a cap-byte buffer (Zig sys.fmtCut): kept whole when it fits,
  ## otherwise cut rather than dropped: the longest prefix that ends on a
  ## UTF-8 boundary and leaves room for "…" (3 bytes), then "…". A cap
  ## under 3 keeps the cut prefix only.
  if s.len <= cap: return s
  const ell = "\u2026"
  if cap < ell.len: return utf8Prefix(s[0 ..< cap], max(cap - 1, 0))
  utf8Prefix(s, cap - ell.len) & ell

proc satAddU*(a, b: uint64): uint64 {.inline.} =
  if a > high(uint64) - b: high(uint64) else: a + b
proc saneTime*(t: int64): bool {.inline.} =
  ## Untrusted times beyond +-2^62 s are rejected before any arithmetic.
  t > -(1'i64 shl 62) and t < (1'i64 shl 62)

proc clamp32*(v: int64): int32 {.inline.} =
  int32(clamp(v, int64(low(int32)) + 1, int64(high(int32))))

proc f2i*(x: float64): int64 =
  ## round(x) to i64, saturating (NaN -> 0).
  if x.isNaN: return 0
  let r = round(x)
  if r >= 9223372036854775807.0: return high(int64)
  if r <= -9223372036854775808.0: return low(int64)
  int64(r)

proc satI64*(v: float64): int64 =
  ## Zig sys.satI64: truncating float -> i64 that cannot fail.
  if v.isNaN: return 0
  if v >= 9223372036854775808.0: return high(int64)
  if v <= -9223372036854775808.0: return low(int64)
  int64(v)

proc clampInt*(v: float64, max: int): int =
  ## Float to int clamped to [0, max] (NaN is 0), truncating.
  if v.isNaN or v <= 0: return 0
  if v >= float64(max): return max
  int(v)

# ---------------------------------------------------------------- buffers

proc addByte*(b: var string, v: uint8) {.inline.} = b.add char(v)

proc addVarint*(b: var string, v0: uint64) =
  var v = v0
  while v >= 0x80'u64:
    b.add char((v and 0x7f) or 0x80)
    v = v shr 7
  b.add char(v)

proc addSvarint*(b: var string, v: int64) {.inline.} = b.addVarint(zigzag(v))

proc addU16*(b: var string, v: uint16) =
  b.add char(v and 0xff); b.add char(v shr 8)

proc addU32*(b: var string, v: uint32) =
  for i in 0..3: b.add char((v shr (8*i)) and 0xff)

proc addU64*(b: var string, v: uint64) =
  for i in 0..7: b.add char((v shr (8*i)) and 0xff)

proc addI32*(b: var string, v: int32) {.inline.} = b.addU32(cast[uint32](v))
proc addI64*(b: var string, v: int64) {.inline.} = b.addU64(cast[uint64](v))

proc addStrV*(b: var string, s: openArray[char]) =
  ## varint length + bytes
  b.addVarint(uint64(s.len))
  for c in s: b.add c

proc addStr16*(b: var string, s: openArray[char]) =
  let n = min(s.len, 0xffff)
  b.addU16(uint16(n))
  for i in 0 ..< n: b.add s[i]

proc rdLe16*(s: openArray[char], at: int): uint16 {.inline.} =
  uint16(s[at]) or (uint16(s[at+1]) shl 8)

proc rdLe32*(s: openArray[char], at: int): uint32 {.inline.} =
  uint32(s[at]) or (uint32(s[at+1]) shl 8) or (uint32(s[at+2]) shl 16) or (uint32(s[at+3]) shl 24)

proc rdLe64*(s: openArray[char], at: int): uint64 {.inline.} =
  uint64(rdLe32(s, at)) or (uint64(rdLe32(s, at+4)) shl 32)

proc wrLe32*(s: var string, at: int, v: uint32) =
  for i in 0..3: s[at+i] = char((v shr (8*i)) and 0xff)

# ---------------------------------------------------------------- reader

type
  Reader* = object
    ## Bounds-checked cursor over bytes owned by someone else (a string that
    ## must outlive the reader). Every read raises CorruptError when short.
    p*: ptr UncheckedArray[char]
    len*, pos*: int

proc initReader*(s: openArray[char]): Reader =
  Reader(p: (if s.len > 0: cast[ptr UncheckedArray[char]](unsafeAddr s[0]) else: nil), len: s.len, pos: 0)

proc initReader*(p: ptr UncheckedArray[char], len: int): Reader =
  Reader(p: p, len: len, pos: 0)

proc rest*(r: Reader): int {.inline.} = r.len - r.pos

proc readByte*(r: var Reader): uint8 {.inline.} =
  if r.pos >= r.len: corrupt()
  result = uint8(r.p[r.pos])
  inc r.pos

proc skip*(r: var Reader, n: int) =
  if n < 0 or n > r.rest: corrupt()
  r.pos += n

proc sub*(r: var Reader, n: int): Reader =
  ## Take n bytes as a new reader.
  if n < 0 or n > r.rest: corrupt()
  result = Reader(p: cast[ptr UncheckedArray[char]](addr r.p[r.pos]), len: n, pos: 0)
  r.pos += n

proc takeStr*(r: var Reader, n: int): string =
  if n < 0 or n > r.rest: corrupt()
  result = newString(n)
  if n > 0: copyMem(addr result[0], addr r.p[r.pos], n)
  r.pos += n

proc varint*(r: var Reader): uint64 =
  var shift = 0
  while true:
    let b = r.readByte()
    if shift == 63 and b > 1: corrupt()
    result = result or (uint64(b and 0x7f) shl shift)
    if (b and 0x80) == 0: return
    shift += 7
    if shift > 63: corrupt()

proc svarint*(r: var Reader): int64 {.inline.} = unzigzag(r.varint())

proc u16*(r: var Reader): uint16 =
  if r.rest < 2: corrupt()
  result = uint16(r.p[r.pos]) or (uint16(r.p[r.pos+1]) shl 8)
  r.pos += 2

proc u32*(r: var Reader): uint32 =
  if r.rest < 4: corrupt()
  for i in 0..3: result = result or (uint32(r.p[r.pos+i]) shl (8*i))
  r.pos += 4

proc u64*(r: var Reader): uint64 =
  if r.rest < 8: corrupt()
  for i in 0..7: result = result or (uint64(r.p[r.pos+i]) shl (8*i))
  r.pos += 8

proc i32*(r: var Reader): int32 {.inline.} = cast[int32](r.u32())
proc i64*(r: var Reader): int64 {.inline.} = cast[int64](r.u64())

proc strV*(r: var Reader): string =
  ## varint length + bytes
  let n = r.varint()
  if n > uint64(r.rest): corrupt()
  r.takeStr(int(n))

proc str16*(r: var Reader): string =
  let n = int(r.u16())
  r.takeStr(n)

# ---------------------------------------------------------------- crc32

proc makeCrcTable(): array[256, uint32] =
  for i in 0 ..< 256:
    var c = uint32(i)
    for _ in 0 ..< 8:
      c = if (c and 1) != 0: 0xEDB88320'u32 xor (c shr 1) else: c shr 1
    result[i] = c

const crcTable = makeCrcTable()

proc crc32*(data: openArray[char]): uint32 =
  var c = 0xFFFFFFFF'u32
  for ch in data:
    c = crcTable[(c xor uint32(ch)) and 0xff] xor (c shr 8)
  c xor 0xFFFFFFFF'u32

proc crc32*(p: ptr UncheckedArray[char], n: int): uint32 =
  var c = 0xFFFFFFFF'u32
  for i in 0 ..< n:
    c = crcTable[(c xor uint32(p[i])) and 0xff] xor (c shr 8)
  c xor 0xFFFFFFFF'u32

# ---------------------------------------------------------------- files

proc errnoStr*(): string = $strerror(errno)

proc writeAllFd*(fd: cint, data: openArray[char]): bool =
  var off = 0
  while off < data.len:
    let r = posix.write(fd, unsafeAddr data[off], data.len - off)
    if r < 0:
      if errno == EINTR: continue
      return false
    off += r
  true

proc readFileMax*(path: string, max: int, outp: var string): bool =
  ## Read a whole file (at most `max` bytes, else fail). False when unreadable.
  let fd = posix.open(path.cstring, O_RDONLY or O_CLOEXEC)
  if fd < 0: return false
  defer: discard posix.close(fd)
  outp.setLen(0)
  var off = 0
  while true:
    if outp.len < off + 65536: outp.setLen(off + 65536)
    let r = posix.read(fd, addr outp[off], outp.len - off)
    if r < 0:
      if errno == EINTR: continue
      outp.setLen(off)
      return false
    if r == 0: break
    off += r
    if off > max:
      outp.setLen(off)
      return false
  outp.setLen(off)
  true

proc readFileOpt*(path: string, max = 256 shl 20): (bool, string) =
  var s: string
  let ok = readFileMax(path, max, s)
  (ok, s)

proc preadAll*(fd: cint, buf: var string): int =
  ## pread from offset 0 into buf (its length is the capacity); returns bytes
  ## read or -1. /proc and sysfs regenerate content on each read.
  var n = 0
  while n < buf.len:
    let r = pread(fd, addr buf[n], buf.len - n, Off(n))
    if r < 0:
      if errno == EINTR: continue
      return -1
    if r == 0: break
    n += r
  n

proc readSmall*(path: string): string =
  ## Read a small file (sysfs attribute), trimmed; "" when unreadable.
  let fd = posix.open(path.cstring, O_RDONLY or O_CLOEXEC)
  if fd < 0: return ""
  defer: discard posix.close(fd)
  var buf = newString(4096)
  let n = preadAll(fd, buf)
  if n < 0: return ""
  buf.setLen(n)
  buf.strip()

proc readSmallOpt*(path: string, ok: var bool): string =
  let fd = posix.open(path.cstring, O_RDONLY or O_CLOEXEC)
  ok = fd >= 0
  if fd < 0: return ""
  defer: discard posix.close(fd)
  var buf = newString(4096)
  let n = preadAll(fd, buf)
  if n < 0:
    ok = false
    return ""
  buf.setLen(n)
  buf.strip()

proc mkdirp*(path: string): bool =
  ## mkdir -p with mode 0700.
  var i = 1
  while i <= path.len:
    if i == path.len or path[i] == '/':
      let p = path[0 ..< i]
      if mkdir(p.cstring, 0o700) != 0 and errno != EEXIST: return false
    inc i
  true

when defined(macosx):
  var F_FULLFSYNC {.importc, header: "<fcntl.h>".}: cint

proc fsyncFull*(fd: cint): cint =
  ## Make a file's data and metadata durable, like fsync. On macOS fsync()
  ## only hands the data to the drive, which may keep it in its write cache;
  ## F_FULLFSYNC also flushes that cache. It falls back to fsync() where the
  ## file system does not support it.
  when defined(macosx):
    if fcntl(fd, F_FULLFSYNC) == 0: return 0
  fsync(fd)

proc fsyncDir*(dir: string) =
  let fd = posix.open(dir.cstring, O_RDONLY or O_CLOEXEC)
  if fd < 0: return
  discard fsyncFull(fd)
  discard posix.close(fd)

proc writeAtomic*(dir, name: string, data: openArray[char]): bool =
  ## Write dir/name atomically: temp file, fsync, rename, fsync dir.
  let tmp = dir & "/.tmp-" & name
  let final = dir & "/" & name
  let fd = posix.open(tmp.cstring, O_WRONLY or O_CREAT or O_TRUNC or O_CLOEXEC, 0o600)
  if fd < 0: return false
  var ok = writeAllFd(fd, data) and fsyncFull(fd) == 0
  discard posix.close(fd)
  if ok: ok = cRename(tmp.cstring, final.cstring) == 0
  if not ok:
    discard unlink(tmp.cstring)
    return false
  fsyncDir(dir)
  true

proc pathExists*(p: string): bool = access(p.cstring, F_OK) == 0

proc fileSize*(p: string): int64 =
  var st: Stat
  if stat(p.cstring, st) != 0: return -1
  int64(st.st_size)

proc mtimeNs*(p: string): int64 =
  var st: Stat
  if stat(p.cstring, st) != 0: return low(int64)
  int64(st.st_mtim.tv_sec) * 1_000_000_000 + int64(st.st_mtim.tv_nsec)

proc listDir*(path: string): seq[string] =
  ## Entry names (without . and ..); empty when it cannot be opened.
  let d = opendir(path.cstring)
  if d == nil: return
  while true:
    let e = readdir(d)
    if e == nil: break
    let name = $cast[cstring](addr e.d_name[0])
    if name == "." or name == "..": continue
    result.add name
  discard closedir(d)

proc dirExists*(path: string): bool =
  let d = opendir(path.cstring)
  if d == nil: return false
  discard closedir(d)
  true

proc rmTree*(path: string) =
  ## Test helper: remove a directory tree.
  for name in listDir(path):
    let p = path & "/" & name
    if unlink(p.cstring) != 0: rmTree(p)
  discard rmdir(path.cstring)

# ---------------------------------------------------------------- time

proc nowS*(): int64 =
  var ts: Timespec
  discard clock_gettime(CLOCK_REALTIME, ts)
  int64(ts.tv_sec)

proc nowNs*(): int64 =
  var ts: Timespec
  discard clock_gettime(CLOCK_REALTIME, ts)
  int64(ts.tv_sec) * 1_000_000_000 + int64(ts.tv_nsec)

proc monoNs*(): uint64 =
  var ts: Timespec
  discard clock_gettime(CLOCK_MONOTONIC, ts)
  uint64(ts.tv_sec) * 1_000_000_000'u64 + uint64(ts.tv_nsec)

proc sleepMs*(ms: uint64) =
  var ts = Timespec(tv_sec: Time(ms div 1000), tv_nsec: int((ms mod 1000) * 1_000_000))
  while nanosleep(ts, ts) != 0 and errno == EINTR: discard

proc parseDuration*(s: string): int64 =
  ## 30s 15m 12h 7d 2w 3mo 1y (bare number = seconds) -> seconds, or -1.
  var i = 0
  while i < s.len and s[i] in {'0'..'9'}: inc i
  if i == 0 or i > 18: return -1
  var n = 0'i64
  for k in 0 ..< i: n = n * 10 + int64(ord(s[k]) - ord('0'))
  let u = s[i .. ^1]
  let mult: int64 =
    case u
    of "", "s": 1
    of "m", "min": 60
    of "h": 3600
    of "d": 86400
    of "w": 7 * 86400
    of "mo": 30 * 86400
    of "y": 365 * 86400
    else: return -1
  if n > high(int64) div mult: return -1
  n * mult

proc numField(s: string, at, n: int, outp: var cint): bool =
  var v = 0
  if at + n > s.len: return false
  for i in at ..< at + n:
    if s[i] notin {'0'..'9'}: return false
    v = v * 10 + (ord(s[i]) - ord('0'))
  outp = cint(v)
  true

proc parseTime*(s: string, now: int64, outp: var int64): bool =
  ## Epoch seconds, a duration back from now, or local YYYY-MM-DD[THH:MM[:SS]].
  let d = parseDuration(s)
  if d >= 0:
    if s.find({'s', 'm', 'h', 'd', 'w', 'y'}) < 0 and d > 1_000_000_000: outp = d
    else: outp = now - d
    return true
  if s.len < 10 or s[4] != '-' or s[7] != '-': return false
  var tm: Tm
  var y, m, dd: cint
  if not numField(s, 0, 4, y) or not numField(s, 5, 2, m) or not numField(s, 8, 2, dd): return false
  tm.tm_year = y - 1900
  tm.tm_mon = m - 1
  tm.tm_mday = dd
  tm.tm_isdst = -1
  if s.len >= 16 and (s[10] == 'T' or s[10] == ' '):
    if not numField(s, 11, 2, tm.tm_hour) or not numField(s, 14, 2, tm.tm_min): return false
    if s.len >= 19 and not numField(s, 17, 2, tm.tm_sec): tm.tm_sec = 0
  outp = int64(mktime(tm))
  true

proc localTm*(t: int64): Tm =
  # years 0..9999 only (Zig main): times can come from another host or disk
  var tt = Time(clamp(t, -62_167_219_200'i64 + 86400, 253_402_300_799'i64 - 86400))
  discard localtime_r(tt, result)

proc pad2(v: int): string =
  if v < 10: "0" & $v else: $v

proc fmtLocal*(t: int64): string =
  ## "2026-12-06 14:05" in local time.
  let tm = localTm(t)
  align($(tm.tm_year + 1900), 4, '0') & "-" & pad2(tm.tm_mon + 1) & "-" & pad2(tm.tm_mday) & " " &
    pad2(tm.tm_hour) & ":" & pad2(tm.tm_min)

proc hostnameShort*(): string =
  var buf = newString(256)
  if gethostname(cstring(buf), 256) != 0: return "localhost"
  result = $cstring(buf)
  let dot = result.find('.')
  if dot >= 0: result.setLen(dot)

proc getenvOr*(name, dflt: string): string =
  if existsEnv(name): getEnv(name) else: dflt

proc homePath*(rel: string): string = getenvOr("HOME", "/tmp") & "/" & rel

# ---------------------------------------------------------------- Zig float formatting

proc shortest(v: float64, mant: var uint64, exp10: var int) =
  ## Shortest round-trip decimal digits of v >= 0: v = mant * 10^exp10.
  var s = $v       # Nim 2: shortest round-trip, e.g. "0.1", "1e+22", "12.0"
  var m = 0'u64
  var nd = 0
  var dot = -1
  var e = 0
  var i = 0
  while i < s.len:
    let c = s[i]
    if c == '.': dot = nd
    elif c in {'0'..'9'}:
      m = m * 10 + uint64(ord(c) - ord('0'))
      inc nd
    elif c == 'e' or c == 'E':
      e = parseInt(s[i+1 .. ^1])
      break
    inc i
  if dot < 0: dot = nd
  # value = digits * 10^(e - (nd - dot))
  var ex = e - (nd - dot)
  while m != 0 and m mod 10 == 0:
    m = m div 10
    inc ex
  if m == 0:
    mant = 0; exp10 = 0
    return
  mant = m
  exp10 = ex

proc decLen(v: uint64): int =
  result = 1
  var x = v
  while x >= 10:
    x = x div 10
    inc result

proc zfmt*(v: float64, prec = -1): string =
  ## Format like Zig's "{d}" (prec < 0) and "{d:.N}": shortest round-trip digits
  ## in plain decimal; with prec those digits are rounded half up.
  if v.isNaN: return (if signbit(v): "-nan" else: "nan")
  if classify(v) in {fcInf, fcNegInf}: return (if v < 0: "-inf" else: "inf")
  let neg = signbit(v)
  var m: uint64
  var e: int
  shortest(abs(v), m, e)
  var olen = decLen(m)
  if prec >= 0:
    var roundDigit = 0
    if e > 0:
      roundDigit = (olen - 1) + prec + e
    else:
      let minExp = -e
      if prec + olen > minExp: roundDigit = prec + olen - minExp
    if roundDigit < olen:
      for i in roundDigit + 1 ..< olen:
        m = m div 10
        inc e
      if m mod 10 >= 5:
        m = m div 10 + 1
        inc e
        if m == 0:
          m = m div 10
          inc e
    olen = decLen(m)
  let digits = $m
  result = ""
  if neg: result.add '-'
  let dp = e + olen
  if dp <= 0:
    result.add "0."
    let dpi = result.len
    for i in 0 ..< -dp: result.add '0'
    result.add digits[0 ..< olen]
    if prec >= 0:
      let written = result.len - dpi
      for i in written ..< prec: result.add '0'
      result.setLen(dpi + prec - (if prec == 0: 1 else: 0))
  elif dp >= olen:
    result.add digits[0 ..< olen]
    for i in olen ..< dp: result.add '0'
    if prec > 0:
      result.add '.'
      for i in 0 ..< prec: result.add '0'
  else:
    result.add digits[0 ..< dp]
    result.add '.'
    let dpi = result.len
    result.add digits[dp ..< olen]
    if prec >= 0:
      let written = olen - dp
      for i in written ..< prec: result.add '0'
      result.setLen(dpi + prec - (if prec == 0: 1 else: 0))

proc humanBytes*(n: float64): string =
  const units = ["B", "KiB", "MiB", "GiB", "TiB"]
  var v = n
  var i = 0
  while abs(v) >= 1024 and i + 1 < units.len:
    v /= 1024
    inc i
  if i == 0: zfmt(v, 0) & " B" else: zfmt(v, 1) & " " & units[i]

proc padL*(s: string, w: int): string =
  ## left-aligned in w columns (bytes)
  if s.len >= w: s else: s & spaces(w - s.len)

proc padR*(s: string, w: int): string =
  if s.len >= w: s else: spaces(w - s.len) & s

# ---------------------------------------------------------------- stdout

var outBuf: string

proc outFlush*() =
  if outBuf.len > 0:
    discard writeAllFd(1, outBuf)
    outBuf.setLen(0)

proc outWrite*(s: openArray[char]) =
  for c in s: outBuf.add c
  if outBuf.len >= 8192: outFlush()

proc eprint*(s: string) =
  discard writeAllFd(2, s)

type
  Ifaddrs* {.importc: "struct ifaddrs", header: "<ifaddrs.h>", incompleteStruct.} = object
    ifa_next*: ptr Ifaddrs
    ifa_name*: cstring
    ifa_flags*: cuint
    ifa_addr*: ptr SockAddr
    ifa_data*: pointer

proc getifaddrs*(p: ptr ptr Ifaddrs): cint {.importc, header: "<ifaddrs.h>".}
proc freeifaddrs*(p: ptr Ifaddrs) {.importc, header: "<ifaddrs.h>".}

proc ipv4Of*(name: string): string =
  ## First IPv4 address of interface `name` as dotted text, or "".
  var head: ptr Ifaddrs
  if getifaddrs(addr head) != 0: return ""
  defer: freeifaddrs(head)
  var it = head
  while it != nil:
    if it.ifa_addr != nil and $it.ifa_name == name and it.ifa_addr.sa_family == TSa_Family(AF_INET):
      let a = cast[ptr Sockaddr_in](it.ifa_addr)
      var buf = newString(32)
      if inet_ntop(AF_INET, addr a.sin_addr, cstring(buf), 32) != nil:
        return $cstring(buf)
    it = it.ifa_next
  ""

proc isLocalAddr*(address: string): bool =
  ## True when "host:port" or "host" names this machine.
  let i = address.rfind(':')
  let host = if i >= 0: address[0 ..< i] else: address
  if host == "localhost" or host.startsWith("127."): return true
  var head: ptr Ifaddrs
  if getifaddrs(addr head) != 0: return false
  defer: freeifaddrs(head)
  var it = head
  while it != nil:
    if it.ifa_addr != nil and it.ifa_addr.sa_family == TSa_Family(AF_INET):
      let a = cast[ptr Sockaddr_in](it.ifa_addr)
      var buf = newString(32)
      if inet_ntop(AF_INET, addr a.sin_addr, cstring(buf), 32) != nil and $cstring(buf) == host:
        return true
    it = it.ifa_next
  false


proc posixRename*(a, b: string): bool = cRename(a.cstring, b.cstring) == 0
proc posixUnlink*(p: string): bool = unlink(p.cstring) == 0

proc addBytes*(s: var string, a: openArray[char]) =
  ## Append raw bytes (string.add has no openArray[char] overload).
  if a.len == 0: return
  let old = s.len
  s.setLen(old + a.len)
  copyMem(addr s[old], unsafeAddr a[0], a.len)

const
  jobsMsgOff* = "job tracking is off on this host (jobs = false in its vitals config)"
    ## job tracking is off in the daemon's config
  jobsMsgOld* = "this host's vitals daemon does not track agent-coord jobs (an older version)"
    ## the daemon predates job tracking on this OS (no `jobs` info key)
  jobsMsgNoAgentCoord* = "agent-coord not found on this host (no state.json): no jobs to track"
    ## no agent-coord state on the host: agent-coord is optional

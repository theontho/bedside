## Shared helpers: byte buffers, a bounds-checked reader, CRC32, files, time,
## Zig-compatible float formatting and buffered stdout.
##
## Byte buffers are plain `string`s (Nim strings may hold any byte), which
## keeps file and socket I/O free of conversions.

import std/[strutils, math, os, formatfloat]

const
  isLinux* = defined(linux)
  isMacos* = defined(macosx)
  isWindows* = defined(windows)
  versionString* = "0.1.0"
  MISSING* = low(int64)      ## missing slot inside i64 columns
  NONE32* = low(int32)       ## missing value on the wire

when not (isLinux or isMacos or isWindows):
  {.error: "vitals supports Linux, macOS and Windows".}

when isWindows:
  import winapi
else:
  import std/posix

type
  CorruptError* = object of CatchableError
  SysError* = object of CatchableError
  SockFd* = when isWindows: int else: cint
  OsFile* = when isWindows: HANDLE else: cint

const
  invalidFile* = when isWindows: INVALID_HANDLE_VALUE else: -1.cint

proc fileValid*(h: OsFile): bool {.inline.} =
  when isWindows: h != INVALID_HANDLE_VALUE and h != nil
  else: h >= 0

when not isWindows:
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
  let at = b.len
  b.setLen(at + 4)
  for i in 0..3: b[at+i] = char((v shr (8*i)) and 0xff)

proc addU64*(b: var string, v: uint64) =
  let at = b.len
  b.setLen(at + 8)
  for i in 0..7: b[at+i] = char((v shr (8*i)) and 0xff)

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

proc wrLe32*(s: var string, at: int, v: uint32) {.inline.} =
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

# Slicing-by-8 (Intel): eight 256-entry tables, eight bytes per step, then
# byte at a time for the tail. Nim's stdlib has no CRC-32; this is the same
# hand-written algorithm as the other ports without one.

proc makeCrcTables(): array[8, array[256, uint32]] =
  for i in 0 ..< 256:
    var c = uint32(i)
    for _ in 0 ..< 8:
      c = if (c and 1) != 0: 0xEDB88320'u32 xor (c shr 1) else: c shr 1
    result[0][i] = c
  for i in 0 ..< 256:
    var c = result[0][i]
    for k in 1 ..< 8:
      c = result[0][c and 0xff] xor (c shr 8)
      result[k][i] = c

const crcT = makeCrcTables()

proc crc32*(p: ptr UncheckedArray[char], n: int): uint32 =
  var c = 0xFFFFFFFF'u32
  var i = 0
  while i + 8 <= n:
    var one, two: uint32
    when cpuEndian == littleEndian:
      copyMem(addr one, addr p[i], 4)
      copyMem(addr two, addr p[i + 4], 4)
    else:
      one = uint32(p[i]) or (uint32(p[i+1]) shl 8) or (uint32(p[i+2]) shl 16) or (uint32(p[i+3]) shl 24)
      two = uint32(p[i+4]) or (uint32(p[i+5]) shl 8) or (uint32(p[i+6]) shl 16) or (uint32(p[i+7]) shl 24)
    one = one xor c
    c = crcT[7][one and 0xff] xor crcT[6][(one shr 8) and 0xff] xor
        crcT[5][(one shr 16) and 0xff] xor crcT[4][one shr 24] xor
        crcT[3][two and 0xff] xor crcT[2][(two shr 8) and 0xff] xor
        crcT[1][(two shr 16) and 0xff] xor crcT[0][two shr 24]
    i += 8
  while i < n:
    c = crcT[0][(c xor uint32(p[i])) and 0xff] xor (c shr 8)
    inc i
  c xor 0xFFFFFFFF'u32

proc crc32*(data: openArray[char]): uint32 =
  if data.len == 0: return 0
  crc32(cast[ptr UncheckedArray[char]](unsafeAddr data[0]), data.len)

# ---------------------------------------------------------------- files

when isWindows:
  type
    CTm* {.importc: "struct tm", header: "<time.h>".} = object
      tm_sec*: cint
      tm_min*: cint
      tm_hour*: cint
      tm_mday*: cint
      tm_mon*: cint
      tm_year*: cint
      tm_wday*: cint
      tm_yday*: cint
      tm_isdst*: cint
    Tm* = CTm
  proc cMktime(tm: ptr CTm): int64 {.importc: "mktime", header: "<time.h>".}
  proc cLocaltime(t: ptr int64): ptr CTm {.importc: "localtime", header: "<time.h>".}

  var lastWinErr: DWORD = 0

  proc errnoStr*(): string =
    let e = if lastWinErr != 0: lastWinErr else: GetLastError()
    "winerr " & $e

  proc lastErrNotFound*(): bool =
    let e = if lastWinErr != 0: lastWinErr else: GetLastError()
    e == ERROR_FILE_NOT_FOUND or e == ERROR_PATH_NOT_FOUND

  proc writeAllHandle*(h: HANDLE, data: openArray[char]): bool =
    if data.len == 0: return true
    var off = 0
    while off < data.len:
      var n: DWORD = 0
      let chunk = min(data.len - off, 1 shl 20)
      if WriteFile(h, unsafeAddr data[off], DWORD(chunk), addr n, nil) == 0:
        lastWinErr = GetLastError()
        return false
      if n == 0: return false
      off += int(n)
    true

  proc writeAllFd*(fd: cint, data: openArray[char]): bool =
    let h = if fd == 1: GetStdHandle(STD_OUTPUT_HANDLE)
            elif fd == 2: GetStdHandle(STD_ERROR_HANDLE)
            else: INVALID_HANDLE_VALUE
    if h == INVALID_HANDLE_VALUE or h == nil: return false
    writeAllHandle(h, data)

  proc writeAllSock*(fd: SockFd, data: openArray[char]): bool =
    if data.len == 0: return true
    var off = 0
    while off < data.len:
      let chunk = min(data.len - off, 1 shl 20)
      let r = wsaSend(cast[WinSocket](fd), unsafeAddr data[off], int32(chunk), 0)
      if r <= 0:
        if r < 0 and WSAGetLastError() == WSAEINTR: continue
        return false
      off += int(r)
    true

  proc closeSock*(fd: SockFd) =
    if fd >= 0: discard wsaClose(cast[WinSocket](fd))

  proc openWriteTrunc*(path: string): OsFile =
    let w = toWide(path)
    result = CreateFileW(unsafeAddr w[0], GENERIC_WRITE, FILE_SHARE_READ or FILE_SHARE_WRITE,
                         nil, CREATE_ALWAYS, FILE_ATTRIBUTE_NORMAL, nil)
    if result == INVALID_HANDLE_VALUE: lastWinErr = GetLastError()

  proc openWriteAppend*(path: string): OsFile =
    let w = toWide(path)
    result = CreateFileW(unsafeAddr w[0], 0x0000_0004'u32, FILE_SHARE_READ or FILE_SHARE_WRITE,
                         nil, OPEN_ALWAYS, FILE_ATTRIBUTE_NORMAL, nil)
    if result == INVALID_HANDLE_VALUE: lastWinErr = GetLastError()

  proc closeFile*(h: var OsFile) =
    if fileValid(h):
      discard CloseHandle(h)
      h = INVALID_HANDLE_VALUE

  proc writeAllFile*(h: OsFile, data: openArray[char]): bool =
    writeAllHandle(h, data)

  proc fsyncFile*(h: OsFile): bool =
    FlushFileBuffers(h) != 0

  proc openLockFile*(path: string, alreadyRunning: var bool): OsFile =
    alreadyRunning = false
    let w = toWide(path)
    let h = CreateFileW(unsafeAddr w[0], GENERIC_READ or GENERIC_WRITE,
                        FILE_SHARE_READ or FILE_SHARE_WRITE, nil, OPEN_ALWAYS,
                        FILE_ATTRIBUTE_NORMAL, nil)
    if h == INVALID_HANDLE_VALUE:
      lastWinErr = GetLastError()
      return INVALID_HANDLE_VALUE
    var ov: OVERLAPPED
    if LockFileEx(h, LOCKFILE_EXCLUSIVE_LOCK or LOCKFILE_FAIL_IMMEDIATELY, 0, 1, 0, addr ov) == 0:
      lastWinErr = GetLastError()
      alreadyRunning = true
      discard CloseHandle(h)
      return INVALID_HANDLE_VALUE
    h

  proc closeLockFile*(h: var OsFile) = closeFile(h)

  proc readFileMax*(path: string, max: int, outp: var string): bool =
    let w = toWide(path)
    let h = CreateFileW(unsafeAddr w[0], GENERIC_READ,
                        FILE_SHARE_READ or FILE_SHARE_WRITE or FILE_SHARE_DELETE,
                        nil, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, nil)
    if h == INVALID_HANDLE_VALUE:
      lastWinErr = GetLastError()
      return false
    defer: discard CloseHandle(h)
    outp.setLen(0)
    var off = 0
    while true:
      if outp.len < off + 65536: outp.setLen(off + 65536)
      var n: DWORD = 0
      if ReadFile(h, addr outp[off], DWORD(outp.len - off), addr n, nil) == 0:
        lastWinErr = GetLastError()
        outp.setLen(off)
        return false
      if n == 0: break
      off += int(n)
      if off > max:
        outp.setLen(off)
        return false
    outp.setLen(off)
    lastWinErr = 0
    true

  proc readFileOpt*(path: string, max = 256 shl 20): (bool, string) =
    var s: string
    let ok = readFileMax(path, max, s)
    (ok, s)

  proc readSmall*(path: string): string =
    var s: string
    if not readFileMax(path, 4096, s): return ""
    s.strip()

  proc readSmallOpt*(path: string, ok: var bool): string =
    var s: string
    ok = readFileMax(path, 4096, s)
    if not ok: return ""
    s.strip()

  proc mkdirp*(path: string): bool =
    if path.len == 0: return false
    var norm = path.replace('\\', '/')
    while norm.len > 1 and norm[^1] == '/': norm.setLen(norm.len - 1)
    var i = 1
    if norm.len >= 2 and norm[1] == ':': i = 3
    while i <= norm.len:
      if i == norm.len or norm[i] == '/':
        let p = norm[0 ..< i]
        if p.len > 0 and not (p.len == 2 and p[1] == ':'):
          let w = toWide(p)
          if CreateDirectoryW(unsafeAddr w[0], nil) == 0:
            let e = GetLastError()
            if e != ERROR_ALREADY_EXISTS:
              lastWinErr = e
              return false
      inc i
    true

  proc fsyncDir*(dir: string) = discard

  proc posixRename*(a, b: string): bool =
    let wa = toWide(a)
    let wb = toWide(b)
    result = MoveFileExW(unsafeAddr wa[0], unsafeAddr wb[0], MOVEFILE_REPLACE_EXISTING or MOVEFILE_WRITE_THROUGH) != 0
    if not result: lastWinErr = GetLastError()

  proc posixUnlink*(p: string): bool =
    let wp = toWide(p)
    result = DeleteFileW(unsafeAddr wp[0]) != 0
    if not result: lastWinErr = GetLastError()

  proc writeAtomic*(dir, name: string, data: openArray[char]): bool =
    let tmp = dir & "/.tmp-" & name
    let final = dir & "/" & name
    var h = openWriteTrunc(tmp)
    if not fileValid(h): return false
    var ok = writeAllHandle(h, data) and FlushFileBuffers(h) != 0
    closeFile(h)
    if ok: ok = posixRename(tmp, final)
    if not ok:
      discard posixUnlink(tmp)
      return false
    true

  proc pathExists*(p: string): bool =
    let w = toWide(p)
    GetFileAttributesW(unsafeAddr w[0]) != INVALID_FILE_ATTRIBUTES

  proc fileSize*(p: string): int64 =
    let w = toWide(p)
    var d: WIN32_FILE_ATTRIBUTE_DATA
    if GetFileAttributesExW(unsafeAddr w[0], 0, addr d) == 0: return -1
    int64((uint64(d.nFileSizeHigh) shl 32) or uint64(d.nFileSizeLow))

  proc mtimeNs*(p: string): int64 =
    let w = toWide(p)
    var d: WIN32_FILE_ATTRIBUTE_DATA
    if GetFileAttributesExW(unsafeAddr w[0], 0, addr d) == 0: return low(int64)
    let ft = (uint64(d.ftLastWriteTime.dwHighDateTime) shl 32) or uint64(d.ftLastWriteTime.dwLowDateTime)
    const epochDiff = 116444736000000000'u64
    if ft < epochDiff: return 0
    int64((ft - epochDiff) * 100'u64)

  proc listDir*(path: string): seq[string] =
    var pat = path
    if pat.len > 0 and pat[^1] notin {'/', '\\'}: pat.add '\\'
    pat.add '*'
    let w = toWide(pat)
    var fd: WIN32_FIND_DATAW
    let h = FindFirstFileW(unsafeAddr w[0], addr fd)
    if h == INVALID_HANDLE_VALUE: return
    defer: discard FindClose(h)
    while true:
      let name = fromWide(fd.cFileName)
      if name != "." and name != "..": result.add name
      if FindNextFileW(h, addr fd) == 0: break

  proc dirExists*(path: string): bool =
    let w = toWide(path)
    let attr = GetFileAttributesW(unsafeAddr w[0])
    attr != INVALID_FILE_ATTRIBUTES and (attr and FILE_ATTRIBUTE_DIRECTORY) != 0

  proc rmTree*(path: string) =
    for name in listDir(path):
      let p = path & "/" & name
      if dirExists(p): rmTree(p)
      else: discard posixUnlink(p)
    let w = toWide(path)
    discard RemoveDirectoryW(unsafeAddr w[0])

  proc isTty*(fd: cint): bool =
    let h = if fd == 0: GetStdHandle(STD_INPUT_HANDLE)
            elif fd == 1: GetStdHandle(STD_OUTPUT_HANDLE)
            elif fd == 2: GetStdHandle(STD_ERROR_HANDLE)
            else: INVALID_HANDLE_VALUE
    if h == INVALID_HANDLE_VALUE or h == nil: return false
    var m: DWORD = 0
    GetConsoleMode(h, addr m) != 0

  proc curPid*(): int = int(GetCurrentProcessId())

  proc procCpuUs*(): int64 =
    var c, e, k, u: FILETIME
    if GetProcessTimes(GetCurrentProcess(), addr c, addr e, addr k, addr u) == 0: return 0
    let kt = (uint64(k.dwHighDateTime) shl 32) or uint64(k.dwLowDateTime)
    let ut = (uint64(u.dwHighDateTime) shl 32) or uint64(u.dwLowDateTime)
    int64((kt + ut) div 10'u64)

  proc procMaxRssKib*(): int64 =
    var pmc: PROCESS_MEMORY_COUNTERS_EX
    pmc.cb = DWORD(sizeof(pmc))
    if K32GetProcessMemoryInfo(GetCurrentProcess(), addr pmc, pmc.cb) == 0: return 0
    int64(pmc.PeakWorkingSetSize div 1024)

else:
  proc errnoStr*(): string = $strerror(errno)

  proc lastErrNotFound*(): bool = errno == ENOENT

  proc writeAllFd*(fd: cint, data: openArray[char]): bool =
    var off = 0
    while off < data.len:
      let r = posix.write(fd, unsafeAddr data[off], data.len - off)
      if r < 0:
        if errno == EINTR: continue
        return false
      off += r
    true

  proc writeAllSock*(fd: SockFd, data: openArray[char]): bool = writeAllFd(fd, data)
  proc closeSock*(fd: SockFd) =
    if fd >= 0: discard posix.close(fd)

  proc openWriteTrunc*(path: string): OsFile =
    posix.open(path.cstring, O_WRONLY or O_CREAT or O_TRUNC or O_CLOEXEC, 0o600)

  proc openWriteAppend*(path: string): OsFile =
    posix.open(path.cstring, O_WRONLY or O_CREAT or O_APPEND or O_CLOEXEC, 0o600)

  proc closeFile*(h: var OsFile) =
    if h >= 0:
      discard posix.close(h)
      h = -1

  proc writeAllFile*(h: OsFile, data: openArray[char]): bool = writeAllFd(h, data)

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

  proc fsyncFile*(h: OsFile): bool = fsyncFull(h) == 0

  proc cFlock(fd: cint, op: cint): cint {.importc: "flock", header: "<sys/file.h>".}
  var cLOCK_EX {.importc: "LOCK_EX", header: "<sys/file.h>".}: cint
  var cLOCK_NB {.importc: "LOCK_NB", header: "<sys/file.h>".}: cint

  proc openLockFile*(path: string, alreadyRunning: var bool): OsFile =
    alreadyRunning = false
    let fd = posix.open(path.cstring, O_RDWR or O_CREAT or O_CLOEXEC, 0o600)
    if fd < 0: return -1
    if cFlock(fd, cLOCK_EX or cLOCK_NB) != 0:
      alreadyRunning = true
      discard posix.close(fd)
      return -1
    fd

  proc closeLockFile*(h: var OsFile) = closeFile(h)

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

  proc preadOnce*(fd: cint, buf: var string): int =
    ## One pread from offset 0 into buf (its length is the capacity); returns
    ## bytes read or -1. For files the kernel generates whole on each read
    ## (/proc/<pid>/stat, io, status; hwmon attributes): a buffer larger than
    ## the content gets all of it, without preadAll's extra pread to see EOF.
    while true:
      let r = pread(fd, addr buf[0], buf.len, Off(0))
      if r < 0:
        if errno == EINTR: continue
        return -1
      return r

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

  proc fsyncDir*(dir: string) =
    let fd = posix.open(dir.cstring, O_RDONLY or O_CLOEXEC)
    if fd < 0: return
    discard fsyncFull(fd)
    discard posix.close(fd)

  proc posixRename*(a, b: string): bool = cRename(a.cstring, b.cstring) == 0
  proc posixUnlink*(p: string): bool = unlink(p.cstring) == 0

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

  proc isTty*(fd: cint): bool = isatty(fd) != 0
  proc curPid*(): int = int(getpid())

  proc procCpuUs*(): int64 =
    var ru: Rusage
    discard getrusage(RUSAGE_SELF, addr ru)
    (int64(ru.ru_utime.tv_sec) + int64(ru.ru_stime.tv_sec)) * 1_000_000 +
      int64(ru.ru_utime.tv_usec) + int64(ru.ru_stime.tv_usec)

  proc procMaxRssKib*(): int64 =
    var ru: Rusage
    discard getrusage(RUSAGE_SELF, addr ru)
    when isMacos: int64(ru.ru_maxrss) div 1024 else: int64(ru.ru_maxrss)

when isWindows:
  type PollFd* = WSAPOLLFD
  const
    pollIn* = winapi.POLLIN
    pollOut* = winapi.POLLOUT
    pollErr* = winapi.POLLERR
    pollHup* = winapi.POLLHUP
    pollNval* = winapi.POLLNVAL

  proc makePollFd*(fd: SockFd, events: int16): PollFd {.inline.} =
    WSAPOLLFD(fd: (if fd < 0: INVALID_SOCKET else: WinSocket(fd)), events: events, revents: 0)

  proc pollFdVal*(p: PollFd): SockFd {.inline.} =
    if p.fd == INVALID_SOCKET: SockFd(-1) else: SockFd(p.fd)

  proc pollFds*(fds: ptr PollFd, n: int, timeoutMs: cint): cint =
    if n <= 0 or fds == nil:
      if timeoutMs > 0: Sleep(DWORD(timeoutMs))
      return 0
    var anyValid = false
    let arr = cast[ptr UncheckedArray[WSAPOLLFD]](fds)
    for i in 0 ..< n:
      if arr[i].fd != INVALID_SOCKET:
        anyValid = true
        break
    if not anyValid:
      if timeoutMs > 0: Sleep(DWORD(timeoutMs))
      return 0
    cint(WSAPoll(fds, DWORD(n), int32(timeoutMs)))
else:
  type PollFd* = TPollfd
  # `let`, not `const`: on macOS std/posix imports these as C variables.
  let
    pollIn* = posix.POLLIN
    pollOut* = posix.POLLOUT
    pollErr* = posix.POLLERR
    pollHup* = posix.POLLHUP
    pollNval* = posix.POLLNVAL

  proc makePollFd*(fd: SockFd, events: cshort): PollFd {.inline.} =
    TPollfd(fd: fd, events: events, revents: 0)

  proc pollFdVal*(p: PollFd): SockFd {.inline.} = p.fd

  proc pollFds*(fds: ptr PollFd, n: int, timeoutMs: cint): cint =
    poll(fds, Tnfds(n), timeoutMs)

# ---------------------------------------------------------------- time

when isWindows:
  var qpcFreq: uint64 = 0

  proc nowNs*(): int64 =
    var ft: FILETIME
    GetSystemTimeAsFileTime(addr ft)
    let ticks = (uint64(ft.dwHighDateTime) shl 32) or uint64(ft.dwLowDateTime)
    const epochDiff = 116444736000000000'u64
    if ticks < epochDiff: return 0
    int64((ticks - epochDiff) * 100'u64)

  proc nowS*(): int64 = nowNs() div 1_000_000_000'i64

  proc monoNs*(): uint64 =
    if qpcFreq == 0:
      var f: int64 = 0
      discard QueryPerformanceFrequency(addr f)
      qpcFreq = if f > 0: uint64(f) else: 1'u64
    var c: int64 = 0
    discard QueryPerformanceCounter(addr c)
    let u = uint64(max(c, 0'i64))
    (u div qpcFreq) * 1_000_000_000'u64 + ((u mod qpcFreq) * 1_000_000_000'u64) div qpcFreq

  proc sleepMs*(ms: uint64) =
    if ms > 0: Sleep(DWORD(min(ms, uint64(high(DWORD)))))
else:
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
  when isWindows:
    outp = cMktime(addr tm)
  else:
    outp = int64(mktime(tm))
  true

proc localTm*(t: int64): Tm =
  # years 0..9999 only (Zig main): times can come from another host or disk
  when isWindows:
    var tt = clamp(t, 0'i64, 32535215999'i64)
    let p = cLocaltime(addr tt)
    if p != nil: result = p[]
  else:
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
  when isWindows:
    var buf: array[256, uint16]
    var n = DWORD(buf.len)
    if GetComputerNameExW(ComputerNameDnsHostname, addr buf[0], addr n) == 0: return "localhost"
    result = fromWide(buf)
    let dot = result.find('.')
    if dot >= 0: result.setLen(dot)
  else:
    var buf = newString(256)
    if gethostname(cstring(buf), 256) != 0: return "localhost"
    result = $cstring(buf)
    let dot = result.find('.')
    if dot >= 0: result.setLen(dot)

proc getenvOr*(name, dflt: string): string =
  if existsEnv(name): getEnv(name) else: dflt

proc homePath*(rel: string): string =
  when isWindows:
    let h = getenvOr("USERPROFILE", getenvOr("HOME", getenvOr("TEMP", ".")))
    h & "/" & rel
  else:
    getenvOr("HOME", "/tmp") & "/" & rel

# ---------------------------------------------------------------- Zig float formatting

proc shortest(v: float64, mant: var uint64, exp10: var int) =
  ## Shortest round-trip decimal digits of v >= 0: v = mant * 10^exp10.
  if v < 9007199254740992.0 and v == floor(v):
    # a whole number below 2^53 (most exported cells): every integer there is
    # exact and its neighbours are 1 apart, so its own digits are the shortest
    var m = uint64(v)
    var ex = 0
    if m == 0:
      mant = 0; exp10 = 0
      return
    while m mod 10 == 0:
      m = m div 10
      inc ex
    mant = m
    exp10 = ex
    return
  # Nim's shortest round-trip (what `$v` uses), e.g. "0.1", "1e+22",
  # "12.0", written into a stack buffer: no string per value
  var s {.noinit.}: array[65, char]
  let sl = writeFloatToBufferRoundtrip(s, v)
  var m = 0'u64
  var nd = 0
  var dot = -1
  var e = 0
  var i = 0
  while i < sl:
    let c = s[i]
    if c == '.': dot = nd
    elif c in {'0'..'9'}:
      m = m * 10 + uint64(ord(c) - ord('0'))
      inc nd
    elif c == 'e' or c == 'E':
      # the exponent in place: an optional sign, then digits
      var j = i + 1
      var eneg = false
      if j < sl and (s[j] == '-' or s[j] == '+'):
        eneg = s[j] == '-'
        inc j
      while j < sl and s[j] in {'0'..'9'}:
        e = e * 10 + (ord(s[j]) - ord('0'))
        inc j
      if eneg: e = -e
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

proc addDigits(dst: var string, d: openArray[char], a, b: int) {.inline.} =
  ## dst.add d[a ..< b] without a temporary string
  if b > a:
    let at = dst.len
    dst.setLen(at + (b - a))
    copyMem(addr dst[at], unsafeAddr d[a], b - a)

proc zfmtAdd*(dst: var string, v: float64, prec = -1) =
  ## Append v formatted like Zig's "{d}" (prec < 0) and "{d:.N}": shortest
  ## round-trip digits in plain decimal; with prec those digits are rounded
  ## half up.
  if v.isNaN:
    dst.add(if signbit(v): "-nan" else: "nan")
    return
  if classify(v) in {fcInf, fcNegInf}:
    dst.add(if v < 0: "-inf" else: "inf")
    return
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
  var digits: array[20, char]   # u64 has at most 20 decimal digits
  block:
    var x = m
    for i in countdown(olen - 1, 0):
      digits[i] = char(ord('0') + int(x mod 10))
      x = x div 10
  if neg: dst.add '-'
  let dp = e + olen
  if dp <= 0:
    dst.add "0."
    let dpi = dst.len
    for i in 0 ..< -dp: dst.add '0'
    dst.addDigits(digits, 0, olen)
    if prec >= 0:
      let written = dst.len - dpi
      for i in written ..< prec: dst.add '0'
      dst.setLen(dpi + prec - (if prec == 0: 1 else: 0))
  elif dp >= olen:
    dst.addDigits(digits, 0, olen)
    for i in olen ..< dp: dst.add '0'
    if prec > 0:
      dst.add '.'
      for i in 0 ..< prec: dst.add '0'
  else:
    dst.addDigits(digits, 0, dp)
    dst.add '.'
    let dpi = dst.len
    dst.addDigits(digits, dp, olen)
    if prec >= 0:
      let written = olen - dp
      for i in written ..< prec: dst.add '0'
      dst.setLen(dpi + prec - (if prec == 0: 1 else: 0))

proc zfmt*(v: float64, prec = -1): string =
  ## zfmtAdd into a new string.
  zfmtAdd(result, v, prec)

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
  if s.len > 0:
    let at = outBuf.len
    outBuf.setLen(at + s.len)
    copyMem(addr outBuf[at], unsafeAddr s[0], s.len)
  if outBuf.len >= 65536: outFlush()

proc eprint*(s: string) =
  discard writeAllFd(2, s)

when isWindows:
  proc fmtIpv4(addrLe: uint32): string =
    $(addrLe and 0xff) & "." & $((addrLe shr 8) and 0xff) & "." & $((addrLe shr 16) and 0xff) & "." & $((addrLe shr 24) and 0xff)

  proc winIpv4Addrs*(): seq[(uint32, string)] =
    ## All (InterfaceIndex, dotted IPv4) entries on this Windows host.
    var sz: DWORD = 0
    discard GetIpAddrTable(nil, addr sz, 0)
    if sz < 4: return
    var buf = newSeq[byte](int(sz) + 256)
    var sz2 = DWORD(buf.len)
    if GetIpAddrTable(addr buf[0], addr sz2, 0) != 0: return
    var numEntries: uint32
    copyMem(addr numEntries, addr buf[0], 4)
    let rowSz = sizeof(MIB_IPADDRROW)
    for i in 0 ..< int(numEntries):
      let off = 4 + i * rowSz
      if off + rowSz > buf.len: break
      var row: MIB_IPADDRROW
      copyMem(addr row, addr buf[off], rowSz)
      if row.dwAddr == 0: continue
      result.add (row.dwIndex, fmtIpv4(row.dwAddr))

  proc ipv4Of*(name: string): string =
    for (idx, ip) in winIpv4Addrs():
      if $idx == name: return ip
    ""

  proc isLocalAddr*(address: string): bool =
    let i = address.rfind(':')
    let host = if i >= 0: address[0 ..< i] else: address
    if host == "localhost" or host.startsWith("127."): return true
    for (_, ip) in winIpv4Addrs():
      if ip == host: return true
    false
else:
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

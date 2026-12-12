"""OS and formatting helpers (the Python side of sys.zig).

Everything that must print exactly like the Zig version goes through `zfmt`
(Zig's `{d}` / `{d:.N}` float formatting: shortest round-trip digits, then
half-up rounding on those digits) and `round_half_away` (Zig's `@round`).
"""
from __future__ import annotations

import math
import struct
import os
import socket
import sys
import time
from decimal import ROUND_HALF_UP, Decimal, Context

IS_LINUX = sys.platform.startswith("linux")
IS_MACOS = sys.platform == "darwin"
IS_WINDOWS = sys.platform == "win32"

O_CLOEXEC = getattr(os, "O_CLOEXEC", 0)
O_BINARY = getattr(os, "O_BINARY", 0)

import select as _select

POLLIN = getattr(_select, "POLLIN", 1)
POLLOUT = getattr(_select, "POLLOUT", 4)
POLLERR = getattr(_select, "POLLERR", 8)
POLLHUP = getattr(_select, "POLLHUP", 16)
POLLNVAL = getattr(_select, "POLLNVAL", 32)


if hasattr(_select, "poll"):
    def Poller():  # type: ignore[no-untyped-def]
        return _select.poll()
else:
    class Poller:  # type: ignore[no-redef]
        """select.poll()-compatible socket poller for Windows."""

        def __init__(self) -> None:
            self._fds: dict[int, int] = {}

        def register(self, fd: int, eventmask: int = POLLIN | POLLOUT) -> None:
            if not isinstance(fd, int):
                fd = fd.fileno()
            self._fds[fd] = eventmask

        def modify(self, fd: int, eventmask: int) -> None:
            if not isinstance(fd, int):
                fd = fd.fileno()
            if fd not in self._fds:
                raise KeyError(fd)
            self._fds[fd] = eventmask

        def unregister(self, fd: int) -> None:
            if not isinstance(fd, int):
                fd = fd.fileno()
            del self._fds[fd]

        def poll(self, timeout: float | None = None) -> list[tuple[int, int]]:
            t = None if timeout is None or timeout < 0 else timeout / 1000.0
            rlist = [fd for fd, ev in self._fds.items() if ev & POLLIN]
            wlist = [fd for fd, ev in self._fds.items() if ev & POLLOUT]
            xlist = list(self._fds.keys())
            if not rlist and not wlist:
                if t:
                    time.sleep(t)
                return []
            try:
                r, w, x = _select.select(rlist, wlist, xlist, t)
            except OSError:
                # Identify any invalid/closed fd
                out: list[tuple[int, int]] = []
                for fd in list(self._fds):
                    try:
                        _select.select([fd], [], [], 0)
                    except OSError:
                        out.append((fd, POLLNVAL))
                if out:
                    return out
                raise
            evs: dict[int, int] = {}
            for fd in r:
                evs[fd] = evs.get(fd, 0) | POLLIN
            for fd in w:
                evs[fd] = evs.get(fd, 0) | POLLOUT
            for fd in x:
                evs[fd] = evs.get(fd, 0) | POLLERR
            return list(evs.items())

I64_MIN = -(1 << 63)
I64_MAX = (1 << 63) - 1
I32_MIN = -(1 << 31)
I32_MAX = (1 << 31) - 1
U32_MAX = (1 << 32) - 1
U64_MASK = (1 << 64) - 1

SANE_TIME = 1 << 62


def sane_time(t: int) -> bool:
    return -SANE_TIME < t < SANE_TIME


def wrap64(v: int) -> int:
    """Two's-complement wrap to i64 (Zig's +%)."""
    v &= U64_MASK
    return v - (1 << 64) if v >= (1 << 63) else v


def sat64(v: int) -> int:
    """Saturate to i64 (Zig's +|)."""
    return I64_MAX if v > I64_MAX else (I64_MIN if v < I64_MIN else v)


def clamp(v: int, lo: int, hi: int) -> int:
    return lo if v < lo else (hi if v > hi else v)


def round_half_away(v: float) -> float:
    """Zig @round: half away from zero (Python's round() is half-even)."""
    if not math.isfinite(v):
        return v
    a = abs(v)
    f = float(math.floor(a))
    r = f + 1.0 if a - f >= 0.5 else f
    return math.copysign(r, v)


def sat_i64(v: float) -> int:
    """Float to i64 that cannot fail: NaN is 0, out-of-range saturates."""
    if v != v:
        return 0
    if v >= 9.223372036854775808e18:
        return I64_MAX
    if v <= -9.223372036854775808e18:
        return I64_MIN
    return int(v)


def clamp_usize(v: float, mx: int) -> int:
    if v != v or v <= 0:
        return 0
    if v >= mx:
        return mx
    return int(v)


def utf8_prefix(s: bytes, mx: int) -> bytes:
    """Longest prefix of at most mx bytes not ending inside a UTF-8 sequence."""
    if len(s) <= mx:
        return s
    n = mx
    while n > 0 and s[n] & 0xC0 == 0x80:
        n -= 1
    return s[:n]


def fmt_cut(s: str, cap: int) -> str:
    """Zig's sys.fmtCut into a `cap`-byte buffer: text that does not fit is
    cut, not dropped: the longest prefix ending on a UTF-8 boundary that
    leaves room for "…" (3 bytes), then "…". Under 3 bytes, the cut prefix
    only."""
    b = s.encode("utf-8", "surrogateescape")
    if len(b) <= cap:
        return s
    b = b[:cap]
    if cap < 3:
        return utf8_prefix(b, max(cap - 1, 0)).decode("utf-8", "surrogateescape")
    return utf8_prefix(b, cap - 3).decode("utf-8", "surrogateescape") + "\u2026"


# ---------------------------------------------------------------- Zig float formatting

_F32 = struct.Struct("<f")
_DCTX = Context(prec=1000)


def zfmt(v: float, prec: int = -1) -> str:
    """Format like Zig's `{d}` (prec < 0) or `{d:.prec}`."""
    v = float(v)
    if v != v:
        return "nan"
    if v == math.inf:
        return "inf"
    if v == -math.inf:
        return "-inf"
    if prec < 0:
        if v.is_integer() and -1e16 < v < 1e16:
            if v == 0:
                return "-0" if math.copysign(1.0, v) < 0 else "0"
            return "%d" % v
        rp = repr(v)
        if "e" not in rp:
            # repr is already the shortest round-trip digits; only the
            # exponent form needs spelling out
            return rp
        d = Decimal(rp).normalize()
        s = format(d, "f")
        return s
    if v.is_integer() and -9007199254740992.0 < v < 9007199254740992.0:
        # an exact integer: its digits, then the zeros of the precision
        # (-0 prints as 0, as through Decimal)
        s = "%d" % v
        return s + "." + "0" * prec if prec > 0 else s
    # half-up rounding of the shortest round-trip digits, as Zig's {d:.N}
    s = format(Decimal(repr(v)).quantize(Decimal(1).scaleb(-prec), rounding=ROUND_HALF_UP, context=_DCTX), "f")
    if s.startswith("-") and v == 0 and math.copysign(1.0, v) > 0:
        s = s[1:]
    return s


def f32(v: float) -> float:
    """Round to the nearest float32 (Zig @floatCast to f32); out of range -> inf."""
    try:
        return float(_F32.unpack(_F32.pack(v))[0])
    except OverflowError:
        return math.copysign(math.inf, v)


def _shortest32(v: float) -> str:
    for p in range(1, 10):
        t = "%.*g" % (p, v)
        if float(_F32.unpack(_F32.pack(float(t)))[0]) == v:
            return t
    return repr(v)


def zfmt32(v: float, prec: int = -1) -> str:
    """Zig `{d}` / `{d:.prec}` of an f32 value (its shortest f32 digits)."""
    if v != v or v in (math.inf, -math.inf) or v == 0:
        return zfmt(v, prec)
    d = Decimal(_shortest32(v))
    if prec < 0:
        return format(d.normalize(), "f") if d != d.to_integral_value() else "%d" % int(d)
    return format(d.quantize(Decimal(1).scaleb(-prec), rounding=ROUND_HALF_UP, context=_DCTX), "f")


def zpad(s: str, width: int, align: str = "<") -> str:
    """Zig `{s:<N}` / `{s:>N}` (pads by code points, as Zig's formatter does)."""
    n = len(s)
    if n >= width:
        return s
    return s + " " * (width - n) if align == "<" else " " * (width - n) + s


def human_bytes(n: float) -> str:
    units = ("B", "KiB", "MiB", "GiB", "TiB")
    v = float(n)
    i = 0
    while abs(v) >= 1024 and i + 1 < len(units):
        v /= 1024
        i += 1
    if i == 0:
        return zfmt(v, 0) + " B"
    return zfmt(v, 1) + " " + units[i]


# ---------------------------------------------------------------- time

def now() -> int:
    return int(time.time())


def now_ns() -> int:
    return time.time_ns()


def mono_ns() -> int:
    return time.monotonic_ns()


def sleep_ms(ms: int) -> None:
    time.sleep(ms / 1000)


def parse_duration(s: str) -> int | None:
    """30s, 15m, 12h, 7d, 2w, 3mo, 1y -> seconds."""
    if not s:
        return None
    i = 0
    while i < len(s) and "0" <= s[i] <= "9":
        i += 1
    if i == 0:
        return None
    n = int(s[:i])
    if n > I64_MAX:
        return None
    unit = s[i:]
    mult = {"": 1, "s": 1, "m": 60, "min": 60, "h": 3600, "d": 86400, "w": 7 * 86400,
            "mo": 30 * 86400, "y": 365 * 86400}.get(unit)
    if mult is None:
        return None
    r = n * mult
    return r if r <= I64_MAX else None


_TM_LO = 86400 if IS_WINDOWS else (-62_167_219_200 + 86400)
_TM_HI = (32_535_215_999 - 86400) if IS_WINDOWS else (253_402_300_799 - 86400)


def local_tm(t: int) -> time.struct_time:
    return time.localtime(clamp(t, _TM_LO, _TM_HI))


def fmt_local(t: int) -> str:
    tm = local_tm(t)
    return "%04d-%02d-%02d %02d:%02d" % (tm.tm_year, tm.tm_mon, tm.tm_mday, tm.tm_hour, tm.tm_min)


def _atoi(s: str) -> int | None:
    # std.fmt.parseInt: optional sign, digits (and '_' separators are not allowed by default)
    if not s:
        return None
    body = s[1:] if s[0] in "+-" else s
    if not body or not all("0" <= ch <= "9" for ch in body):
        return None
    return int(s)


def parse_time(s: str, now_s: int) -> int | None:
    """Epoch seconds, a duration back from now, "YYYY-MM-DD" or "YYYY-MM-DD[T ]HH:MM[:SS]" (local)."""
    d = parse_duration(s)
    if d is not None:
        if not any(ch in s for ch in "smhdwy") and d > 1_000_000_000:
            return d
        return now_s - d
    if len(s) < 10 or s[4] != "-" or s[7] != "-":
        return None
    y = _atoi(s[0:4])
    mo = _atoi(s[5:7])
    md = _atoi(s[8:10])
    if y is None or mo is None or md is None:
        return None
    hh = mm = ss = 0
    if len(s) >= 16 and s[10] in "T ":
        h2 = _atoi(s[11:13])
        m2 = _atoi(s[14:16])
        if h2 is None or m2 is None:
            return None
        hh, mm = h2, m2
        if len(s) >= 19:
            ss = _atoi(s[17:19]) or 0
    try:
        return int(time.mktime((y, mo, md, hh, mm, ss, 0, 0, -1)))
    except (OverflowError, ValueError):
        return -1


# ---------------------------------------------------------------- files

def eprint(msg: str) -> None:
    try:
        os.write(2, msg.encode("utf-8", "surrogateescape"))
    except OSError:
        pass


def mkdirp(path: str) -> None:
    os.makedirs(path, mode=0o700, exist_ok=True)


def fsync(fd: int) -> None:
    """Make a file's data and metadata durable, like os.fsync. On macOS
    fsync() only hands the data to the drive, which may keep it in its write
    cache; F_FULLFSYNC also flushes that cache. It falls back to fsync()
    where the file system does not support it."""
    if sys.platform == "darwin":
        import fcntl

        try:
            fcntl.fcntl(fd, fcntl.F_FULLFSYNC)
            return
        except OSError:
            pass
    os.fsync(fd)


def file_lock_nb(fd: int) -> None:
    """Acquire a non-blocking exclusive lock on `fd` or raise OSError."""
    if IS_WINDOWS:
        import ctypes
        from ctypes import wintypes
        import msvcrt

        class _OVERLAPPED(ctypes.Structure):
            _fields_ = [
                ("Internal", ctypes.c_size_t),
                ("InternalHigh", ctypes.c_size_t),
                ("Offset", wintypes.DWORD),
                ("OffsetHigh", wintypes.DWORD),
                ("hEvent", wintypes.HANDLE),
            ]

        k32 = ctypes.WinDLL("kernel32", use_last_error=True)
        k32.LockFileEx.argtypes = [
            wintypes.HANDLE,
            wintypes.DWORD,
            wintypes.DWORD,
            wintypes.DWORD,
            wintypes.DWORD,
            ctypes.POINTER(_OVERLAPPED),
        ]
        k32.LockFileEx.restype = wintypes.BOOL
        h = msvcrt.get_osfhandle(fd)
        ov = _OVERLAPPED()
        # LOCKFILE_FAIL_IMMEDIATELY (1) | LOCKFILE_EXCLUSIVE_LOCK (2)
        if not k32.LockFileEx(h, 3, 0, 1, 0, ctypes.byref(ov)):
            err = ctypes.get_last_error()
            raise OSError(err, f"LockFileEx failed ({err})")
        return
    import fcntl
    fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)


def fsync_dir(d: str) -> None:
    if IS_WINDOWS:
        return
    try:
        fd = os.open(d, os.O_RDONLY | os.O_DIRECTORY)
    except OSError:
        return
    try:
        fsync(fd)
    except OSError:
        pass
    finally:
        os.close(fd)


def write_atomic(d: str, name: str, data: bytes | bytearray | memoryview) -> None:
    """Write d/name atomically: temp file, fsync, rename, fsync dir."""
    tmp = f"{d}/.tmp-{name}"
    final = f"{d}/{name}"
    fd = os.open(tmp, os.O_WRONLY | os.O_CREAT | os.O_TRUNC | O_CLOEXEC | O_BINARY, 0o600)
    try:
        try:
            mv = memoryview(data)
            off = 0
            while off < len(mv):
                off += os.write(fd, mv[off:])
            fsync(fd)
        finally:
            os.close(fd)
        os.replace(tmp, final)
    except BaseException:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise
    fsync_dir(d)


def read_file(path: str, mx: int = 256 << 20) -> bytes:
    with open(path, "rb") as f:
        data = f.read(mx + 1)
    if len(data) > mx:
        raise OSError("file too large")
    return data


def read_small(path: str) -> str | None:
    """Small sysfs attribute, trimmed; None when unreadable."""
    try:
        with open(path, "rb", buffering=0) as f:
            return f.read(4096).decode("utf-8", "replace").strip(" \t\r\n")
    except OSError:
        return None


def file_size(path: str) -> int | None:
    try:
        return os.stat(path).st_size
    except OSError:
        return None


def hostname() -> str:
    try:
        h = socket.gethostname()
    except OSError:
        return "localhost"
    return h.split(".", 1)[0]


def write_all(fd: int, data: bytes | bytearray | memoryview) -> None:
    mv = memoryview(data)
    off = 0
    while off < len(mv):
        off += os.write(fd, mv[off:])


class Out:
    """Buffered stdout for CLI output."""

    def __init__(self, fd: int = 1) -> None:
        self.fd = fd
        self.parts: list[bytes] = []
        self.n = 0

    def write(self, s: str | bytes) -> None:
        b = s.encode("utf-8", "surrogateescape") if isinstance(s, str) else s
        self.parts.append(b)
        self.n += len(b)
        if self.n >= 65536:
            self.flush()

    def flush(self) -> None:
        if self.parts:
            try:
                write_all(self.fd, b"".join(self.parts))
            except OSError:
                pass
            self.parts.clear()
            self.n = 0


# ---------------------------------------------------------------- process stats

def process_cpu_us() -> int:
    if IS_WINDOWS:
        import ctypes
        from ctypes import wintypes

        class _FILETIME(ctypes.Structure):
            _fields_ = [("lo", wintypes.DWORD), ("hi", wintypes.DWORD)]

        k32 = ctypes.WinDLL("kernel32", use_last_error=True)
        k32.GetCurrentProcess.restype = wintypes.HANDLE
        k32.GetProcessTimes.argtypes = [
            wintypes.HANDLE,
            ctypes.POINTER(_FILETIME),
            ctypes.POINTER(_FILETIME),
            ctypes.POINTER(_FILETIME),
            ctypes.POINTER(_FILETIME),
        ]
        k32.GetProcessTimes.restype = wintypes.BOOL
        c, e, k, u = _FILETIME(), _FILETIME(), _FILETIME(), _FILETIME()
        if k32.GetProcessTimes(k32.GetCurrentProcess(), ctypes.byref(c), ctypes.byref(e), ctypes.byref(k), ctypes.byref(u)):
            kt = (k.hi << 32) | k.lo
            ut = (u.hi << 32) | u.lo
            return (kt + ut) // 10
        return 0
    import resource
    r = resource.getrusage(resource.RUSAGE_SELF)
    return int((r.ru_utime + r.ru_stime) * 1e6)


def process_max_rss_kib() -> int:
    if IS_WINDOWS:
        import ctypes
        from ctypes import wintypes

        class _PMC(ctypes.Structure):
            _fields_ = [
                ("cb", wintypes.DWORD),
                ("PageFaultCount", wintypes.DWORD),
                ("PeakWorkingSetSize", ctypes.c_size_t),
                ("WorkingSetSize", ctypes.c_size_t),
                ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
                ("QuotaPagedPoolUsage", ctypes.c_size_t),
                ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
                ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
                ("PagefileUsage", ctypes.c_size_t),
                ("PeakPagefileUsage", ctypes.c_size_t),
                ("PrivateUsage", ctypes.c_size_t),
            ]

        k32 = ctypes.WinDLL("kernel32", use_last_error=True)
        k32.GetCurrentProcess.restype = wintypes.HANDLE
        try:
            fn = k32.K32GetProcessMemoryInfo
        except AttributeError:
            fn = ctypes.WinDLL("psapi", use_last_error=True).GetProcessMemoryInfo
        fn.argtypes = [wintypes.HANDLE, ctypes.POINTER(_PMC), wintypes.DWORD]
        fn.restype = wintypes.BOOL
        pmc = _PMC()
        pmc.cb = ctypes.sizeof(_PMC)
        if fn(k32.GetCurrentProcess(), ctypes.byref(pmc), pmc.cb):
            return int(pmc.PeakWorkingSetSize) // 1024
        return 0
    import resource
    ru = resource.getrusage(resource.RUSAGE_SELF)
    return ru.ru_maxrss // 1024 if IS_MACOS else ru.ru_maxrss


# ---------------------------------------------------------------- interfaces

def _ifaddrs_v4() -> list[tuple[str, str]]:
    """(interface, dotted IPv4) pairs via getifaddrs(3) or GetIpAddrTable on Windows."""
    import ctypes
    if IS_WINDOWS:
        from ctypes import wintypes
        iphlp = ctypes.WinDLL("iphlpapi", use_last_error=True)
        iphlp.GetIpAddrTable.argtypes = [ctypes.c_void_p, ctypes.POINTER(wintypes.ULONG), wintypes.BOOL]
        iphlp.GetIpAddrTable.restype = wintypes.DWORD
        sz = wintypes.ULONG(0)
        iphlp.GetIpAddrTable(None, ctypes.byref(sz), False)
        if sz.value == 0:
            return []
        buf = (ctypes.c_ubyte * sz.value)()
        if iphlp.GetIpAddrTable(buf, ctypes.byref(sz), False) != 0:
            return []
        raw = bytes(buf)
        if len(raw) < 4:
            return []
        n = struct.unpack_from("<I", raw, 0)[0]
        out: list[tuple[str, str]] = []
        off = 4
        for _ in range(n):
            if off + 24 > len(raw):
                break
            addr, idx = struct.unpack_from("<II", raw, off)
            off += 24
            out.append((str(idx), "%d.%d.%d.%d" % (addr & 0xFF, (addr >> 8) & 0xFF, (addr >> 16) & 0xFF, (addr >> 24) & 0xFF)))
        return out
    import ctypes.util

    class Ifa(ctypes.Structure):
        pass

    Ifa._fields_ = [("next", ctypes.POINTER(Ifa)), ("name", ctypes.c_char_p), ("flags", ctypes.c_uint),
                    ("addr", ctypes.POINTER(ctypes.c_ubyte * 16)), ("netmask", ctypes.c_void_p),
                    ("ifu", ctypes.c_void_p), ("data", ctypes.c_void_p)]
    libc = ctypes.CDLL(None, use_errno=True)
    head = ctypes.POINTER(Ifa)()
    if libc.getifaddrs(ctypes.byref(head)) != 0:
        return []
    out = []
    try:
        it = head
        while it:
            ifa = it.contents
            if ifa.addr:
                a = ifa.addr.contents
                fam = a[1] if IS_MACOS else a[0]
                if fam == 2:
                    out.append(((ifa.name or b"").decode("utf-8", "replace"), "%d.%d.%d.%d" % (a[4], a[5], a[6], a[7])))
            it = ifa.next
    finally:
        libc.freeifaddrs(head)
    return out


def ipv4_of(name: str) -> str | None:
    for n, a in _ifaddrs_v4():
        if n == name:
            return a
    return None


def is_local_addr(addr: str) -> bool:
    i = addr.rfind(":")
    host = addr[:i] if i >= 0 else addr
    if host == "localhost" or host.startswith("127."):
        return True
    return any(a == host for _, a in _ifaddrs_v4())

"""Per-process statistics for the process panel (procs.zig; live only,
never stored).

The daemon scans processes only while a client asks for them (a `p` request
in the last 10 s). A scan reads, per process, CPU time, memory, disk bytes
and (macOS) energy; rates are deltas against the previous scan. Names, users
and command lines are looked up only for the rows sent. See
docs/PROTOCOL.md (`p` / `P`) for the text format.

What each OS gives without root:
- Linux: /proc/<pid>/stat for every process (CPU, RSS); /proc/<pid>/io
  (disk) only for processes of the daemon's user; no per-process network;
  energy is an estimate: CPU package power split by CPU time share ("est").
- macOS: proc_pid_rusage for processes of the daemon's user only (others are
  counted as unreadable): CPU time, phys_footprint, disk bytes and
  ri_energy_nj (measured energy). Network per process comes from
  /usr/bin/nettop, run once per refresh while a client sorts by network.

Python cost notes: the Linux scan is the hot path (a pread of a kept stat fd
and one bytes.split per process); everything per row is deferred to `write`.
"""
from __future__ import annotations

import math
import os
import struct
import subprocess
from typing import Any

from . import util
from .util import f32, utf8_prefix, zfmt

KEY_NAMES = ("cpu", "mem", "disk", "net", "energy")
CPU, MEM, DISK, NET, ENERGY = range(5)


def key_name(k: int) -> str:
    return KEY_NAMES[k] if 0 <= k < len(KEY_NAMES) else "cpu"


def key_from_name(s: str) -> int | None:
    try:
        return KEY_NAMES.index(s)
    except ValueError:
        return None


class Proc:
    """One process in a scan. Rates are None when unknown (first scan, or
    not readable for this process)."""
    __slots__ = ("pid", "cpu", "mem", "rd", "wr", "rx", "tx", "watts", "name")

    def __init__(self, pid: int, mem: int | None = None, name: bytes = b"") -> None:
        self.pid = pid
        self.cpu: float | None = None  # % of one core (an f32 in Zig)
        self.mem = mem  # bytes (Linux RSS, macOS phys_footprint)
        self.rd: float | None = None  # disk bytes/s
        self.wr: float | None = None
        self.rx: float | None = None  # network bytes/s
        self.tx: float | None = None
        self.watts: float | None = None  # an f32 in Zig
        self.name = name  # at most 32 bytes, cut on a UTF-8 boundary

    def rank(self, k: int) -> float:
        """The value a sort key ranks by (higher first); -1 when unknown."""
        if k == MEM:
            return -1.0 if self.mem is None else float(self.mem)
        if k == DISK:
            return -1.0 if self.rd is None and self.wr is None else (self.rd or 0.0) + (self.wr or 0.0)
        if k == NET:
            return -1.0 if self.rx is None and self.tx is None else (self.rx or 0.0) + (self.tx or 0.0)
        if k == ENERGY:
            return -1.0 if self.watts is None else self.watts
        return -1.0 if self.cpu is None else self.cpu


def top_n(lst: list[Proc], k: int, n: int) -> list[Proc]:
    """The `n` highest-ranked processes for `k` (ties: lower pid)."""
    if k == CPU:
        key: Any = lambda p: (-(p.cpu if p.cpu is not None else -1.0), p.pid)  # noqa: E731
    else:
        key = lambda p: (-p.rank(k), p.pid)  # noqa: E731
    # a full sort, as Zig (sort keys computed once per process)
    return sorted(lst, key=key)[:n]


# ---------------------------------------------------------------- Linux parsers

def _u64(b: bytes) -> int:
    """std.fmt.parseInt(u64) catch 0."""
    try:
        v = int(b)
    except ValueError:
        return 0
    return v if 0 <= v < 1 << 64 and b[:1] != b"-" else 0


def parse_stat(text: bytes) -> tuple[bytes, int, int, int, int, int, int] | None:
    """/proc/<pid>/stat: (comm, state, ppid, ticks, threads, start, rss_pages).
    The command name may hold spaces and parentheses, so the fields start
    after the last ')'."""
    op = text.find(b"(")
    cl = text.rfind(b")")
    if op < 0 or cl < 0 or cl < op or cl + 2 > len(text):
        return None
    f = text[cl + 1:].split(None, 22)
    if len(f) < 22:
        return None
    try:
        ppid = int(f[1])
        if not -(1 << 31) <= ppid < 1 << 31:
            ppid = 0
    except ValueError:
        ppid = 0
    ticks = min(_u64(f[11]) + _u64(f[12]), (1 << 64) - 1)
    return (text[op + 1:cl], f[0][0] if f[0] else 63, ppid, ticks, min(_u64(f[17]), 0xFFFFFFFF), _u64(f[19]),
            _u64(f[21]))


def parse_io(text: bytes) -> tuple[int, int] | None:
    """read_bytes and write_bytes from /proc/<pid>/io (storage, not cache)."""
    out: list[int | None] = [None, None]
    for line in text.split(b"\n"):
        for i, k in enumerate((b"read_bytes:", b"write_bytes:")):
            if line.startswith(k):
                try:
                    v = int(line[len(k):].strip(b" \t"))
                    out[i] = v if 0 <= v < 1 << 64 else None
                except ValueError:
                    out[i] = None
    a, b = out
    return (a, b) if a is not None and b is not None else None


def parse_status_uid(text: bytes) -> int | None:
    """Real uid from /proc/<pid>/status ("Uid:\\treal\\teffective...")."""
    for line in text.split(b"\n"):
        if not line.startswith(b"Uid:"):
            continue
        f = line[4:].split()
        if not f:
            return None
        try:
            v = int(f[0])
        except ValueError:
            return None
        return v if 0 <= v < 1 << 32 else None
    return None


def _clean(b: bytes) -> bytes:
    return bytes(32 if (ch < 0x20 or ch == 0x7F) else ch for ch in b)


_CTRL = bytes(32 if (i < 0x20 or i == 0x7F) else i for i in range(256))


def cmdline(raw: bytes, cap: int = 512) -> bytes:
    """/proc/<pid>/cmdline (NUL-separated) as one line, controls replaced."""
    s = raw.rstrip(b"\x00")[:cap]
    s = s.translate(_CTRL)
    return utf8_prefix(s, len(s)) if s else b""


def proc_args2(raw: bytes, cap: int = 512) -> bytes:
    """macOS KERN_PROCARGS2: i32 argc, exec path, NULs, argc strings; the
    arguments joined by spaces."""
    if len(raw) < 4:
        return b""
    argc = struct.unpack_from("<i", raw)[0]
    i = 4
    n = len(raw)
    while i < n and raw[i] != 0:
        i += 1
    while i < n and raw[i] == 0:
        i += 1
    out = bytearray()
    k = 0
    while k < argc and i < n and len(out) < cap:
        if k > 0:
            out.append(32)
        j = raw.find(b"\x00", i)
        if j < 0:
            j = n
        take = raw[i:min(j, i + cap - len(out))]
        out += take
        i += len(take)
        # Zig stops copying at the cap, then steps past the next byte
        i += 1
        k += 1
    s = bytes(out).translate(_CTRL)
    return utf8_prefix(s, len(s))


def parse_nettop_line(line: bytes) -> tuple[int, int, int] | None:
    """One line of `nettop -P -L 1 -x -J bytes_in,bytes_out`: "name.pid,in,out,"."""
    f = line.split(b",")
    if len(f) < 3:
        return None
    who = f[0]
    dot = who.rfind(b".")
    if dot < 0:
        return None
    try:
        pid = int(who[dot + 1:])
        rx = int(f[1])
        tx = int(f[2])
    except ValueError:
        return None
    if not -(1 << 31) <= pid < 1 << 31 or rx < 0 or tx < 0:
        return None
    return pid, rx, tx


# ---------------------------------------------------------------- wire format

class Header:
    __slots__ = ("sort", "keys", "energy_est", "procs", "unreadable", "window", "interval")

    def __init__(self) -> None:
        self.sort = CPU
        self.keys = [False] * len(KEY_NAMES)
        self.energy_est = False
        self.procs = 0
        self.unreadable = 0
        self.window = 0.0
        # seconds between the daemon's scans (0: not sent, an older daemon)
        self.interval = 0.0


class Row:
    __slots__ = ("pid", "user", "cpu", "mem", "rd", "wr", "rx", "tx", "watts", "name", "args")

    def __init__(self) -> None:
        self.pid = 0
        self.user = ""
        self.cpu: float | None = None
        self.mem: float | None = None
        self.rd: float | None = None
        self.wr: float | None = None
        self.rx: float | None = None
        self.tx: float | None = None
        self.watts: float | None = None
        self.name = ""
        self.args = ""


def _opt_num(s: str) -> float | None:
    if not s or s == "-" or s != s.strip() or "_" in s:
        return None
    try:
        v = float(s)
    except ValueError:
        return None
    return v if math.isfinite(v) else None


def _zig_usize(s: str) -> int:
    t = s[1:] if s[:1] == "+" else s
    if not t or not t.isascii() or not all(c.isdigit() or c == "_" for c in t) or t[0] == "_" or t[-1] == "_" or "__" in t:
        return 0
    v = int(t.replace("_", ""))
    return v if v < 1 << 64 else 0


def _zig_i32(s: str) -> int | None:
    neg = s[:1] == "-"
    t = s[1:] if s[:1] in ("+", "-") else s
    if not t or not t.isascii() or not all(c.isdigit() or c == "_" for c in t) or t[0] == "_" or t[-1] == "_" or "__" in t:
        return None
    v = int(t.replace("_", ""))
    v = -v if neg else v
    return v if -(1 << 31) <= v < 1 << 31 else None


def parse(text: str, limit: int) -> tuple[Header, list[Row]]:
    """A `P` payload: header lines (key=value) up to an empty line, then one
    tab-separated row per process. Unknown keys and extra columns are ignored."""
    hdr = Header()
    lines = text.split("\n")
    i = 0
    while i < len(lines):
        line = lines[i]
        i += 1
        if not line:
            break
        eq = line.find("=")
        if eq < 0:
            continue
        k, v = line[:eq], line[eq + 1:]
        if k == "sort":
            kk = key_from_name(v)
            hdr.sort = CPU if kk is None else kk
        elif k == "keys":
            for name in v.split(","):
                kk = key_from_name(name)
                if kk is not None:
                    hdr.keys[kk] = True
        elif k == "energy":
            hdr.energy_est = v == "est"
        elif k == "procs":
            hdr.procs = _zig_usize(v)
        elif k == "unreadable":
            hdr.unreadable = _zig_usize(v)
        elif k == "window":
            w = _opt_num(v)
            hdr.window = 0.0 if w is None else w
        elif k == "interval":
            w = _opt_num(v)
            hdr.interval = 0.0 if w is None else w
    rows: list[Row] = []
    for line in lines[i:]:
        if len(rows) == limit:
            break
        if not line:
            continue
        f = line.split("\t")
        pid = _zig_i32(f[0])
        if pid is None:
            continue
        r = Row()
        r.pid = pid
        n = len(f)
        r.user = f[1] if n > 1 else ""
        r.cpu = _opt_num(f[2]) if n > 2 else None
        r.mem = _opt_num(f[3]) if n > 3 else None
        r.rd = _opt_num(f[4]) if n > 4 else None
        r.wr = _opt_num(f[5]) if n > 5 else None
        r.rx = _opt_num(f[6]) if n > 6 else None
        r.tx = _opt_num(f[7]) if n > 7 else None
        r.watts = _opt_num(f[8]) if n > 8 else None
        r.name = f[9] if n > 9 else ""
        r.args = f[10] if n > 10 else ""
        rows.append(r)
    return hdr, rows


_FIELD = bytes.maketrans(b"\t\n\r", b"   ")


def _num(v: float | None, prec: int) -> str:
    if v is None or not math.isfinite(v):
        return "-"
    return zfmt(v, prec)


def write_row(out: bytearray, p: Proc, user: bytes, args: bytes) -> None:
    """One row (see parse for the column order)."""
    out += b"%d\t" % p.pid
    out += user.translate(_FIELD)
    out += ("\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t" % (
        _num(p.cpu, 1), _num(None if p.mem is None else float(p.mem), 0), _num(p.rd, 0), _num(p.wr, 0),
        _num(p.rx, 0), _num(p.tx, 0), _num(p.watts, 3))).encode()
    out += p.name.translate(_FIELD)
    out += b"\t"
    out += args.translate(_FIELD)
    out += b"\n"


# ---------------------------------------------------------------- users

class Users:
    """uid -> user name, cached (getpwuid once per uid)."""

    def __init__(self) -> None:
        self.map: dict[int, bytes] = {}

    def name(self, uid: int) -> bytes:
        v = self.map.get(uid)
        if v is not None:
            return v
        import pwd
        try:
            nm = pwd.getpwuid(uid).pw_name.encode("utf-8", "surrogateescape")
            v = utf8_prefix(nm.split(b"\x00", 1)[0], 23)
        except (KeyError, OverflowError):
            v = b"%d" % uid
        self.map[uid] = v
        return v


# ---------------------------------------------------------------- scanner

# Prev entries are lists (cheaper than objects): [start, cpu, rd, wr, energy, io_denied, stat_fd]
_START, _CPU, _RD, _WR, _EN, _DENIED, _FD, _IOFD = range(8)

# rusage_info_v6 after the 16-byte uuid, only the fields the scan uses:
# user and system time [0, 1], phys_footprint [7], proc_start_abstime [8],
# diskio bytes read and written [16, 17], billed energy [31] and
# energy_nj [40] (v6 only)
_RUSAGE = struct.Struct("<16x2Q40x2Q56x2Q104xQ64xQ")


# ---------------------------------------------------------------- scan period

# How often to scan while a client wants process data. A scan costs about
# the same per process (mostly the kernel generating /proc/<pid>/stat), so a
# host with many processes scans half as often: every 2 s up to about 1,000
# processes, every 4 s above. The choice is made from the last scan's count
# (processes seen, unreadable ones included) with hysteresis so it does not
# flap: 2 s -> 4 s above LARGE_ABOVE, 4 s -> 2 s below SMALL_BELOW. Rates are
# always over the actual time between the two scans.
PERIOD_SMALL_NS = 2_000_000_000
PERIOD_LARGE_NS = 4_000_000_000
LARGE_ABOVE = 1100
SMALL_BELOW = 900


def next_period(cur: int, procs: int) -> int:
    """The period after a scan that saw `procs` processes, from the current one."""
    if cur == PERIOD_LARGE_NS:
        return PERIOD_SMALL_NS if procs < SMALL_BELOW else PERIOD_LARGE_NS
    return PERIOD_LARGE_NS if procs > LARGE_ABOVE else PERIOD_SMALL_NS


class PowerMean:
    """The mean CPU package power over a scan window, for the Linux energy
    split: add each sample taken since the last scan and take the mean at the
    next one, so a 4 s window splits 4 s of power, not the last second's."""
    __slots__ = ("sum", "n")

    def __init__(self) -> None:
        self.sum = 0.0
        self.n = 0

    def add(self, w: float | None) -> None:
        if w is None or not math.isfinite(w):
            return
        self.sum += w
        self.n += 1

    def take(self, fallback: float | None) -> float | None:
        """The mean since the last take (`fallback` when nothing was added); clears."""
        r = self.sum / self.n if self.n > 0 else fallback
        self.sum = 0.0
        self.n = 0
        return r

    def clear(self) -> None:
        self.sum = 0.0
        self.n = 0


class Scanner:
    def __init__(self, root: str = "/proc") -> None:
        self.list: list[Proc] = []
        self.prev: dict[int, list[Any]] = {}
        self.next: dict[int, list[Any]] = {}
        self.last_ns = 0
        self.window_s = 0.0
        self.unreadable = 0
        # scan period chosen from the last scan's process count (next_period)
        self.period_ns = PERIOD_SMALL_NS
        self.users = Users()
        self.energy_est = util.IS_LINUX
        # Linux
        self.proc_fd = -1
        self.page = 4096
        self.open_fds = 0
        self.fd_budget = 0
        # macOS
        self.tb_num = 1
        self.tb_den = 1
        self.net_until_ns = 0
        self.net_last_ns = 0
        self.net_prev: dict[int, tuple[int, int]] = {}
        self.net_rates: dict[int, tuple[float, float]] = {}
        self.net_ok = False
        self.v6_ok = False
        self._d: Any = None
        self._win_buf: list[bytearray] = []
        if util.IS_LINUX:
            try:
                self.proc_fd = os.open(root, os.O_RDONLY | os.O_DIRECTORY | os.O_CLOEXEC)
            except OSError:
                self.proc_fd = -1
            try:
                self.page = os.sysconf("SC_PAGE_SIZE") or 4096
            except (ValueError, OSError):
                pass
            # room for a stat fd per process: raise the soft limit toward
            # the hard one, and leave 512 for clients and collectors
            import resource
            try:
                cur, mx = resource.getrlimit(resource.RLIMIT_NOFILE)
                want = min(mx if mx != resource.RLIM_INFINITY else 16384, 16384)
                if cur != resource.RLIM_INFINITY and cur < want:
                    try:
                        resource.setrlimit(resource.RLIMIT_NOFILE, (want, mx))
                    except (ValueError, OSError):
                        pass
                    cur, mx = resource.getrlimit(resource.RLIMIT_NOFILE)
                cur_n = 16384 if cur == resource.RLIM_INFINITY else min(cur, 16384)
                self.fd_budget = max(cur_n - 512, 0)
            except (ValueError, OSError):
                pass
        if util.IS_MACOS:
            from .collect import darwin as d
            self._d = d
            tb = d.TimebaseInfo()
            if d.mach_timebase_info(C_byref(tb)) == 0 and tb.denom > 0:
                self.tb_num = tb.numer
                self.tb_den = tb.denom
            self.net_ok = os.access("/usr/bin/nettop", os.X_OK)
            self._ri = d.make_rusage_buf()
            self._ri_mv = memoryview(self._ri).cast("B")
            self._pids = d.PidList()

    def _close_fds(self, m: dict[int, list[Any]]) -> None:
        for v in m.values():
            for k in (_FD, _IOFD):
                fd = v[k]
                if fd >= 0:
                    try:
                        os.close(fd)
                    except OSError:
                        pass
                    v[k] = -1
                    self.open_fds = max(self.open_fds - 1, 0)

    def close(self) -> None:
        self._close_fds(self.prev)
        self._close_fds(self.next)
        if self.proc_fd >= 0:
            os.close(self.proc_fd)
            self.proc_fd = -1

    def reset(self) -> None:
        """Forget previous readings (a scan after a long pause would average
        rates over the whole pause). The period is kept: it follows the
        host's process count, not the client."""
        self._close_fds(self.prev)
        self.prev.clear()
        self.last_ns = 0
        self.window_s = 0.0

    def period_now(self) -> int:
        """Time from the last scan to the next one. A scan without rates (the
        first after a pause) is followed by one at the short period, so a
        client that just opened the box sees rates as soon as on a small host."""
        return PERIOD_SMALL_NS if self.window_s == 0 else self.period_ns

    def due(self, now_ns: int, slack_ns: int) -> bool:
        """A scan is due at `now_ns` (`slack_ns`: how early a periodic caller may be)."""
        return self.last_ns == 0 or max(now_ns - self.last_ns, 0) + slack_ns >= self.period_now()

    def keys(self) -> list[bool]:
        k = [True] * len(KEY_NAMES)
        k[NET] = util.IS_MACOS and self.net_ok
        if util.IS_WINDOWS:
            k[ENERGY] = False
        return k

    def keys_text(self) -> str:
        return ",".join(n for n, on in zip(KEY_NAMES, self.keys()) if on)

    def scan(self, now_ns: int, cpu_w: float | None) -> None:
        """Read every process; rates against the previous scan. `cpu_w` is the
        CPU package power for the Linux energy estimate (None: none)."""
        dt = (now_ns - self.last_ns) / 1e9 if self.last_ns > 0 and now_ns > self.last_ns else 0.0
        self.list = []
        self.next = {}
        self.unreadable = 0
        if util.IS_LINUX:
            self._scan_linux(dt, cpu_w)
        elif util.IS_MACOS:
            self._scan_mac(dt)
        elif util.IS_WINDOWS:
            self._scan_windows(dt)
        self._close_fds(self.prev)  # processes that are gone
        self.prev, self.next = self.next, {}
        self.window_s = dt
        self.last_ns = now_ns
        self.period_ns = next_period(self.period_ns, len(self.list) + self.unreadable)
        if util.IS_MACOS and now_ns < self.net_until_ns and now_ns - self.net_last_ns >= 4_900_000_000:
            self._sample_net(now_ns)
        if util.IS_MACOS and self.net_rates and now_ns < self.net_until_ns:
            nr = self.net_rates
            for p in self.list:
                r = nr.get(p.pid)
                if r is not None:
                    p.rx, p.tx = r

    def _scan_linux(self, dt: float, cpu_w: float | None) -> None:
        pfd = self.proc_fd
        if pfd < 0:
            return
        try:
            names = os.listdir(pfd)
        except OSError:
            return
        prev = self.prev
        nxt = self.next
        lst = self.list
        page = self.page
        pread = os.pread
        oopen = os.open
        oclose = os.close
        flags = os.O_RDONLY | os.O_CLOEXEC
        total_dticks = 0
        budget = self.fd_budget
        open_fds = self.open_fds
        rate = 1.0 / dt if dt > 0 else 0.0
        # (process, CPU ticks since the last scan) for the energy split
        shares: list[tuple[Proc, int]] = []
        for name in names:
            if not ("0" <= name[:1] <= "9"):
                continue
            try:
                pid = int(name)
            except ValueError:
                continue
            if pid >= 1 << 31:
                continue
            # the stat fd kept from the last scan (a read fails once its
            # process is gone, even if the pid was reused), else open it
            fd = -1
            text: bytes | None = None
            old = prev.get(pid)
            if old is not None and old[_FD] >= 0:
                fd = old[_FD]
                old[_FD] = -1
                try:
                    text = pread(fd, 1024, 0)
                except OSError:
                    oclose(fd)
                    open_fds -= 1
                    fd = -1
                    text = None
            if text is None:
                try:
                    fd = oopen(name + "/stat", flags, dir_fd=pfd)
                except OSError:
                    continue
                try:
                    text = pread(fd, 1024, 0)
                except OSError:
                    text = None
                if text is None or open_fds >= budget:
                    oclose(fd)
                    fd = -1
                else:
                    open_fds += 1
            # parseStat, inlined (the hot path)
            if text is None:
                continue  # unreadable (its fd, if any, is closed above)
            cl = text.rfind(b")")
            op = text.find(b"(")
            f = text[cl + 1:].split(None, 22) if cl >= 0 and op >= 0 and cl >= op and cl + 2 <= len(text) else []
            if len(f) < 22:
                if fd >= 0:
                    oclose(fd)
                    open_fds -= 1
                continue
            try:
                ticks = int(f[11]) + int(f[12])
                start = int(f[19])
                rss = int(f[21])
            except ValueError:
                ticks, start, rss = _u64(f[11]) + _u64(f[12]), _u64(f[19]), _u64(f[21])
            p = Proc(pid, rss * page, utf8_prefix(text[op + 1:cl], 32))
            same = old is not None and old[_START] == start
            np: list[Any] = [start, ticks, None, None, None, False, fd, -1]
            if same and dt > 0:
                dtk = ticks - old[_CPU]  # type: ignore[index]
                if dtk < 0:
                    dtk = 0
                total_dticks += dtk
                p.cpu = f32(dtk / 100.0 * rate * 100)
                shares.append((p, dtk))
            # storage I/O: readable for our own processes only; a denied
            # process is not retried. /proc/<pid>/io costs as much as stat,
            # so a process that used no CPU since the last scan (it cannot
            # have issued I/O) keeps its counters. Its fd is kept like
            # stat's (only for the same process: a reused pid opens afresh)
            if same and ticks == old[_CPU] and not old[_DENIED]:  # type: ignore[index]
                np[_RD] = old[_RD]  # type: ignore[index]
                np[_WR] = old[_WR]  # type: ignore[index]
                np[_IOFD] = old[_IOFD]  # type: ignore[index]
                old[_IOFD] = -1  # type: ignore[index]
                if dt > 0 and np[_RD] is not None:
                    p.rd = 0.0
                    p.wr = 0.0
            elif not (same and old[_DENIED]):  # type: ignore[index]
                # readIo: the fd kept for the same process, else a fresh
                # open, kept (within the budget) only for a process seen
                # before; a kept fd that fails is retried by a fresh open
                itext: bytes | None = None
                if same and old[_IOFD] >= 0:  # type: ignore[index]
                    ifd = old[_IOFD]  # type: ignore[index]
                    old[_IOFD] = -1  # type: ignore[index]
                    try:
                        itext = pread(ifd, 512, 0)
                        np[_IOFD] = ifd
                    except OSError:
                        oclose(ifd)
                        open_fds -= 1
                if itext is None:
                    try:
                        ifd = oopen(name + "/io", flags, dir_fd=pfd)
                    except OSError:
                        ifd = -1
                    if ifd >= 0:
                        try:
                            itext = pread(ifd, 512, 0)
                        except OSError:
                            oclose(ifd)
                        else:
                            if same and open_fds < budget:
                                np[_IOFD] = ifd
                                open_fds += 1
                            else:
                                oclose(ifd)
                io = None
                if itext is None:
                    np[_DENIED] = True
                else:
                    io = parse_io(itext)
                if io is not None:
                    np[_RD], np[_WR] = io
                    if same and dt > 0 and old[_RD] is not None and old[_WR] is not None:  # type: ignore[index]
                        p.rd = max(io[0] - old[_RD], 0) * rate  # type: ignore[index]
                        p.wr = max(io[1] - old[_WR], 0) * rate  # type: ignore[index]
            else:
                np[_DENIED] = True
            nxt[pid] = np
            lst.append(p)
        self.open_fds = max(open_fds, 0)
        # energy estimate: package power split by each process's CPU time
        if cpu_w is not None and total_dticks > 0 and dt > 0:
            for p, dtk in shares:
                p.watts = f32(dtk / total_dticks * cpu_w)

    def _scan_mac(self, dt: float) -> None:
        d = self._d
        pids = self._pids.list()
        ri = self._ri
        mv = self._ri_mv
        rusage = d.proc_pid_rusage
        unpack = _RUSAGE.unpack_from
        prev = self.prev
        nxt = self.next
        lst = self.list
        tbn, tbd = self.tb_num, self.tb_den
        for pid in pids:
            if pid <= 0:
                continue
            energy_ok = True
            if rusage(pid, 6, ri) != 0:
                energy_ok = False
                # macOS before 14 has no v6: v4 lacks ri_energy_nj. Once v6
                # worked, a failure means no access: skip the second call.
                if self.v6_ok or rusage(pid, 4, ri) != 0:
                    self.unreadable += 1
                    continue
            if energy_ok:
                self.v6_ok = True
            ut, st, foot, start, rd, wr, billed, enj = unpack(mv)
            cpu_ns = min(ut + st, (1 << 64) - 1) * tbn // tbd
            energy = enj if energy_ok and enj > 0 else (billed if billed > 0 else None)
            p = Proc(pid, foot)
            np: list[Any] = [start, cpu_ns, rd, wr, energy, False, -1, -1]
            old = prev.get(pid)
            if old is not None and old[_START] == start and dt > 0:
                p.cpu = f32(max(cpu_ns - old[_CPU], 0) / 1e9 / dt * 100)
                p.rd = max(rd - (old[_RD] or 0), 0) / dt
                p.wr = max(wr - (old[_WR] or 0), 0) / dt
                if energy is not None and old[_EN] is not None:
                    p.watts = f32(max(energy - old[_EN], 0) / 1e9 / dt)
            nxt[pid] = np
            lst.append(p)

    def _scan_windows(self, dt: float) -> None:
        from .collect import windows as w
        prev = self.prev
        nxt = self.next
        lst = self.list

        def on_proc(wp: w.WinProc) -> None:
            nm = utf8_prefix(wp.name.encode("utf-8", "surrogateescape"), 32)
            p = Proc(wp.pid, wp.mem, nm)
            np: list[Any] = [wp.start, wp.cpu_ns, wp.rd, wp.wr, None, False, -1, -1]
            old = prev.get(wp.pid)
            if old is not None and old[_START] == wp.start and dt > 0:
                p.cpu = f32(max(wp.cpu_ns - old[_CPU], 0) / 1e9 / dt * 100.0)
                p.rd = max(wp.rd - (old[_RD] or 0), 0) / dt
                p.wr = max(wp.wr - (old[_WR] or 0), 0) / dt
            nxt[wp.pid] = np
            lst.append(p)

        w.scan_processes(self._win_buf, on_proc)

    def _sample_net(self, now_ns: int) -> None:
        """Per-process network bytes from one run of nettop (macOS). Its
        counters are per open socket, so a closed socket lowers a total:
        such deltas count as 0."""
        if not util.IS_MACOS or not self.net_ok:
            return
        dt = (now_ns - self.net_last_ns) / 1e9 if self.net_last_ns > 0 else 0.0
        self.net_last_ns = now_ns
        out = run_capture(["/usr/bin/nettop", "-P", "-L", "1", "-x", "-n", "-J", "bytes_in,bytes_out"], 1500)
        if out is None:
            return
        cur: dict[int, tuple[int, int]] = {}
        self.net_rates = {}
        for line in out.split(b"\n"):
            e = parse_nettop_line(line)
            if e is None:
                continue
            pid, rx, tx = e
            cur[pid] = (rx, tx)
            if dt > 0:
                p = self.net_prev.get(pid)
                if p is not None:
                    self.net_rates[pid] = (max(rx - p[0], 0) / dt, max(tx - p[1], 0) / dt)
        self.net_prev = cur

    def want_net(self, now_ns: int) -> None:
        """Keep network sampling on while a client sorts by network."""
        if not util.IS_MACOS or not self.net_ok:
            return
        was = now_ns < self.net_until_ns
        self.net_until_ns = now_ns + 10_000_000_000
        if not was:
            self.net_last_ns = 0
            self._sample_net(now_ns)

    def write(self, out: bytearray, key: int = CPU, n: int = 20, args: bool = True) -> None:
        """Answer: header, then the top `n` rows for `key`."""
        out += ("sort=%s\nkeys=%s\nenergy=%s\nprocs=%d\nunreadable=%d\nwindow=%s\ninterval=%d\n\n" % (
            key_name(key), self.keys_text(), "est" if self.energy_est else "measured",
            len(self.list) + self.unreadable, self.unreadable, zfmt(self.window_s, 2),
            self.period_ns // 1_000_000_000)).encode()
        for p in top_n(self.list, key, min(n, 500)):
            user = b""
            a = b""
            if util.IS_LINUX:
                t = _read_at(self.proc_fd, "%d/status" % p.pid, 2048)
                if t is not None:
                    uid = parse_status_uid(t)
                    if uid is not None:
                        user = self.users.name(uid)
                if args:
                    t = _read_at(self.proc_fd, "%d/cmdline" % p.pid, 512)
                    if t is not None:
                        a = cmdline(t)
            elif util.IS_MACOS:
                d = self._d
                nm = d.proc_name_of(p.pid)
                if nm:
                    p.name = utf8_prefix(nm, 32)
                si = d.bsd_short_info(p.pid)
                if si is not None:
                    uid, comm = si
                    user = self.users.name(uid)
                    if not p.name:
                        p.name = utf8_prefix(comm, 32)
                if args:
                    raw = d.proc_args2_raw(p.pid)
                    if raw is not None:
                        a = proc_args2(raw)
            elif util.IS_WINDOWS:
                from .collect import windows as w
                u = w.user_of_pid(p.pid)
                if u:
                    user = utf8_prefix(u.encode("utf-8", "surrogateescape"), 32)
                if args:
                    cl = w.cmdline_of_pid(p.pid)
                    if cl:
                        a = utf8_prefix(cl.encode("utf-8", "surrogateescape"), 160)
            write_row(out, p, user, a)


def C_byref(x: Any) -> Any:  # noqa: N802
    import ctypes
    return ctypes.byref(x)


def _read_at(dirfd: int, path: str, n: int) -> bytes | None:
    if dirfd < 0:
        return None
    try:
        fd = os.open(path, os.O_RDONLY | os.O_CLOEXEC, dir_fd=dirfd)
    except OSError:
        return None
    try:
        out = b""
        while len(out) < n:
            k = os.pread(fd, n - len(out), len(out))
            if not k:
                break
            out += k
        return out
    except OSError:
        return None
    finally:
        os.close(fd)


def run_capture(argv: list[str], ms: int) -> bytes | None:
    """Run a program (no shell, empty environment) and collect its stdout,
    waiting at most `ms`."""
    import select
    try:
        p = subprocess.Popen(argv, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL, env={},
                             close_fds=True)
    except OSError:
        return None
    assert p.stdout is not None
    fd = p.stdout.fileno()
    out = bytearray()
    deadline = util.mono_ns() + ms * 1_000_000
    try:
        pl = select.poll()
        pl.register(fd, select.POLLIN)
        while True:
            now = util.mono_ns()
            if now >= deadline:
                break
            if not pl.poll((deadline - now) // 1_000_000 + 1):
                break
            k = os.read(fd, 8192)
            if not k:
                break
            out += k
            if len(out) > 4 << 20:
                break
    except OSError:
        pass
    finally:
        p.stdout.close()
        if p.poll() is None:
            p.kill()
        p.wait()
    return bytes(out)


_ = _clean

"""Parsers for /proc and /sys text (parse.zig). Inputs are bytes."""
from __future__ import annotations

import os
import struct
from dataclasses import dataclass

from .common import sig  # noqa: F401  (re-exported: parse.sig in Zig)

U64_MAX = (1 << 64) - 1
I64_MAX = (1 << 63) - 1
I64_MIN = -(1 << 63)


def parse_u64(s: bytes | str) -> int | None:
    """std.fmt.parseInt(u64, s, 10): no surrounding space, no sign but '+'."""
    if not s:
        return None
    c0 = s[0]
    if c0 in (32, 9, 10, 13, "-") or c0 in (" ", "\t", "\n", "\r", 45):
        return None
    try:
        v = int(s)
    except ValueError:
        return None
    if v < 0 or v > U64_MAX:
        return None
    return v


def parse_i64(s: bytes | str) -> int | None:
    """parseInt(i64) of the text trimmed of spaces, tabs and newlines."""
    t = s.strip(b" \n\t") if isinstance(s, bytes) else s.strip(" \n\t")
    if not t:
        return None
    try:
        v = int(t)
    except ValueError:
        return None
    if v < I64_MIN or v > I64_MAX:
        return None
    return v


def parse_float(s: bytes | str) -> float | None:
    """std.fmt.parseFloat (decimal, inf, nan); None on junk."""
    if not s:
        return None
    t = s.decode("ascii", "replace") if isinstance(s, bytes) else s
    if t != t.strip():
        return None
    try:
        return float(t)
    except ValueError:
        return None


def sat_add(a: int, b: int) -> int:
    r = a + b
    return U64_MAX if r > U64_MAX else r


def sat_sub(a: int, b: int) -> int:
    return a - b if a > b else 0


# ---------------------------------------------------------------- /proc/stat

@dataclass
class Stat:
    total: list[int]
    ncores: int
    procs_running: int = 0
    procs_blocked: int = 0
    forks: int = 0


def parse_stat(text: bytes, cores: list[list[int]]) -> Stat:
    """Per-core ticks go into `cores` (appended; caller passes an empty list)."""
    st = Stat([0] * 8, 0)
    for line in text.split(b"\n"):
        if line.startswith(b"cpu"):
            f = line.split()
            if not f:
                continue
            ticks = [0] * 8
            for k in range(8):
                if k + 1 < len(f):
                    ticks[k] = parse_u64(f[k + 1]) or 0
            if len(f[0]) == 3:
                st.total = ticks
            else:
                cores.append(ticks)
                st.ncores += 1
        elif line.startswith(b"procs_running "):
            st.procs_running = parse_u64(line[14:]) or 0
        elif line.startswith(b"procs_blocked "):
            st.procs_blocked = parse_u64(line[14:]) or 0
        elif line.startswith(b"processes "):
            st.forks = parse_u64(line[10:]) or 0
    return st


@dataclass
class CpuSplit:
    busy: float
    usr: float
    sys: float
    iow: float
    nice: float
    steal: float


def cpu_split(prev: list[int], cur: list[int]) -> CpuSplit | None:
    d = [float(cur[i] - prev[i]) if cur[i] >= prev[i] else 0.0 for i in range(8)]
    total = 0.0
    for x in d:
        total += x
    if total <= 0:
        return None
    k = 100 / total
    return CpuSplit((total - d[3] - d[4]) * k, d[0] * k, (d[2] + d[5] + d[6]) * k, d[4] * k, d[1] * k, d[7] * k)


def cpu_busy(prev: list[int], cur: list[int]) -> float | None:
    """cpu_split(...).busy without building the object (per-core hot path)."""
    total = 0.0
    idle = 0.0
    for i in range(8):
        c = cur[i]
        p = prev[i]
        if c >= p:
            x = float(c - p)
            total += x
            if i == 3 or i == 4:
                idle += x
    if total <= 0:
        return None
    return (total - idle) * (100 / total) if idle == 0 else (total - _idle_sum(prev, cur)) * (100 / total)


def _idle_sum(prev: list[int], cur: list[int]) -> float:
    # (total - d3) - d4, evaluated in the same order as Zig
    d3 = float(cur[3] - prev[3]) if cur[3] >= prev[3] else 0.0
    d4 = float(cur[4] - prev[4]) if cur[4] >= prev[4] else 0.0
    return d3 + d4


# ---------------------------------------------------------------- meminfo

@dataclass
class MemInfo:
    total: int = 0
    free: int = 0
    available: int = 0
    buffers: int = 0
    cached: int = 0
    sreclaimable: int = 0
    swap_total: int = 0
    swap_free: int = 0
    sunreclaim: int = 0
    kernel_stack: int = 0
    page_tables: int = 0
    percpu: int = 0

    def wired(self) -> int:
        return min(U64_MAX, self.sunreclaim + self.kernel_stack + self.page_tables + self.percpu)


_MEMKEYS = {b"MemTotal": "total", b"MemFree": "free", b"MemAvailable": "available", b"Buffers": "buffers",
            b"Cached": "cached", b"SReclaimable": "sreclaimable", b"SwapTotal": "swap_total",
            b"SwapFree": "swap_free", b"SUnreclaim": "sunreclaim", b"KernelStack": "kernel_stack",
            b"PageTables": "page_tables", b"Percpu": "percpu"}


def parse_meminfo(text: bytes) -> MemInfo:
    """Values in kB."""
    m = MemInfo()
    for line in text.split(b"\n"):
        colon = line.find(b":")
        if colon < 0:
            continue
        attr = _MEMKEYS.get(line[:colon])
        if attr is None:
            continue
        f = line[colon + 1:].split()
        if not f:
            continue
        v = parse_u64(f[0])
        if v is None:
            continue
        setattr(m, attr, v)
    return m


# ---------------------------------------------------------------- vmstat

@dataclass
class VmStat:
    pswpin: int = 0
    pswpout: int = 0
    pgmajfault: int = 0


def _kv_line(text: bytes, key: bytes) -> int | None:
    """Value of the first line starting with `key` (key includes the trailing space)."""
    if text.startswith(key):
        i = 0
    else:
        i = text.find(b"\n" + key)
        if i < 0:
            return None
        i += 1
    j = text.find(b"\n", i)
    f = text[i:j if j >= 0 else len(text)].split()
    if len(f) < 2:
        return None
    return parse_u64(f[1])


def parse_vmstat(text: bytes) -> VmStat:
    v = VmStat()
    v.pswpin = _kv_line(text, b"pswpin ") or 0
    v.pswpout = _kv_line(text, b"pswpout ") or 0
    v.pgmajfault = _kv_line(text, b"pgmajfault ") or 0
    return v


# ---------------------------------------------------------------- pressure

@dataclass
class Pressure:
    some_us: int | None = None
    full_us: int | None = None
    some_avg10: float | None = None


def parse_pressure(text: bytes) -> Pressure:
    p = Pressure()
    for line in text.split(b"\n"):
        f = line.split()
        if not f:
            continue
        total: int | None = None
        avg10: float | None = None
        for kv in f[1:]:
            if kv.startswith(b"total="):
                total = parse_u64(kv[6:])
            if kv.startswith(b"avg10="):
                avg10 = parse_float(kv[6:])
        if f[0] == b"some":
            p.some_us = total
            p.some_avg10 = avg10
        elif f[0] == b"full":
            p.full_us = total
    return p


# ---------------------------------------------------------------- diskstats / net

def diskstats(text: bytes) -> list[tuple[bytes, int, int, int]]:
    """(name, rd_sectors, wr_sectors, io_ms) for lines with at least 14 fields."""
    out = []
    for line in text.split(b"\n"):
        c = line.split()
        if len(c) < 14:
            continue
        out.append((c[2], parse_u64(c[5]) or 0, parse_u64(c[9]) or 0, parse_u64(c[12]) or 0))
    return out


def netdev(text: bytes) -> list[tuple[bytes, int, int]]:
    """(name, rx, tx) bytes."""
    out = []
    for line in text.split(b"\n"):
        colon = line.find(b":")
        if colon < 0:
            continue
        f = line[colon + 1:].split()
        if len(f) < 9:
            continue
        out.append((line[:colon].strip(b" "), parse_u64(f[0]) or 0, parse_u64(f[8]) or 0))
    return out


# ---------------------------------------------------------------- zfs / zram / misc

@dataclass
class Arc:
    size: int = 0
    hits: int = 0
    misses: int = 0


def parse_arcstats(text: bytes) -> Arc:
    a = Arc()
    for line in text.split(b"\n"):
        f = line.split()
        if len(f) < 3:
            continue
        k = f[0]
        if k == b"size" or k == b"hits" or k == b"misses":
            v = parse_u64(f[2])
            if v is None:
                continue
            setattr(a, k.decode(), v)
    return a


def parse_mm_stat(text: bytes) -> tuple[int, int, int] | None:
    f = text.split()
    if len(f) < 3:
        return None
    a, b, c = parse_u64(f[0]), parse_u64(f[1]), parse_u64(f[2])
    if a is None or b is None or c is None:
        return None
    return (a, b, c)


def parse_load(text: bytes) -> tuple[float, float, float] | None:
    f = text.split()
    if len(f) < 3:
        return None
    a, b, c = parse_float(f[0]), parse_float(f[1]), parse_float(f[2])
    if a is None or b is None or c is None:
        return None
    return (a, b, c)


def parse_load1(text: bytes) -> float | None:
    v = parse_load(text)
    return v[0] if v else None


def parse_btime(text: bytes) -> int | None:
    for line in text.split(b"\n"):
        if line.startswith(b"btime "):
            return parse_i64(line[6:])
    return None


def parse_cpuinfo_mhz(text: bytes) -> float | None:
    total = 0.0
    n = 0
    for line in text.split(b"\n"):
        if not line.startswith(b"cpu MHz"):
            continue
        colon = line.find(b":")
        if colon < 0:
            continue
        v = parse_float(line[colon + 1:].strip(b" \t"))
        if v is None:
            continue
        total += v
        n += 1
    return total / n if n > 0 else None


def core_label(label: bytes | str) -> int | None:
    """coretemp label "Core 7" -> 7."""
    lb = label.encode() if isinstance(label, str) else label
    t = lb.strip(b" \n")
    if not t.startswith(b"Core "):
        return None
    v = parse_u64(t[5:])
    return v if v is not None and v <= 0xFFFFFFFF else None


@dataclass
class ApuSplit:
    socket: float | None
    cpu: float
    soc: float
    gfx: float | None


def parse_gpu_metrics_v2(b: bytes) -> ApuSplit | None:
    """APU power split from an amdgpu gpu_metrics v2.x table (watts)."""
    if len(b) < 64 or b[2] != 2:
        return None
    sock, cpu, soc, gfx = struct.unpack_from("<HHHH", b, 40)
    if cpu == 0xFFFF or soc == 0xFFFF:
        return None
    socket = float(sock) if 0 < sock < 1000 else None
    cpu_w = cpu / 1000
    soc_w = soc / 1000
    if socket is not None and cpu_w > socket * 1.5 + 5:
        return None
    return ApuSplit(socket, cpu_w, soc_w, None if gfx == 0xFFFF else gfx / 1000)


@dataclass
class CpuStat:
    usage_us: int = 0
    user_us: int = 0
    system_us: int = 0


def parse_cpu_stat(text: bytes) -> CpuStat:
    c = CpuStat()
    for line in text.split(b"\n"):
        f = line.split()
        if len(f) < 2:
            continue
        k = f[0]
        if k == b"usage_usec" or k == b"user_usec" or k == b"system_usec":
            v = parse_u64(f[1])
            if v is None:
                continue
            if k == b"usage_usec":
                c.usage_us = v
            elif k == b"user_usec":
                c.user_us = v
            else:
                c.system_us = v
    return c


def parse_io_stat(text: bytes) -> tuple[int, int]:
    """cgroup io.stat summed over devices (saturating): rbytes, wbytes."""
    r = 0
    w = 0
    for line in text.split(b"\n"):
        f = line.split()
        for kv in f[1:]:
            if kv.startswith(b"rbytes="):
                r = sat_add(r, parse_u64(kv[7:]) or 0)
            if kv.startswith(b"wbytes="):
                w = sat_add(w, parse_u64(kv[7:]) or 0)
    return (r, w)


def cgroup_v2_path(text: bytes) -> bytes | None:
    for line in text.split(b"\n"):
        if line.startswith(b"0::"):
            return line[3:]
    return None


def wrap_delta(cur: int, prev: int, mx: int) -> int:
    """Increase of a counter wrapping at mx; 0 when unknown (no max, prev > max)."""
    if cur >= prev:
        return cur - prev
    if mx == 0 or prev > mx:
        return 0
    return min(U64_MAX, cur + (mx - prev))


def _read_small(path: str) -> bytes | None:
    try:
        with open(path, "rb", buffering=0) as f:
            return f.read(4096).strip(b" \t\r\n")
    except OSError:
        return None


def read_cpu_topo(root: str, cpu: int) -> tuple[int, int] | None:
    """(core_id, physical_package_id) of logical CPU `cpu`; None past the last CPU."""
    cid = _read_small(f"{root}/cpu{cpu}/topology/core_id")
    if cid is None:
        return None
    pid = _read_small(f"{root}/cpu{cpu}/topology/physical_package_id")
    if pid is None:
        pid = b"0"
    c = parse_u64(cid)
    p = parse_u64(pid)
    return (999999 if c is None else c, 0 if p is None else p)


def pread_all(fd: int, size: int = 65536) -> bytes:
    """Whole content of a /proc or /sys file via pread at offset 0 (grows)."""
    data = os.pread(fd, size, 0)
    if len(data) < size:
        return data
    parts = [data]
    off = len(data)
    while True:
        more = os.pread(fd, size, off)
        if not more:
            break
        parts.append(more)
        off += len(more)
    return b"".join(parts)

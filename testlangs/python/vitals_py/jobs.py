"""Per-job tracking for agent-coord leases (jobs.zig).

Linux (cgroup v2), every 2 s: discover agent-coord job cgroups under the user
manager (`agent-coord-<lease>-<pid>.scope` and the leases' `run_unit`/`unit`
services), map them to lease id, label and requester from agent-coord's
state.json (read-only), and sample cpu.stat, memory.current/peak, io.stat,
pressure and NVML per-process VRAM/SM.

macOS (no cgroups), every 2 s: read state.json when it changed, take one
process table snapshot (sysctl KERN_PROC_ALL) and walk each lease's process
tree from its pid (jobs_tree.py), summing proc_pid_rusage: CPU time (own plus
reaped children), phys_footprint, disk bytes and ri_energy_nj. Pressure and GPU
fields are unavailable there (null in the JSON).

Series go to jobs/<day>.vjs in 5-minute blocks; a summary line goes to
jobs/<YYYY-MM>.jsonl when the job ends.
"""
from __future__ import annotations

import json
import math
import os
import struct
import time
from typing import Any

from . import util
from .codec import MISSING, Corrupt, Reader, crc32, decode_column, encode_column, put_str, put_varint
from .collect import parse as P
from .collect.common import sig
from .collect.nvml import MAX_DEVS
from .jobs_files import append_summaries, json_str, month_name, month_start
from .jobs_tree import ProcTree, ProcUsage
from .store import Result

INTERVAL = 2
BLOCK_SLOTS = 150
GPU_EVERY = 10
MAX_JOBS = 64
NAME_MAX = 255
I32_MIN = -(1 << 31)
I32_MAX = (1 << 31) - 1

SERIES_NAMES = ["cpu", "cpu.sys", "mem", "io.r", "io.w", "psi.cpu", "psi.mem", "psi.io", "vram", "sm", "w"]
SERIES_SCALES = [100, 100, 1, 1, 1, 1, 1, 1, 1, 1, 10]
S_CPU, S_CPU_SYS, S_MEM, S_IO_R, S_IO_W, S_PSI_CPU, S_PSI_MEM, S_PSI_IO, S_VRAM, S_SM, S_W = range(11)
NS = len(SERIES_NAMES)
CG_FILES = ("cpu.stat", "memory.current", "memory.peak", "io.stat", "cpu.pressure", "memory.pressure", "io.pressure",
            "cgroup.procs")

PROF_NAMES = ["leases", "discover", "cgroups", "nvml", "files", "other", "nv.procs", "nv.util"]
prof_ns = [0] * 8


def _cut(v: bytes) -> bytes:
    return util.utf8_prefix(v, NAME_MAX)


class Lease:
    __slots__ = ("id", "agent", "label", "repo", "run_unit", "unit", "cores", "mem", "gpu_lock", "locks", "granted",
                 "pid")

    def __init__(self) -> None:
        self.id = self.agent = self.label = self.repo = self.run_unit = self.unit = self.locks = b""
        self.cores = self.mem = self.granted = 0.0
        self.gpu_lock = False
        self.pid = 0  # macOS: root of the job's process tree (0: none)


class Job:
    def __init__(self, lease: Lease, start: int, now: int) -> None:
        self.lease = lease
        self.unit = b""
        self.fds = [-1] * 8
        self.start = start
        self.seen_start = now
        self.last_seen = now
        self.prev_cpu: P.CpuStat | None = None
        self.prev_io: tuple[int, int] | None = None
        self.prev_psi: list[int | None] = [None, None, None]
        self.prev_ns = 0
        self.cpu = P.CpuStat()
        self.io = (0, 0)
        self.psi_us = [0, 0, 0]
        self.psi_base: list[int | None] = [None, None, None]
        self.cpu_base: P.CpuStat | None = None
        self.io_base: tuple[int, int] | None = None
        self.mem_peak = 0
        self.mem_sum = 0.0
        self.mem_n = 0
        self.cores_max = 0.0
        self.hist = [0] * 256
        self.vram_peak = 0
        self.sm_sum = 0.0
        self.sm_n = 0
        self.gpu_active_s = 0.0
        self.e_cpu_j = 0.0
        self.e_gpu_j = 0.0
        self.vram_now = 0
        self.sm_now = 0.0
        self.sm_seen = False
        self.cpu_delta_us = 0.0
        self.block_start = 0
        self.block: list[list[int]] = []
        self.block_used = False
        self.last = [MISSING] * NS
        self.spark = [math.nan] * 60
        self.spark_head = 0
        self.alive = True
        # macOS: the lease's process tree
        self.tree: ProcTree | None = None
        self.tree_root = 0
        self.tree_start = 0  # the root's start time (us), 0 until seen
        self.life_base = (0, 0)  # tree CPU (ns) from before the grant
        self.prev_e: int | None = None  # energy counter (nJ) at the previous tick

    def clear_block(self, start: int) -> None:
        self.block_start = start
        self.block = [[MISSING] * BLOCK_SLOTS for _ in range(NS)]
        self.block_used = False


def _f32(x: float) -> float:
    return struct.unpack("<f", struct.pack("<f", x))[0] if math.isfinite(x) and abs(x) < 3.4e38 else x


def _jstr(v: Any) -> bytes:
    return v.encode("utf-8", "surrogatepass") if isinstance(v, str) else b""


def _jnum(v: Any) -> float:
    if isinstance(v, bool):
        return 0.0
    if isinstance(v, (int, float)):
        return float(v)
    return 0.0


def leases_slice(data: bytes) -> bytes | None:
    """The text of the top-level "leases": [...] array of agent-coord's state.json."""
    key = b'"leases"'
    at = data.find(key)
    if at < 0:
        return None
    i = at + len(key)
    while i < len(data) and data[i] != 0x5B:
        if data[i] not in b" :\n\t\r":
            return None
        i += 1
    start = i
    depth = 0
    in_str = False
    n = len(data)
    while i < n:
        ch = data[i]
        if in_str:
            if ch == 0x5C:
                i += 1
            elif ch == 0x22:
                in_str = False
            i += 1
            continue
        if ch == 0x22:
            in_str = True
        elif ch in (0x5B, 0x7B):
            depth += 1
        elif ch in (0x5D, 0x7D):
            if depth == 0:
                return None
            depth -= 1
            if depth == 0:
                return data[start:i + 1]
        i += 1
    return None


def grant_time(granted: float, now: int) -> int:
    if not (granted > 0):
        return now
    t = util.sat_i64(granted)
    return t if util.sane_time(t) else now


def _open(path: bytes) -> int:
    try:
        return os.open(path, os.O_RDONLY | os.O_CLOEXEC)
    except (OSError, ValueError):
        return -1


def _pread(fd: int, n: int = 4096) -> bytes | None:
    if fd < 0:
        return None
    try:
        return os.pread(fd, n, 0)
    except OSError:
        return None


def _kv(b: bytearray, key: str, val: str) -> None:
    b += b',"' + key.encode() + b'":' + val.encode()


def cores_p95(j: Job) -> float:
    n = sum(j.hist)
    if n == 0:
        return 0.0
    target = (n * 95 + 99) // 100
    acc = 0
    for i, x in enumerate(j.hist):
        acc += x
        if acc >= target:
            return i / 4
    return j.cores_max


def common_json(b: bytearray, j: Job, now: int) -> None:
    z = util.zfmt
    b += b'{"v":1,"lease":'
    json_str(b, j.lease.id)
    b += b',"unit":'
    json_str(b, j.unit)
    b += b',"label":'
    json_str(b, j.lease.label)
    b += b',"as":'
    json_str(b, j.lease.agent)
    b += b',"repo":'
    json_str(b, j.lease.repo)
    b += b',"locks":'
    json_str(b, j.lease.locks)
    _kv(b, "start", str(j.start))
    _kv(b, "wall", str(now - j.start))
    _kv(b, "res_cores", z(j.lease.cores, 2))
    _kv(b, "res_mem", z(j.lease.mem, 0))
    base = j.cpu_base if j.cpu_base is not None else j.cpu
    user_s = max(j.cpu.user_us - base.user_us, 0) / 1e6
    sys_s = max(j.cpu.system_us - base.system_us, 0) / 1e6
    total_user = j.cpu.user_us / 1e6
    total_sys = j.cpu.system_us / 1e6
    _kv(b, "cpu_user_s", z(total_user, 1))
    _kv(b, "cpu_sys_s", z(total_sys, 1))
    _kv(b, "cpu_seen_s", z(user_s + sys_s, 1))
    wall = float(max(now - j.start, 1))
    avg = (total_user + total_sys) / wall if j.lease.granted > 0 else (user_s + sys_s) / float(max(now - j.seen_start, 1))
    _kv(b, "cores_avg", z(avg, 2))
    _kv(b, "cores_p95", z(cores_p95(j), 2))
    _kv(b, "cores_max", z(j.cores_max, 2))
    _kv(b, "mem_peak", str(j.mem_peak))
    _kv(b, "mem_avg", z(j.mem_sum / j.mem_n if j.mem_n > 0 else 0.0, 0))
    _kv(b, "io_r", str(j.io[0]))
    _kv(b, "io_w", str(j.io[1]))
    if j.tree is not None:
        # macOS process trees: no pressure, no per-process GPU
        b += b',"psi_cpu_s":null,"psi_mem_s":null,"psi_io_s":null,"vram_peak":null,"sm_avg":null,"gpu_active_s":null'
    else:
        _kv(b, "psi_cpu_s", z(j.psi_us[0] / 1e6, 1))
        _kv(b, "psi_mem_s", z(j.psi_us[1] / 1e6, 1))
        _kv(b, "psi_io_s", z(j.psi_us[2] / 1e6, 1))
        _kv(b, "vram_peak", str(j.vram_peak))
        _kv(b, "sm_avg", z(j.sm_sum / j.sm_n if j.sm_n > 0 else 0.0, 1))
        _kv(b, "gpu_active_s", z(j.gpu_active_s, 0))
    _kv(b, "e_cpu_wh", z(j.e_cpu_j / 3600, 3))
    _kv(b, "e_gpu_wh", z(j.e_gpu_j / 3600, 3))
    _kv(b, "e_wh", z((j.e_cpu_j + j.e_gpu_j) / 3600, 3))


def summary_json(b: bytearray, j: Job, now: int) -> None:
    common_json(b, j, now)
    _kv(b, "end", str(now))
    b += b"}"


def live_json(b: bytearray, j: Job, now: int) -> None:
    common_json(b, j, now)
    b += b',"now":{'
    first = True
    for s in range(NS):
        if j.last[s] == MISSING:
            continue
        if not first:
            b += b","
        first = False
        json_str(b, SERIES_NAMES[s])
        b += b":" + util.zfmt(float(j.last[s]) / float(SERIES_SCALES[s])).encode()
    b += b'},"spark":['
    n = len(j.spark)
    for i in range(n):
        if i > 0:
            b += b","
        x = j.spark[(j.spark_head + i) % n]
        b += b"null" if math.isnan(x) else util.zfmt32(x, 2).encode()
    b += b"]}"


def encode_block(lease: bytes, unit: bytes, start: int, block: list[list[int]]) -> bytearray:
    p = bytearray()
    put_str(p, lease)
    put_str(p, unit)
    p += struct.pack("<qII", start, INTERVAL, BLOCK_SLOTS)
    put_varint(p, NS)
    for s in range(NS):
        put_str(p, SERIES_NAMES[s].encode())
        put_varint(p, SERIES_SCALES[s])
        encode_column(p, block[s])
    return p


def frames(data: bytes) -> list[bytes]:
    out = []
    pos = 0
    n = len(data)
    while n - pos >= 8:
        ln, crc = struct.unpack_from("<II", data, pos)
        if ln > n - pos - 8:
            break
        payload = data[pos + 8:pos + 8 + ln]
        if crc32(payload) != crc:
            break
        out.append(payload)
        pos += 8 + ln
    return out


def _parse_i64_name(s: str) -> int | None:
    try:
        if not s or s != s.strip() or not s.lstrip("+-").isdigit():
            return None
        v = int(s)
    except ValueError:
        return None
    return v if -(1 << 63) <= v < (1 << 63) else None


def read_job_series(d: str, key: bytes, start_hint: int) -> Result:
    lo = (1 << 63) - 1
    hi = -(1 << 63)
    files: list[int] = []
    try:
        names = os.listdir(d)
    except OSError:
        names = []
    for name in names:
        if not name.endswith(".vjs"):
            continue
        dv = _parse_i64_name(name[:-4])
        if dv is None or not util.sane_time(dv):
            continue
        if start_hint > 0 and dv + 86400 < start_hint:
            continue
        files.append(dv)
    files.sort()
    blocks: list[bytes] = []
    for dv in files:
        try:
            data = util.read_file(f"{d}/{dv}.vjs", 1 << 30)
        except OSError:
            continue
        for payload in frames(data):
            r = Reader(payload)
            try:
                lease = r.str()
                unit = r.str()
                if lease != key and unit != key:
                    continue
                st = r.i64()
            except Corrupt:
                continue
            if not util.sane_time(st):
                continue
            lo = min(lo, st)
            hi = max(hi, st + BLOCK_SLOTS * INTERVAL)
            blocks.append(payload)
    if start_hint > 0 and util.sane_time(start_hint):
        lo = min(lo, start_hint - start_hint % INTERVAL)
        hi = max(hi, util.now() + INTERVAL)
    if lo > hi:
        lo, hi = 0, INTERVAL
    span = hi - lo
    step = max(INTERVAL, (span + 3999) // 4000)
    step += (INTERVAL - step % INTERVAL) % INTERVAL
    res = Result(SERIES_NAMES, lo, hi, step, "job")
    for i, sr in enumerate(res.series):
        sr.scale = SERIES_SCALES[i]
    for payload in blocks:
        r = Reader(payload)
        try:
            r.str()
            r.str()
            st = r.i64()
            iv = r.u32()
            n = r.u32()
            if n != BLOCK_SLOTS or iv != INTERVAL:
                continue
            ns = r.varint()
        except Corrupt:
            continue
        k = 0
        while k < ns:
            k += 1
            try:
                nameb = r.str()
                scale = r.varint()
                col = decode_column(r, BLOCK_SLOTS)
            except Corrupt:
                break
            if scale == 0 or scale > 0xFFFFFFFF:
                continue
            for si, sn in enumerate(SERIES_NAMES):
                if sn.encode() == nameb:
                    res.add_raw_slots(si, st, iv, col, scale)
    return res


def _tree_unit(le: Lease) -> bytes:
    if le.run_unit:
        return le.run_unit
    if le.unit:
        return le.unit
    return b"pid-%d" % le.pid


# struct kinfo_proc (LP64, arm64 and x86_64) is 648 bytes: kp_proc.p_starttime
# (timeval: i64 sec, i32 usec) at 0, p_pid at 40, kp_eproc.e_ppid at 560
_KINFO = struct.Struct("<qi28xi516xi84x")
# rusage_info_v6 after the 16-byte UUID: f0/f1 CPU, f7 footprint, f10/f11
# reaped children's CPU, f16/f17 disk bytes, f40 energy nJ
_RI = struct.Struct("<16x2Q40xQ16x2Q32x2Q176xQ")


class _MacProcs:
    """The process table (sysctl KERN_PROC_ALL) and proc_pid_rusage."""

    def __init__(self) -> None:
        import ctypes as C

        from .collect import darwin as d
        self.C = C
        self.d = d
        self.tb_num = self.tb_den = 1
        tb = d.TimebaseInfo()
        if d.mach_timebase_info(C.byref(tb)) == 0 and tb.denom > 0:
            self.tb_num, self.tb_den = tb.numer, tb.denom
        self.mib = (C.c_int * 3)(1, 14, 0)  # CTL_KERN, KERN_PROC, KERN_PROC_ALL
        self.raw: Any = None
        self.ri = d.make_rusage_buf()
        self.ri_mv = memoryview(self.ri).cast("B")
        self.v6_ok = False

    def load(self) -> list[tuple[int, int, int]] | None:
        C, d = self.C, self.d
        kp = _KINFO.size
        for _ in range(4):
            need = C.c_size_t(0)
            if self.raw is None or len(self.raw) < 64 * kp:
                if d.sysctl(self.mib, 3, None, C.byref(need), None, 0) != 0:
                    return None
                self.raw = (C.c_uint8 * (need.value + need.value // 4 + 16 * kp))()
            n = C.c_size_t(len(self.raw))
            if d.sysctl(self.mib, 3, self.raw, C.byref(n), None, 0) != 0:
                # ENOMEM: the table grew past the buffer
                if d.sysctl(self.mib, 3, None, C.byref(need), None, 0) != 0:
                    return None
                self.raw = (C.c_uint8 * max(need.value + need.value // 4, len(self.raw) * 2))()
                continue
            mv = memoryview(self.raw).cast("B")[: n.value - n.value % kp]
            procs = [(ppid, pid, max(sec, 0) * 1_000_000 + max(usec, 0))
                     for sec, usec, pid, ppid in _KINFO.iter_unpack(mv)]
            procs.sort()
            return procs
        return None

    def read(self, pid: int) -> ProcUsage | None:
        """proc_pid_rusage: v6 for energy, v4 before macOS 14."""
        rusage = self.d.proc_pid_rusage
        v6 = True
        if rusage(pid, 6, self.ri) != 0:
            v6 = False
            if self.v6_ok or rusage(pid, 4, self.ri) != 0:
                return None
        if v6:
            self.v6_ok = True
        u, s, mem, cu, cs, rd, wr, e = _RI.unpack_from(self.ri_mv)
        num, den = self.tb_num, self.tb_den
        return ProcUsage(u * num // den, s * num // den, cu * num // den, cs * num // den, rd, wr, e if v6 else 0,
                         mem, v6)


class Tracker:
    def __init__(self, cfg: Any, col: Any) -> None:
        self.cfg = cfg
        self.jobs: list[Job] = []
        self.leases: list[Lease] = []
        self.state_mtime = 0
        self.state_checked_ns = 0
        self.acc_busy_us = 0.0
        self.acc_pkg_j = 0.0
        self.acc_pkg_known = False
        self.acc_gpu_j = [0.0] * MAX_DEVS
        self.last_gpu_query = 0
        self.last_persist = 0
        self.last_retention = 0
        self.jobs_dir = f"{cfg.data_dir}/jobs"
        util.mkdirp(self.jobs_dir)
        self.restored = False
        # macOS: the process table snapshot and the rusage reader
        self.procs: list[tuple[int, int, int]] = []
        self.mac: Any = None
        if util.IS_MACOS:
            self.mac = _MacProcs()

    def close(self) -> None:
        self.persist(util.now())
        for j in self.jobs:
            self.flush_block(j)
            self.close_job(j)
        self.jobs = []

    # ------------------------------------------------------------ agent-coord state

    def refresh_leases(self, force: bool) -> None:
        now_ns = util.mono_ns()
        if not force and now_ns - self.state_checked_ns < 60_000_000_000:
            return
        self.state_checked_ns = now_ns
        path = f"{self.cfg.agent_coord_dir}/state.json"
        try:
            mt = os.stat(path).st_mtime_ns
        except OSError:
            return
        if mt == self.state_mtime:
            return
        try:
            data = util.read_file(path, 64 << 20)
        except OSError:
            return
        sl = leases_slice(data)
        if sl is None:
            return
        try:
            parsed = json.loads(sl)
        except (ValueError, RecursionError):
            return
        if not isinstance(parsed, list):
            return
        self.leases = []
        for x in parsed:
            if not isinstance(x, dict):
                continue
            le = Lease()
            le.id = _cut(_jstr(x.get("id")))
            le.agent = _cut(_jstr(x.get("agent")))
            le.label = _cut(_jstr(x.get("label")))
            le.repo = _cut(_jstr(x.get("repo")))
            le.run_unit = _cut(_jstr(x.get("run_unit")))
            le.unit = _cut(_jstr(x.get("unit")))
            le.cores = _jnum(x.get("cores"))
            le.mem = _jnum(x.get("mem"))
            le.granted = _jnum(x.get("granted"))
            pid = _jnum(x.get("pid"))
            le.pid = int(pid) if 1 <= pid <= I32_MAX else 0
            lk = x.get("locks")
            if isinstance(lk, list):
                lb = b""
                for item in lk:
                    if not isinstance(item, str):
                        continue
                    if item == "gpu":
                        le.gpu_lock = True
                    w = (b"," if lb else b"") + item.encode("utf-8", "surrogatepass")
                    if len(lb) + len(w) > 96:
                        break
                    lb += w
                le.locks = _cut(lb)
            if le.id:
                self.leases.append(le)
        self.state_mtime = mt

    def find_lease(self, lid: bytes) -> Lease | None:
        return next((le for le in self.leases if le.id == lid), None)

    def find_lease_by_unit(self, unit: bytes) -> Lease | None:
        for le in self.leases:
            if (le.run_unit and le.run_unit == unit) or (le.unit and le.unit == unit):
                return le
        return None

    # ------------------------------------------------------------ discovery

    def find_job(self, unit: bytes) -> Job | None:
        return next((j for j in self.jobs if j.unit == unit), None)

    def discover(self, now: int) -> None:
        root = self.cfg.cgroup_root.encode("utf-8", "surrogateescape")
        try:
            slices = os.listdir(root)
        except OSError:
            return
        for sl in slices:
            if not sl.endswith(b".slice"):
                continue
            sdir = root + b"/" + sl
            try:
                units = os.listdir(sdir)
            except OSError:
                continue
            for unit in units:
                is_scope = unit.startswith(b"agent-coord-L") and unit.endswith(b".scope")
                is_service = unit.endswith(b".service") and unit != b"agent-coord.service"
                if not is_scope and not is_service:
                    continue
                if len(unit) > NAME_MAX:
                    continue
                j = self.find_job(unit)
                if j is not None:
                    j.last_seen = now
                    continue
                lease: Lease | None
                if is_scope:
                    rest = unit[len(b"agent-coord-"):]
                    dash = rest.find(b"-")
                    lid = rest if dash < 0 else rest[:dash]
                    lease = self.find_lease(lid)
                    if lease is None:
                        self.refresh_leases(True)
                        lease = self.find_lease(lid)
                        if lease is None:
                            lease = Lease()
                            lease.id = _cut(lid)
                else:
                    lease = self.find_lease_by_unit(unit)
                    if lease is None:
                        continue
                if len(self.jobs) >= MAX_JOBS:
                    return
                self.add_job(lease, unit, sdir + b"/" + unit, now)

    def add_job(self, lease: Lease, unit: bytes, cdir: bytes, now: int) -> None:
        for j in self.jobs:
            if lease.id and j.lease.id == lease.id:
                self.close_job(j)
                j.unit = unit
                j.alive = True
                j.prev_cpu = None
                j.prev_io = None
                j.prev_psi = [None, None, None]
                j.cpu_base = None
                j.io_base = None
                j.psi_base = [None, None, None]
                self.open_fds(j, cdir)
                return
        j = Job(lease, grant_time(lease.granted, now), now)
        j.unit = unit
        j.clear_block(now - now % INTERVAL)
        self.open_fds(j, cdir)
        self.jobs.append(j)
        self.restore(j)

    def open_fds(self, j: Job, cdir: bytes) -> None:
        for i, f in enumerate(CG_FILES):
            j.fds[i] = _open(cdir + b"/" + f.encode())

    def close_job(self, j: Job) -> None:
        for i, fd in enumerate(j.fds):
            if fd >= 0:
                try:
                    os.close(fd)
                except OSError:
                    pass
                j.fds[i] = -1

    # ------------------------------------------------------------ sampling

    def tick(self, now: int, col: Any) -> None:
        if self.mac is not None:
            if now % INTERVAL != 0:
                return
            self.restored = True
            pt = time.thread_time_ns()
            pt = self.tick_trees(now, pt)
            self.end_tick(now, pt)
            return
        sh = col.shared
        self.acc_busy_us += sh.busy_us
        if sh.pkg_w is not None:
            self.acc_pkg_j += sh.pkg_w * sh.dt_s
            self.acc_pkg_known = True
        for i in range(MAX_DEVS):
            w = sh.gpu_w[i]
            if w is not None:
                self.acc_gpu_j[i] += w * sh.dt_s
        if now % INTERVAL != 0:
            return
        self.restored = True
        tc = time.thread_time_ns
        pt = tc()
        self.refresh_leases(False)
        t = tc(); prof_ns[0] += t - pt; pt = t  # noqa: E702
        self.discover(now)
        t = tc(); prof_ns[1] += t - pt; pt = t  # noqa: E702
        now_ns = util.mono_ns()
        total_job_cpu = 0.0
        for j in self.jobs:
            if not j.alive:
                continue
            self.sample_job(j, now_ns)
            total_job_cpu += j.cpu_delta_us
        t = tc(); prof_ns[2] += t - pt; pt = t  # noqa: E702
        self.sample_gpu(col, now)
        t = tc(); prof_ns[3] += t - pt; pt = t  # noqa: E702
        busy = max(self.acc_busy_us, total_job_cpu)
        sm_total = 0.0
        lock_holders = 0
        for j in self.jobs:
            if not j.alive:
                continue
            if j.sm_seen:
                sm_total += j.sm_now
            if j.lease.gpu_lock:
                lock_holders += 1
        gpu_j = 0.0
        for x in self.acc_gpu_j:
            gpu_j += x
        for j in self.jobs:
            if not j.alive:
                continue
            ej = 0.0
            if self.acc_pkg_known and busy > 0:
                ej = self.acc_pkg_j * (j.cpu_delta_us / busy)
            eg = 0.0
            if sm_total > 0:
                eg = gpu_j * (j.sm_now / sm_total)
            elif lock_holders > 0 and j.lease.gpu_lock:
                eg = gpu_j / float(lock_holders)
            j.e_cpu_j += ej
            j.e_gpu_j += eg
            w = (ej + eg) / float(INTERVAL)
            self.record(j, now, S_W, util.sat_i64(util.round_half_away(w * 10)))
            if j.vram_now > 0 or j.sm_seen:
                self.record(j, now, S_VRAM, j.vram_now >> 20)
                self.record(j, now, S_SM, util.sat_i64(util.round_half_away(j.sm_now)))
        self.acc_busy_us = 0.0
        self.acc_pkg_j = 0.0
        self.acc_pkg_known = False
        self.acc_gpu_j = [0.0] * MAX_DEVS
        self.end_tick(now, pt)

    def end_tick(self, now: int, pt: int) -> None:
        """Drop finished jobs (summary line), persist and apply retention."""
        tc = time.thread_time_ns
        # finished jobs: cgroup (or process tree) gone (swap-remove, as Zig)
        i = 0
        while i < len(self.jobs):
            j = self.jobs[i]
            if not j.alive and now - j.last_seen > 10:
                self.finish(j, now)
                self.jobs[i] = self.jobs[-1]
                self.jobs.pop()
            else:
                i += 1
        t = tc(); prof_ns[5] += t - pt; pt = t  # noqa: E702
        if now - self.last_persist >= 60:
            self.persist(now)
            self.last_persist = now
        if now - self.last_retention >= 86400:
            self.retention(now)
            self.last_retention = now
        t = tc(); prof_ns[4] += t - pt  # noqa: E702

    def sample_job(self, j: Job, now_ns: int) -> None:
        dt = (now_ns - j.prev_ns) / 1e9 if j.prev_ns > 0 else 0.0
        j.cpu_delta_us = 0.0
        now = util.now()
        text = _pread(j.fds[0])
        if text is None:
            j.alive = False
            return
        j.last_seen = now
        self.record_cpu(j, now, dt, P.parse_cpu_stat(text))
        m = _pread(j.fds[1])
        if m is not None:
            cur = P.parse_u64(m.strip(b" \n"))
            if cur is not None:
                self.record_mem(j, now, cur)
        m = _pread(j.fds[2])
        if m is not None:
            pk = P.parse_u64(m.strip(b" \n"))
            if pk is not None:
                j.mem_peak = max(j.mem_peak, pk)
        m = _pread(j.fds[3])
        if m is not None:
            self.record_io(j, now, dt, P.parse_io_stat(m))
        for k in range(3):
            text = _pread(j.fds[4 + k])
            if text is None:
                continue
            v = P.parse_pressure(text).some_us
            if v is None:
                continue
            if j.psi_base[k] is None:
                j.psi_base[k] = v
            pp = j.prev_psi[k]
            if pp is not None and dt > 0:
                self.record(j, now, S_PSI_CPU + k, int(util.round_half_away(min(100.0, float(max(v - pp, 0)) / (dt * 1e4)))))
            j.prev_psi[k] = v
            j.psi_us[k] = v
        j.prev_ns = now_ns

    def record_cpu(self, j: Job, now: int, dt: float, cs: P.CpuStat) -> None:
        """Cumulative CPU of a job: the cpu and cpu.sys series, peaks, sparkline."""
        if j.cpu_base is None:
            j.cpu_base = cs
        p = j.prev_cpu
        if p is not None and dt > 0:
            d = float(max(cs.usage_us - p.usage_us, 0))
            j.cpu_delta_us = d
            cores = d / 1e6 / dt
            self.record(j, now, S_CPU, util.sat_i64(util.round_half_away(cores * 100)))
            self.record(j, now, S_CPU_SYS, util.sat_i64(util.round_half_away(float(max(cs.system_us - p.system_us, 0)) / 1e6 / dt * 100)))
            j.cores_max = max(j.cores_max, cores)
            j.hist[int(min(255.0, util.round_half_away(cores * 4)))] += 1
            j.spark[j.spark_head] = _f32(cores)
            j.spark_head = (j.spark_head + 1) % len(j.spark)
        j.prev_cpu = cs
        j.cpu = cs

    def record_mem(self, j: Job, now: int, cur: int) -> None:
        """Memory in use now (bytes): the mem series, average and peak."""
        self.record(j, now, S_MEM, cur >> 20)
        j.mem_sum += float(cur)
        j.mem_n += 1
        j.mem_peak = max(j.mem_peak, cur)

    def record_io(self, j: Job, now: int, dt: float, io: tuple[int, int]) -> None:
        """Cumulative disk bytes read and written: the io.r and io.w series."""
        if j.io_base is None:
            j.io_base = io
        pi = j.prev_io
        if pi is not None and dt > 0:
            self.record(j, now, S_IO_R, int(sig(float(max(io[0] - pi[0], 0)) / 1024 / dt, 2)))
            self.record(j, now, S_IO_W, int(sig(float(max(io[1] - pi[1], 0)) / 1024 / dt, 2)))
        j.prev_io = io
        j.io = io

    # ------------------------------------------------------------ macOS trees

    def job_of_lease(self, lid: bytes) -> Job | None:
        for j in self.jobs:
            if j.lease.id == lid:
                return j
        return None

    def sample_tree(self, j: Job, now: int, now_ns: int) -> None:
        tr = j.tree
        assert tr is not None
        if j.tree_start == 0:
            for _ppid, pid, st in self.procs:
                if pid == j.tree_root:
                    j.tree_start = st
            if j.tree_start == 0:
                j.alive = False
                return
        if not tr.sample(self.procs, j.tree_root, j.tree_start, self.mac.read):
            j.alive = False
            return
        j.last_seen = now
        dt = (now_ns - j.prev_ns) / 1e9 if j.prev_ns > 0 else 0.0
        j.cpu_delta_us = 0.0
        # a root older than the grant (hold --pid of a shell): its earlier CPU
        # time is not the job's
        if j.cpu_base is None:
            root_s = j.tree_start / 1e6
            if j.lease.granted > 0 and root_s < j.lease.granted - 2:
                j.life_base = (tr.u, tr.s)
        cs = P.CpuStat()
        cs.user_us = max(tr.u - j.life_base[0], 0) // 1000
        cs.system_us = max(tr.s - j.life_base[1], 0) // 1000
        cs.usage_us = cs.user_us + cs.system_us
        self.record_cpu(j, now, dt, cs)
        self.record_mem(j, now, tr.mem)
        self.record_io(j, now, dt, (tr.rd, tr.wr))
        if tr.has_e:
            if j.prev_e is not None and dt > 0:
                ej = max(tr.e - j.prev_e, 0) / 1e9
                j.e_cpu_j += ej
                self.record(j, now, S_W, util.sat_i64(util.round_half_away(ej / dt * 10)))
            j.prev_e = tr.e
        j.prev_ns = now_ns

    def tick_trees(self, now: int, pt: int) -> int:
        """Leases with a pid become jobs; each job's process tree is walked in
        one process table snapshot."""
        tc = time.thread_time_ns
        self.refresh_leases(True)
        t = tc(); prof_ns[0] += t - pt; pt = t  # noqa: E702
        for j in self.jobs:
            j.alive = False
        want_new = False
        for le in self.leases:
            if le.pid <= 0:
                continue
            j = self.job_of_lease(le.id)
            if j is None:
                want_new = True
                continue
            if j.tree_root != le.pid:
                # the lease's pid changed (a restarted unit or pidfile): follow
                # the new tree; the job's totals keep counting
                j.tree_root = le.pid
                j.tree_start = 0
                assert j.tree is not None
                j.tree.clear()
                j.unit = _cut(_tree_unit(le))
            j.alive = True
        if not want_new and not any(j.alive for j in self.jobs):
            return pt
        procs = self.mac.load()
        if procs is None:
            return pt
        self.procs = procs
        t = tc(); prof_ns[1] += t - pt; pt = t  # noqa: E702
        # a lease becomes a job once its process is seen (a lease whose process
        # has ended is not tracked again)
        if want_new:
            pids = {p[1] for p in procs}
            for le in self.leases:
                if le.pid <= 0 or self.job_of_lease(le.id) is not None:
                    continue
                if len(self.jobs) >= MAX_JOBS:
                    break
                if le.pid not in pids:
                    continue
                j = Job(le, grant_time(le.granted, now), now)
                j.unit = _cut(_tree_unit(le))
                j.tree = ProcTree()
                j.tree_root = le.pid
                j.clear_block(now - now % INTERVAL)
                self.jobs.append(j)
                self.restore(j)
        now_ns = util.mono_ns()
        for j in self.jobs:
            if j.alive:
                self.sample_tree(j, now, now_ns)
        t = tc(); prof_ns[2] += t - pt; pt = t  # noqa: E702
        return pt

    def sample_gpu(self, col: Any, now: int) -> None:
        nv = getattr(col, "nv", None)
        if nv is None:
            return
        anyj = any(j.alive for j in self.jobs)
        if anyj and now - self.last_gpu_query >= GPU_EVERY:
            self.last_gpu_query = now
            for j in self.jobs:
                j.vram_now = 0
                j.sm_now = 0.0
                j.sm_seen = False
            tc = time.thread_time_ns
            for dv in range(nv.n):
                pt = tc()
                procs = nv.processes(dv)
                for pid, used in procs:
                    ji = self.job_of_pid(pid)
                    if ji is None:
                        continue
                    if used < (1 << 50):
                        self.jobs[ji].vram_now += used
                t = tc(); prof_ns[6] += t - pt; pt = t  # noqa: E702
                ps = nv.process_util(dv)
                t = tc(); prof_ns[7] += t - pt; pt = t  # noqa: E702
                for k, (pid, _ts, _sm) in enumerate(ps):
                    if any(e[0] == pid for e in ps[:k]):
                        continue
                    ssum = 0.0
                    cnt = 0.0
                    for e in ps[k:]:
                        if e[0] == pid:
                            ssum += float(e[2])
                            cnt += 1
                    ji = self.job_of_pid(pid)
                    if ji is None:
                        continue
                    jj = self.jobs[ji]
                    jj.sm_now += ssum / cnt
                    jj.sm_seen = True
            for j in self.jobs:
                j.sm_now = min(j.sm_now, 100.0)
        for j in self.jobs:
            if not j.alive:
                continue
            j.vram_peak = max(j.vram_peak, j.vram_now)
            if j.sm_seen:
                j.sm_sum += j.sm_now
                j.sm_n += 1
                if j.sm_now > 0:
                    j.gpu_active_s += INTERVAL

    def job_of_pid(self, pid: int) -> int | None:
        try:
            with open(f"/proc/{pid}/cgroup", "rb", buffering=0) as f:
                text = f.read(1024).strip(b" \t\r\n")
        except OSError:
            return None
        cg = P.cgroup_v2_path(text)
        if cg is None:
            return None
        for i, j in enumerate(self.jobs):
            if j.alive and j.unit in cg:
                return i
        return None

    def record(self, j: Job, now: int, s: int, v: int) -> None:
        if now >= j.block_start + BLOCK_SLOTS * INTERVAL:
            self.flush_block(j)
            j.clear_block(now - now % INTERVAL)
        if now < j.block_start:
            return
        slot = (now - j.block_start) // INTERVAL
        j.block[s][slot] = min(max(v, I32_MIN + 1), I32_MAX)
        j.block_used = True
        j.last[s] = v

    # ------------------------------------------------------------ files

    def flush_block(self, j: Job) -> None:
        if not j.block_used:
            return
        p = encode_block(j.lease.id, j.unit, j.block_start, j.block)
        frame = struct.pack("<II", len(p), crc32(p)) + bytes(p)
        day = j.block_start - j.block_start % 86400
        try:
            fd = os.open(f"{self.jobs_dir}/{day}.vjs", os.O_WRONLY | os.O_CREAT | os.O_APPEND | os.O_CLOEXEC, 0o600)
        except OSError:
            return
        try:
            util.write_all(fd, frame)
            util.fsync(fd)
        except OSError:
            return
        finally:
            os.close(fd)
        j.block_used = False

    def finish(self, j: Job, now: int) -> None:
        self.flush_block(j)
        self.close_job(j)
        b = bytearray()
        summary_json(b, j, now)
        b += b"\n"
        try:
            fd = os.open(f"{self.jobs_dir}/{month_name(now)}.jsonl", os.O_WRONLY | os.O_CREAT | os.O_APPEND | os.O_CLOEXEC, 0o600)
        except OSError:
            return
        try:
            util.write_all(fd, b)
            util.fsync(fd)
        except OSError:
            pass
        finally:
            os.close(fd)

    def persist(self, now: int) -> None:
        b = bytearray()
        z = util.zfmt
        for j in self.jobs:
            if not j.alive:
                continue
            line = (j.unit + f" {j.start} {z(j.e_cpu_j, 3)} {z(j.e_gpu_j, 3)} {z(j.cores_max, 3)} {j.mem_peak} "
                    f"{j.vram_peak} {z(j.sm_sum, 1)} {j.sm_n} {z(j.gpu_active_s, 1)}\n".encode())
            if len(line) > 512:
                continue
            b += line
        try:
            util.write_atomic(self.jobs_dir, "live.state", b)
        except OSError:
            pass

    def restore(self, j: Job) -> None:
        try:
            data = util.read_file(f"{self.jobs_dir}/live.state", 1 << 20)
        except OSError:
            return

        def pf(x: bytes | None) -> float:
            v = P.parse_float(x if x is not None else b"0")
            return 0.0 if v is None else v

        def pu(x: bytes | None) -> int:
            v = P.parse_u64(x if x is not None else b"0")
            return 0 if v is None else v

        for line in data.split(b"\n"):
            f = [x for x in line.split(b" ") if x]
            if not f or f[0] != j.unit:
                continue
            g = (f[i] if i < len(f) else None for i in range(1, 10))
            sv = next(g)
            st = P.parse_i64(sv) if sv is not None and sv == sv.strip() else (0 if sv is None else None)
            if st is None:
                st = j.start
            if util.sane_time(st):
                j.start = st
            j.e_cpu_j = pf(next(g))
            j.e_gpu_j = pf(next(g))
            j.cores_max = pf(next(g))
            j.mem_peak = pu(next(g))
            j.vram_peak = pu(next(g))
            j.sm_sum = pf(next(g))
            j.sm_n = pu(next(g))
            j.gpu_active_s = pf(next(g))
            return

    def retention(self, now: int) -> None:
        try:
            names = os.listdir(self.jobs_dir)
        except OSError:
            return
        cutoff = util.sat64(now - self.cfg.jobs_retention)
        old: list[str] = []
        for name in names:
            o = False
            if name.endswith(".vjs"):
                s = _parse_i64_name(name[:-4])
                if s is None:
                    continue
                o = util.sat64(s + 86400) < cutoff
            elif name.endswith(".jsonl") and len(name.encode()) == 13:
                y = _parse_i64_name(name[0:4])
                m = _parse_i64_name(name[5:7])
                if y is None or m is None:
                    continue
                month_end = month_start(y + 1 if m == 12 else y, 1 if m == 12 else m + 1)
                o = month_end < cutoff
            if o and len(name.encode()) < 64:
                old.append(name)
        for name in old:
            try:
                os.unlink(f"{self.jobs_dir}/{name}")
            except OSError:
                pass

    # ------------------------------------------------------------ API

    def write_json(self, out: bytearray, since: int) -> None:
        now = util.now()
        out += b'{"live":['
        first = True
        for j in self.jobs:
            if not j.alive:
                continue
            if not first:
                out += b","
            first = False
            live_json(out, j, now)
        out += b'],"done":['
        if since > 0:
            append_summaries(self.jobs_dir, since, out)
        # agent-coord is optional: say whether its state file exists
        found = os.path.exists(f"{self.cfg.agent_coord_dir}/state.json")
        out += b'],"agent_coord":true}' if found else b'],"agent_coord":false}'

    def series(self, key_in: bytes | str) -> Result:
        key = key_in.encode("utf-8", "surrogateescape") if isinstance(key_in, str) else key_in
        live: Job | None = None
        for j in self.jobs:
            if j.lease.id == key or j.unit == key:
                live = j
        res = read_job_series(self.jobs_dir, key, live.start if live is not None else 0)
        if live is not None and live.block_used:
            for s in range(NS):
                res.add_raw_slots(s, live.block_start, INTERVAL, live.block[s], SERIES_SCALES[s])
        return res

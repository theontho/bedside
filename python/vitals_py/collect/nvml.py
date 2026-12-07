"""NVIDIA Management Library through ctypes dlopen("libnvidia-ml.so.1") (nvml.zig).

No process is ever spawned. Every symbol is optional except init/count/handle.
"""
from __future__ import annotations

import ctypes as C
import os
from ctypes import byref, c_int, c_uint, c_ulonglong, c_void_p
from dataclasses import dataclass
from typing import Any

MAX_DEVS = 8


class Utilization(C.Structure):
    _fields_ = [("gpu", c_uint), ("memory", c_uint)]


class Memory(C.Structure):
    _fields_ = [("total", c_ulonglong), ("free", c_ulonglong), ("used", c_ulonglong)]


class ProcessInfo(C.Structure):
    _fields_ = [("pid", c_uint), ("used_gpu_memory", c_ulonglong), ("gpu_instance_id", c_uint), ("compute_instance_id", c_uint)]


class ProcessUtil(C.Structure):
    _fields_ = [("pid", c_uint), ("timestamp", c_ulonglong), ("sm_util", c_uint), ("mem_util", c_uint),
                ("enc_util", c_uint), ("dec_util", c_uint)]


@dataclass
class Stats:
    util: int | None = None
    mem_util: int | None = None
    mem_used: int | None = None
    mem_total: int | None = None
    power_w: float | None = None
    limit_w: float | None = None
    temp: int | None = None
    sm_mhz: int | None = None
    mem_mhz: int | None = None
    reasons: int | None = None
    fan: int | None = None
    pstate: int | None = None


def _sym(lib: Any, *names: str) -> Any:
    for n in names:
        try:
            f = getattr(lib, n)
        except AttributeError:
            continue
        f.restype = c_int
        return f
    return None


def _dlclose(lib: Any) -> None:
    try:
        import _ctypes

        _ctypes.dlclose(lib._handle)
    except (ImportError, AttributeError, OSError):
        pass


def _strip(s: str, prefix: str) -> str:
    return s[len(prefix):] if s.startswith(prefix) else s


class Nvml:
    def __init__(self, lib: Any) -> None:
        self.lib = lib
        self.f_name = _sym(lib, "nvmlDeviceGetName")
        self.f_util = _sym(lib, "nvmlDeviceGetUtilizationRates")
        self.f_mem = _sym(lib, "nvmlDeviceGetMemoryInfo")
        self.f_power = _sym(lib, "nvmlDeviceGetPowerUsage")
        self.f_limit = _sym(lib, "nvmlDeviceGetEnforcedPowerLimit")
        self.f_temp = _sym(lib, "nvmlDeviceGetTemperature")
        self.f_clock = _sym(lib, "nvmlDeviceGetClockInfo")
        self.f_reasons = _sym(lib, "nvmlDeviceGetCurrentClocksEventReasons", "nvmlDeviceGetCurrentClocksThrottleReasons")
        self.f_fan = _sym(lib, "nvmlDeviceGetFanSpeed")
        self.f_pstate = _sym(lib, "nvmlDeviceGetPerformanceState")
        self.f_compute = _sym(lib, "nvmlDeviceGetComputeRunningProcesses_v3", "nvmlDeviceGetComputeRunningProcesses_v2")
        self.f_graphics = _sym(lib, "nvmlDeviceGetGraphicsRunningProcesses_v3", "nvmlDeviceGetGraphicsRunningProcesses_v2")
        self.f_putil = _sym(lib, "nvmlDeviceGetProcessUtilization")
        self.devs: list[c_void_p] = []
        self.names: list[str] = []
        self.last_putil_ts = [0] * MAX_DEVS
        self._u = Utilization()
        self._m = Memory()
        self._x = c_uint(0)
        self._r = c_ulonglong(0)
        self._p = c_int(0)

    @property
    def n(self) -> int:
        return len(self.devs)

    @classmethod
    def load(cls) -> Nvml | None:
        """A library that found a GPU stays loaded for the life of the process.
        As in Zig, one that finds none is shut down and unloaded: on a host with
        NVIDIA's userspace but no NVIDIA GPU, nvmlInit's ~18 MiB would otherwise
        stay resident in the daemon."""
        # no NVIDIA kernel driver: nvmlInit would fail, and it loads libcuda
        # first, which stays mapped after dlclose (as Zig)
        if not os.path.exists("/proc/driver/nvidia/version"):
            return None
        try:
            lib = C.CDLL("libnvidia-ml.so.1", mode=C.RTLD_LOCAL)
        except OSError:
            return None
        nv = cls._load_from(lib)
        if nv is None:
            shutdown = _sym(lib, "nvmlShutdown")
            if shutdown is not None:
                shutdown()  # NOT_INITIALIZED when nvmlInit failed
            _dlclose(lib)
        return nv

    @classmethod
    def _load_from(cls, lib: Any) -> Nvml | None:
        init = _sym(lib, "nvmlInit_v2")
        count = _sym(lib, "nvmlDeviceGetCount_v2")
        handle = _sym(lib, "nvmlDeviceGetHandleByIndex_v2")
        if init is None or count is None or handle is None:
            return None
        if init() != 0:
            return None
        self = cls(lib)
        cnt = c_uint(0)
        if count(byref(cnt)) != 0:
            return None
        for i in range(cnt.value):
            if len(self.devs) == MAX_DEVS:
                break
            h = c_void_p(None)
            if handle(c_uint(i), byref(h)) != 0:
                continue
            self.devs.append(h)
            name = "NVIDIA GPU"
            buf = C.create_string_buffer(96)
            if self.f_name is not None and self.f_name(h, buf, c_uint(96)) == 0:
                name = buf.value.decode("utf-8", "surrogateescape")
            name = _strip(_strip(name, "NVIDIA "), "GeForce ")
            from ..util import utf8_prefix
            self.names.append(utf8_prefix(name.encode("utf-8", "surrogateescape"), 63).decode("utf-8", "surrogateescape"))
        if not self.devs:
            return None
        return self

    @staticmethod
    def page_out_init_memory() -> int:
        """MADV_PAGEOUT the anonymous mappings after libnvidia-ml (its init .bss)."""
        try:
            with open("/proc/self/maps", "rb") as f:
                maps = f.read(64 << 20)
        except OSError:
            return 0
        libc = C.CDLL(None, use_errno=True)
        madvise = libc.madvise
        madvise.argtypes = [c_void_p, C.c_size_t, c_int]
        madvise.restype = c_int
        prev_nv = False
        total = 0
        for line in maps.split(b"\n"):
            fl = line.split()
            if not fl:
                continue
            path = fl[5] if len(fl) > 5 else b""
            rng = fl[0]
            dash = rng.find(b"-")
            if dash < 0:
                continue
            try:
                lo = int(rng[:dash], 16)
                hi = int(rng[dash + 1:], 16)
            except ValueError:
                continue
            if not path and prev_nv and hi - lo >= 1 << 20:
                if madvise(lo, hi - lo, 21) == 0:
                    total += hi - lo
            prev_nv = b"libnvidia-ml" in path or b"libcuda" in path
        return total

    def read(self, i: int, slow: bool) -> Stats:
        h = self.devs[i]
        s = Stats()
        x = self._x
        if self.f_util is not None and self.f_util(h, byref(self._u)) == 0:
            s.util = self._u.gpu
            s.mem_util = self._u.memory
        if self.f_mem is not None and self.f_mem(h, byref(self._m)) == 0:
            s.mem_used = self._m.used
            s.mem_total = self._m.total
        if self.f_power is not None and self.f_power(h, byref(x)) == 0:
            s.power_w = x.value / 1000
        if slow and self.f_limit is not None and self.f_limit(h, byref(x)) == 0:
            s.limit_w = x.value / 1000
        if self.f_temp is not None and self.f_temp(h, 0, byref(x)) == 0:
            s.temp = x.value
        if self.f_clock is not None:
            if self.f_clock(h, 1, byref(x)) == 0:
                s.sm_mhz = x.value
            if self.f_clock(h, 2, byref(x)) == 0:
                s.mem_mhz = x.value
        if self.f_reasons is not None and self.f_reasons(h, byref(self._r)) == 0:
            s.reasons = self._r.value
        if slow:
            if self.f_fan is not None and self.f_fan(h, byref(x)) == 0:
                s.fan = x.value
            if self.f_pstate is not None and self.f_pstate(h, byref(self._p)) == 0:
                s.pstate = self._p.value
        return s

    def processes(self, i: int, cap: int = 256) -> list[tuple[int, int]]:
        """(pid, vram bytes) of compute and graphics processes on device i."""
        out: list[tuple[int, int]] = []
        buf = (ProcessInfo * cap)()
        n = 0
        for f in (self.f_compute, self.f_graphics):
            if f is None:
                continue
            cnt = c_uint(cap - n)
            if cnt.value > 0 and f(self.devs[i], byref(cnt), C.byref(buf, n * C.sizeof(ProcessInfo))) == 0:
                n += min(cnt.value, cap - n)
        for p in buf[:n]:
            out.append((p.pid, p.used_gpu_memory))
        return out

    def process_util(self, i: int, cap: int = 256) -> list[tuple[int, int, int]]:
        """(pid, timestamp, sm_util) samples since the previous call."""
        if self.f_putil is None:
            return []
        buf = (ProcessUtil * cap)()
        cnt = c_uint(cap)
        if self.f_putil(self.devs[i], buf, byref(cnt), c_ulonglong(self.last_putil_ts[i])) != 0:
            return []
        n = min(cnt.value, cap)
        newest = self.last_putil_ts[i]
        out = []
        for p in buf[:n]:
            newest = max(newest, p.timestamp)
            out.append((p.pid, p.timestamp, p.sm_util))
        self.last_putil_ts[i] = newest
        return out

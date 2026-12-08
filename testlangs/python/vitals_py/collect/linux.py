"""Linux sampler: /proc and /sys, RAPL (direct or vitals-rapl helper), NVML, amdgpu
(collect_linux.zig)."""
from __future__ import annotations

import os
import select
import subprocess
import time

from .. import sensors
from .. import util
from ..codec import MISSING
from ..series import Registry, Sample
from . import parse as P
from .common import agent_kind, sig
from .fs import Fs
from .nvml import MAX_DEVS, Nvml

MAX_CORES = 256
MAX_ITEMS = 32
RESCAN_NS = 60_000_000_000
SLOW_NS = 30_000_000_000
MEDIUM_NS = 5_000_000_000
MAX_CORETEMPS = 128
USER_HZ = 100
NAME_MAX = 255
I64_MAX = (1 << 63) - 1

PROF_NAMES = ["temps", "rapl", "nvml", "amd", "procs", "stat", "psi", "mem", "disk+net"]


def _open(path: str | bytes) -> int:
    try:
        return os.open(path, os.O_RDONLY | os.O_CLOEXEC)
    except (OSError, ValueError):
        return -1


def _close(fd: int) -> None:
    if fd >= 0:
        try:
            os.close(fd)
        except OSError:
            pass


def _pread(fd: int, n: int = 64) -> bytes | None:
    if fd < 0:
        return None
    try:
        return os.pread(fd, n, 0)
    except OSError:
        return None


def read_num(fd: int) -> int | None:
    s = _pread(fd)
    return None if s is None else P.parse_u64(s.strip(b" \n"))


def read_signed(fd: int) -> int | None:
    s = _pread(fd)
    return None if s is None else P.parse_i64(s)


def read_small(path: str | bytes, n: int = 64) -> bytes | None:
    fd = _open(path)
    if fd < 0:
        return None
    try:
        return os.pread(fd, n, 0).strip(b" \t\r\n")
    except OSError:
        return None
    finally:
        os.close(fd)


def _exists(path: str | bytes) -> bool:
    return os.access(path, os.F_OK)


def _listdir(path: str | bytes) -> list[bytes]:
    p = path.encode() if isinstance(path, str) else path
    try:
        return [e for e in os.listdir(p) if e not in (b".", b"..")]
    except OSError:
        return []


def _s(b: bytes) -> str:
    return b.decode("utf-8", "surrogateescape")


def _name(b: bytes) -> bytes:
    return util.utf8_prefix(b, NAME_MAX)


def to_i64(v: int) -> int:
    return min(v, I64_MAX)


def clean_cpu_name(raw: bytes, cap: int = 48) -> bytes:
    """"AMD Ryzen 5 5600X 6-Core Processor" -> "Ryzen 5 5600X 6-Core"."""
    junk = (b"AMD ", b"Intel(R) ", b"Core(TM) ", b"(R)", b"(TM)", b" Processor", b" CPU", b" with Radeon Graphics")
    tmp = bytearray()
    i = 0
    while i < len(raw):
        for j in junk:
            if raw.startswith(j, i):
                i += len(j)
                break
        else:
            if len(tmp) < 256:
                tmp.append(raw[i])
            i += 1
    n = len(tmp)
    if n == 256:
        while n > 0 and tmp[n - 1] & 0xC0 == 0x80:
            n -= 1
        if n > 0 and tmp[n - 1] >= 0xC0:
            n -= 1
    out = bytearray()
    for w in [x for x in bytes(tmp[:n]).split(b" ") if x][:4]:
        if out and len(out) < cap:
            out.append(32)
        out += util.utf8_prefix(w, cap - len(out))
    return bytes(out)


class Rapl:
    ZONE_E = ("/sys/class/powercap/intel-rapl:0/energy_uj", "/sys/class/powercap/intel-rapl:0:0/energy_uj")
    ZONE_M = ("/sys/class/powercap/intel-rapl:0/max_energy_range_uj", "/sys/class/powercap/intel-rapl:0:0/max_energy_range_uj")

    def __init__(self) -> None:
        self.mode = "none"
        self.fds = [-1, -1]
        self.max = [0, 0]
        self.proc: subprocess.Popen[bytes] | None = None
        self.legacy = False
        self.prev: list[int | None] = [None, None]
        self.prev_ns = 0
        self.problem = ""
        self._rbuf = b""

    def init(self) -> None:
        if not _exists(self.ZONE_E[0]):
            self.problem = "no RAPL powercap zone"
            return
        for i in range(2):
            s = read_small(self.ZONE_M[i], 32)
            if s is not None:
                self.max[i] = P.parse_u64(s) or 0
        fd = _open(self.ZONE_E[0])
        if fd >= 0:
            if _pread(fd, 32) is not None:
                self.fds[0] = fd
                self.fds[1] = _open(self.ZONE_E[1])
                self.mode = "direct"
                return
            os.close(fd)
        self._spawn_helper()

    def _spawn_helper(self) -> None:
        cands = []
        try:
            exe = os.readlink("/proc/self/exe")
            cands.append(os.path.join(os.path.dirname(exe), "vitals-rapl"))
        except OSError:
            pass
        cands.append("/usr/local/bin/vitals-rapl")
        for p in cands:
            if not os.access(p, os.X_OK):
                continue
            if self._try_helper(p):
                return
        self.problem = "RAPL is root-only; install vitals-rapl with cap_dac_read_search (see README)"

    def _try_helper(self, path: str) -> bool:
        try:
            self.proc = subprocess.Popen([path], stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                                         env={}, close_fds=True)
        except OSError:
            return False
        self._rbuf = b""
        first = self._read_line()
        if first is None or P.parse_u64(first) is None:
            self._stop_helper()
            return False
        resp = self._request()
        if resp is None:
            self._stop_helper()
            return False
        self.legacy = len(resp.split()) < 4
        self.mode = "helper"
        return True

    def _read_line(self) -> bytes | None:
        p = self.proc
        if p is None or p.stdout is None:
            return None
        fd = p.stdout.fileno()
        while len(self._rbuf) < 128:
            nl = self._rbuf.find(b"\n")
            if nl >= 0:
                line = self._rbuf[:nl]
                self._rbuf = self._rbuf[nl + 1:]
                return line.strip(b" \r")
            pl = select.poll()
            pl.register(fd, select.POLLIN)
            if not pl.poll(500):
                return None
            try:
                k = os.read(fd, 128 - len(self._rbuf))
            except OSError:
                return None
            if not k:
                return None
            self._rbuf += k
        return None

    def _request(self) -> bytes | None:
        p = self.proc
        if p is None or p.stdin is None:
            return None
        try:
            os.write(p.stdin.fileno(), b"z\n")
        except OSError:
            return None
        return self._read_line()

    def _stop_helper(self) -> None:
        p = self.proc
        if p is not None:
            for f in (p.stdin, p.stdout):
                if f is not None:
                    try:
                        f.close()
                    except OSError:
                        pass
            try:
                p.terminate()
                p.wait()
            except OSError:
                pass
        self.proc = None
        self.mode = "none"

    def close(self) -> None:
        if self.mode == "helper":
            self._stop_helper()
        for fd in self.fds:
            _close(fd)
        self.fds = [-1, -1]

    def read(self) -> list[int | None]:
        out: list[int | None] = [None, None]
        if self.mode == "direct":
            for i in range(2):
                s = _pread(self.fds[i], 32)
                if s is not None:
                    out[i] = P.parse_u64(s.strip(b" \n"))
        elif self.mode == "helper":
            resp = self._request()
            if resp is None:
                self._stop_helper()
                self.problem = "vitals-rapl helper stopped answering"
                return out
            f = resp.split()
            out[0] = P.parse_u64(f[0] if f else b"-")
            if not self.legacy:
                out[1] = P.parse_u64(f[1] if len(f) > 1 else b"-")
                if self.max[0] == 0:
                    self.max[0] = P.parse_u64(f[2] if len(f) > 2 else b"-") or 0
                if self.max[1] == 0:
                    self.max[1] = P.parse_u64(f[3] if len(f) > 3 else b"-") or 0
        return out

    def watts(self, now_ns: int) -> list[float | None]:
        e = self.read()
        out: list[float | None] = [None, None]
        dt = ((now_ns - self.prev_ns) & ((1 << 64) - 1)) / 1e9
        for i in range(2):
            cur = e[i]
            p = self.prev[i]
            if cur is not None and p is not None and dt > 0.05:
                out[i] = P.wrap_delta(cur, p, self.max[i]) / 1e6 / dt
            self.prev[i] = cur
        self.prev_ns = now_ns
        return out


class DiskState:
    __slots__ = ("name", "r", "w", "u", "prev", "seen")

    def __init__(self, name: bytes) -> None:
        self.name = name
        self.r = self.w = self.u = 0
        self.prev: tuple[int, int, int] | None = None
        self.seen = False


class NetState:
    __slots__ = ("name", "kind", "rx", "tx", "rxt", "txt", "prev", "seen")

    def __init__(self, name: bytes, kind: str) -> None:
        self.name = name
        self.kind = kind
        self.rx = self.tx = self.rxt = self.txt = 0
        self.prev: tuple[int, int] | None = None
        self.seen = False


class TempState:
    __slots__ = ("name", "fd", "id", "last", "is_cpu")

    def __init__(self, name: bytes, fd: int, sid: int) -> None:
        self.name = name
        self.fd = fd
        self.id = sid
        self.last: int | None = None
        self.is_cpu = name == b"cpu"


class AmdState:
    def __init__(self) -> None:
        self.dev = b""
        self.apu = False
        self.busy = self.vram = self.gtt = self.power = self.metrics = self.temp = -1
        self.vram_total = 0
        self.gtt_total = 0
        self.ids = [0] * 10


class Shared:
    def __init__(self) -> None:
        self.dt_s = 0.0
        self.busy_us = 0.0
        self.pkg_w: float | None = None
        self.gpu_w: list[float | None] = [None] * MAX_DEVS


class Linux:
    prof_names = PROF_NAMES

    def __init__(self, reg: Registry) -> None:
        self.reg = reg
        self.prof_ns = [0] * len(PROF_NAMES)
        self.cores_prev: list[list[int]] = []
        self.ncores = 0
        self.total_prev: list[int] | None = None
        self.forks_prev: int | None = None
        self.prev_ns = 0
        self.fd_stat = _open("/proc/stat")
        self.fd_load = _open("/proc/loadavg")
        self.fd_mem = _open("/proc/meminfo")
        self.fd_vm = _open("/proc/vmstat")
        self.fd_disk = _open("/proc/diskstats")
        self.fd_net = _open("/proc/net/dev")
        self.fd_psi = [_open("/proc/pressure/cpu"), _open("/proc/pressure/memory"), _open("/proc/pressure/io")]
        self.psi_prev: list[list[int | None]] = [[None, None], [None, None], [None, None]]
        self.vm_prev: P.VmStat | None = None
        self.fd_arc = _open("/proc/spl/kstat/zfs/arcstats")
        self.arc_prev: P.Arc | None = None
        self.zram: list[int] = []
        self.disks: list[DiskState] = []
        self.nets: list[NetState] = []
        self.temps: list[TempState] = []
        self.amd: list[AmdState] = []
        self.nv_ids: list[list[int]] = []
        self.nv_slow: list[list[float | None]] = [[None, None, None] for _ in range(MAX_DEVS)]
        self.last_slow_dev = 0
        self.nv_paged = 0
        self.rapl = Rapl()
        self.last_scan = 0
        self.last_slow = 0
        self.fs = Fs()
        self.cpu_name = b""
        self.boot_time: int | None = None
        self.freq_fds: list[int] = []
        self.fd_cpuinfo = -1
        self.mhz_last: float | None = None
        self.last_medium = 0
        self.ct_fds: list[int] = []
        self.ct_last: list[int | None] = []
        self.ct_of_cpu = [-1] * MAX_CORES
        self.ct_ids = [0] * MAX_CORES
        self.ct_scanned = False
        self.shared = Shared()
        # every hwmon reading: the sensors panel (on demand), t.board and fan.N
        self.hw = sensors.Hwmon()
        self.board_id: int | None = None
        self.fan_ids: list[int] = []
        self.fan_items: list[int] = []
        self.batt_id: int | None = None
        self.core_ids: list[int] = []
        self._bufsize = 256 * 1024
        self._register_fixed()
        self._read_cpu_name()
        self._open_freq()
        self.nv = Nvml.load()
        if self.nv is not None:
            self.nv.read(0, True)
            self.nv_paged = Nvml.page_out_init_memory()
            names = ("u", "mu", "mem", "memt", "pw", "pl", "t", "sm", "mclk", "thr", "fan", "ps")
            scales = (1, 1, 1, 1, 10, 1, 1, 1, 1, 1, 1, 1)
            for i in range(self.nv.n):
                self.nv_ids.append([reg.add(f"g{i}.{n}", s) for n, s in zip(names, scales)])
        self.rapl.init()
        if self.rapl.mode != "none":
            self.i_pkg = reg.add("p.pkg", 10)
            self.i_core = reg.add("p.core", 10)
        self._rescan()
        self.last_scan = util.mono_ns()

    def close(self) -> None:
        self.rapl.close()
        self.hw.close()
        fds = [self.fd_stat, self.fd_load, self.fd_mem, self.fd_vm, self.fd_disk, self.fd_net, self.fd_arc,
               self.fd_cpuinfo, *self.fd_psi, *self.zram, *self.freq_fds, *self.ct_fds]
        fds += [t.fd for t in self.temps]
        for a in self.amd:
            fds += [a.busy, a.vram, a.gtt, a.power, a.metrics, a.temp]
        for fd in fds:
            _close(fd)
        self.fd_stat = self.fd_load = self.fd_mem = self.fd_vm = self.fd_disk = self.fd_net = self.fd_arc = -1
        self.fd_cpuinfo = -1
        self.fd_psi = [-1, -1, -1]
        self.zram = []
        self.freq_fds = []
        self.ct_fds = []
        self.temps = []
        self.amd = []

    def _register_fixed(self) -> None:
        a = self.reg.add
        self.i_cpu = a("cpu", 10)
        self.i_usr = a("cpu.usr", 1)
        self.i_sys = a("cpu.sys", 1)
        self.i_iow = a("cpu.iow", 1)
        self.i_nice = a("cpu.nice", 1)
        self.i_load = [a("load1", 100), a("load5", 100), a("load15", 100)]
        self.i_run = a("procs.run", 1)
        self.i_blk = a("procs.blk", 1)
        self.i_forks = a("forks", 1)
        self.i_psi = [a(n, 1) for n in ("psi.cpu", "psi.cpu.f", "psi.mem", "psi.mem.f", "psi.io", "psi.io.f")]
        self.i_mtotal = a("mem.total", 1)
        self.i_mavail = a("mem.avail", 1)
        self.i_mused = a("mem.used", 1)
        self.i_mcache = a("mem.cache", 1)
        self.i_mfree = a("mem.free", 1)
        self.i_mwired = a("mem.wired", 1)
        self.i_mapp = a("mem.app", 1)
        self.i_swused = a("swap.used", 1)
        self.i_swtotal = a("swap.total", 1)
        self.i_swin = a("swap.in", 1)
        self.i_swout = a("swap.out", 1)
        self.i_majflt = a("majflt", 1)
        self.i_procs = a("procs", 1)
        self.i_ag = [a("ag.claude", 1), a("ag.codex", 1), a("ag.node", 1)]
        if self.fd_arc >= 0:
            self.i_arc = a("arc.size", 1)
            self.i_archit = a("arc.hit", 1)

    def _open_freq(self) -> None:
        for i in range(MAX_CORES):
            fd = _open(f"/sys/devices/system/cpu/cpu{i}/cpufreq/scaling_cur_freq")
            if fd < 0:
                break
            self.freq_fds.append(fd)
        if not self.freq_fds:
            self.fd_cpuinfo = _open("/proc/cpuinfo")
            if self.fd_cpuinfo < 0:
                return
        self.i_mhz = self.reg.add("cpu.mhz", 1)

    def _read_mhz(self) -> float | None:
        if self.freq_fds:
            tot = 0.0
            n = 0
            for fd in self.freq_fds:
                v = read_num(fd)
                if v is None:
                    continue
                tot += float(v)
                n += 1
            return tot / n / 1000 if n > 0 else None
        text = self._read_fd(self.fd_cpuinfo)
        return None if text is None else P.parse_cpuinfo_mhz(text)

    def _scan_core_temps(self, hw: bytes) -> None:
        pkg = 0
        try:
            target = os.readlink(b"/sys/class/hwmon/" + hw + b"/device")[:128]
            base = target[target.rfind(b"/") + 1:]
            dot = base.rfind(b".")
            if dot >= 0:
                v = P.parse_u64(base[dot + 1:])
                pkg = v if v is not None and v <= 0xFFFFFFFF else 0
        except OSError:
            pass
        hws = _s(hw)
        k = 1
        while k < 256:
            label = read_small(f"/sys/class/hwmon/{hws}/temp{k}_label", 32)
            if label is None:
                if k > 2:
                    break
                k += 1
                continue
            core = P.core_label(label)
            if core is None:
                k += 1
                continue
            if len(self.ct_fds) == MAX_CORETEMPS:
                return
            fd = _open(f"/sys/class/hwmon/{hws}/temp{k}_input")
            if fd < 0:
                k += 1
                continue
            slot = len(self.ct_fds)
            self.ct_fds.append(fd)
            self.ct_last.append(None)
            for cpu in range(MAX_CORES):
                topo = P.read_cpu_topo("/sys/devices/system/cpu", cpu)
                if topo is None:
                    break
                if topo[0] != core or topo[1] != pkg:
                    continue
                self.ct_of_cpu[cpu] = slot
                self.ct_ids[cpu] = self.reg.add(f"t.c.{cpu}", 1)
            k += 1

    def _read_cpu_name(self) -> None:
        fd = _open("/proc/stat")
        if fd >= 0:
            text = self._read_fd(fd)
            os.close(fd)
            if text is not None:
                self.boot_time = P.parse_btime(text)
        fd = _open("/proc/cpuinfo")
        if fd < 0:
            return
        try:
            text = os.pread(fd, 16384, 0)
        except OSError:
            return
        finally:
            os.close(fd)
        for line in text.split(b"\n"):
            if not line.startswith(b"model name"):
                continue
            colon = line.find(b":")
            if colon < 0:
                continue
            self.cpu_name = _name(clean_cpu_name(line[colon + 1:].strip(b" ")))
            return
        self.cpu_name = b"CPU"

    # ------------------------------------------------------------ discovery

    def _rescan(self) -> None:
        self._scan_disks()
        self._scan_nets()
        self._scan_temps()
        self.ct_scanned = True
        self._scan_zram()
        self._scan_amd()
        self._scan_sensors()

    def _scan_sensors(self) -> None:
        """Board temperatures and chassis fans become series (t.board, fan.N);
        a battery gives batt.w. The rest of hwmon is read only for the panel."""
        hw = self.hw
        hw.scan()
        hw.scan_ns = util.mono_ns()
        self.fan_ids = []
        self.fan_items = []
        for i, it in enumerate(hw.items):
            if it.board and self.board_id is None:
                self.board_id = self.reg.add("t.board", 1)
            if it.kind == sensors.FAN and it.group == "fans" and len(self.fan_ids) < 16:
                self.fan_ids.append(self.reg.add(f"fan.{len(self.fan_ids)}", 1))
                self.fan_items.append(i)
        if self.batt_id is None and sensors.linux_battery() is not None:
            self.batt_id = self.reg.add("batt.w", 10)

    def _sval(self, s: Sample, i: int) -> float | None:
        """A sample value in real units, or None."""
        if i >= self.reg.count():
            return None
        v = s.get(i)
        if v == MISSING:
            return None
        return v / self.reg.scales[i]

    def sensor_list(self, out: bytearray, s: Sample) -> None:
        """Sensor list for the sensors panel (docs/PROTOCOL.md, `N`)."""
        self.hw.refresh_all(util.mono_ns())
        self.hw.write(out)
        sv = self._sval
        wr = sensors.write_row
        if self.rapl.mode != "none":
            wr(out, "cpu", "CPU package", "W", sv(s, self.i_pkg), None)
            wr(out, "cpu", "CPU cores", "W", sv(s, self.i_core), None)
        if self.nv is not None:
            for i in range(self.nv.n):
                ids = self.nv_ids[i]
                name = self.nv.names[i] if i < len(self.nv.names) else ""
                wr(out, "gpu", f"{name} temperature", "C", sv(s, ids[6]), None)
                wr(out, "gpu", f"{name} fan", "%", sv(s, ids[10]), 100)
                wr(out, "gpu", f"{name} power", "W", sv(s, ids[4]), sv(s, ids[5]))
        for a in self.amd:
            if a.apu:
                wr(out, "power", "APU package", "W", sv(s, a.ids[5]), None)
                wr(out, "power", "APU CPU", "W", sv(s, a.ids[6]), None)
                wr(out, "power", "APU SoC", "W", sv(s, a.ids[7]), None)
                wr(out, "power", "APU GFX", "W", sv(s, a.ids[8]), None)
        b = sensors.linux_battery()
        if b is not None:
            b.write(out)

    def _scan_disks(self) -> None:
        names = _listdir("/sys/block")
        for d in self.disks:
            d.seen = False
        skip = (b"loop", b"ram", b"zram", b"dm-", b"md", b"sr", b"fd", b"nbd")
        for name in names:
            if name.startswith(skip) or len(name) > NAME_MAX:
                continue
            if not _exists(b"/sys/block/" + name + b"/device"):
                continue
            dk = next((x for x in self.disks if x.name == name), None)
            if dk is None:
                if len(self.disks) == MAX_ITEMS:
                    continue
                dk = DiskState(_name(name))
                n = _s(name)
                dk.r = self.reg.add(f"d.{n}.r", 1)
                dk.w = self.reg.add(f"d.{n}.w", 1)
                dk.u = self.reg.add(f"d.{n}.u", 1)
                self.disks.append(dk)
            dk.seen = True

    def _scan_nets(self) -> None:
        names = _listdir("/sys/class/net")
        for n in self.nets:
            n.seen = False
        for name in names:
            if len(name) > NAME_MAX:
                continue
            base = b"/sys/class/net/" + name
            if name.startswith(b"tailscale"):
                kind = "tailscale"
            elif name.startswith(b"wg"):
                kind = "vpn"
            elif _exists(base + b"/device"):
                kind = "wifi" if _exists(base + b"/wireless") or _exists(base + b"/phy80211") else "ether"
            else:
                continue
            ns = next((x for x in self.nets if x.name == name), None)
            if ns is None:
                if len(self.nets) == MAX_ITEMS:
                    continue
                ns = NetState(_name(name), kind)
                s = _s(name)
                ns.rx = self.reg.add(f"n.{s}.rx", 1)
                ns.tx = self.reg.add(f"n.{s}.tx", 1)
                ns.rxt = self.reg.add(f"n.{s}.rxtot", 1)
                ns.txt = self.reg.add(f"n.{s}.txtot", 1)
                self.nets.append(ns)
            ns.seen = True

    def _add_temp(self, name: bytes, path: str | bytes) -> None:
        if len(name) > NAME_MAX:
            return
        if any(t.name == name for t in self.temps):
            return
        if len(self.temps) == MAX_ITEMS:
            return
        fd = _open(path)
        if fd < 0:
            return
        self.temps.append(TempState(name, fd, self.reg.add(f"t.{_s(name)}", 1)))

    def _scan_temps(self) -> None:
        nvme_n = 0
        for hw in _listdir("/sys/class/hwmon"):
            base = b"/sys/class/hwmon/" + hw
            name = read_small(base + b"/name")
            if name is None:
                continue
            inp = base + b"/temp1_input"
            if name in (b"k10temp", b"zenpower"):
                self._add_temp(b"cpu", inp)
            elif name == b"coretemp":
                self._add_temp(b"cpu", inp)
                if not self.ct_scanned:
                    self._scan_core_temps(hw)
            elif name == b"nvme":
                dev_name = b""
                try:
                    target = os.readlink(base + b"/device")[:256]
                    dev_name = target[target.rfind(b"/") + 1:]
                except OSError:
                    pass
                key = dev_name if dev_name.startswith(b"nvme") else b"nvme%d" % nvme_n
                nvme_n += 1
                self._add_temp(key, inp)
            elif name == b"drivetemp":
                ents = _listdir(base + b"/device/block")
                if not ents:
                    continue
                if len(ents[0]) > 48:
                    continue
                self._add_temp(ents[0], inp)

    def _scan_zram(self) -> None:
        if self.zram:
            return
        for name in _listdir("/sys/block"):
            if not name.startswith(b"zram") or len(self.zram) == 8:
                continue
            fd = _open(b"/sys/block/" + name + b"/mm_stat")
            if fd >= 0:
                self.zram.append(fd)
        if self.zram:
            self.i_zorig = self.reg.add("zram.orig", 1)
            self.i_zmem = self.reg.add("zram.mem", 1)

    def _scan_amd(self) -> None:
        if self.amd:
            return
        for card in _listdir("/sys/class/drm"):
            if not card.startswith(b"card") or b"-" in card:
                continue
            if len(self.amd) == 4:
                break
            dev = b"/sys/class/drm/" + card + b"/device"
            vendor = read_small(dev + b"/vendor")
            if vendor != b"0x1002":
                continue
            a = AmdState()
            a.dev = dev
            a.busy = _open(dev + b"/gpu_busy_percent")
            a.vram = _open(dev + b"/mem_info_vram_used")
            a.gtt = _open(dev + b"/mem_info_gtt_used")
            a.metrics = _open(dev + b"/gpu_metrics")
            s = read_small(dev + b"/mem_info_vram_total")
            if s is not None:
                a.vram_total = P.parse_u64(s) or 0
            s = read_small(dev + b"/mem_info_gtt_total")
            if s is not None:
                a.gtt_total = P.parse_u64(s) or 0
            a.apu = a.vram_total <= 2 << 30
            hdir = dev + b"/hwmon"
            hs = _listdir(hdir)
            if hs:
                h = hdir + b"/" + hs[0]
                a.power = _open(h + b"/power1_average")
                if a.power < 0:
                    a.power = _open(h + b"/power1_input")
                a.temp = _open(h + b"/temp1_input")
            i = len(self.amd)
            for k, n in enumerate(("u", "vram", "vramt", "gtt", "gttt", "pw", "", "", "", "t")):
                if n:
                    a.ids[k] = self.reg.add(f"a{i}.{n}", 10 if k == 5 else 1)
            if a.apu:
                a.ids[5] = self.reg.add("p.apu", 10)
                a.ids[6] = self.reg.add("p.apu.cpu", 10)
                a.ids[7] = self.reg.add("p.apu.soc", 10)
                a.ids[8] = self.reg.add("p.apu.gfx", 10)
            self.amd.append(a)

    # ------------------------------------------------------------ sampling

    def _read_fd(self, fd: int) -> bytes | None:
        if fd < 0:
            return None
        while True:
            try:
                text = os.pread(fd, self._bufsize, 0)
            except OSError:
                return None
            if len(text) < self._bufsize or self._bufsize >= 64 << 20:
                return text
            self._bufsize *= 2

    def sample(self, s: Sample) -> None:
        now_ns = util.mono_ns()
        prof = self.prof_ns
        tc = time.thread_time_ns
        pt = tc()
        if now_ns - self.last_scan >= RESCAN_NS:
            try:
                self._rescan()
            except OSError:
                pass
            self.last_scan = now_ns
        dt = (now_ns - self.prev_ns) / 1e9 if self.prev_ns != 0 else 0.0
        sh = self.shared
        sh.dt_s = dt
        sh.busy_us = 0.0
        setf = s.set_f
        sset = s.set

        text = self._read_fd(self.fd_stat)
        if text is not None:
            cur: list[list[int]] = []
            st = P.parse_stat(text, cur)
            if st.ncores != self.ncores:
                for i in range(len(self.core_ids), st.ncores):
                    self.core_ids.append(self.reg.add(f"c.{i}", 1))
            if self.total_prev is not None:
                sp = P.cpu_split(self.total_prev, st.total)
                if sp is not None:
                    p = self.total_prev
                    setf(self.i_cpu, 10, sp.busy)
                    setf(self.i_usr, 1, sp.usr)
                    setf(self.i_sys, 1, sp.sys)
                    setf(self.i_iow, 1, sp.iow)
                    setf(self.i_nice, 1, sp.nice)
                    bt = 0.0
                    for k in (0, 1, 2, 5, 6, 7):
                        bt += float(max(st.total[k] - p[k], 0))
                    sh.busy_us = bt * (1e6 / USER_HZ)
            if st.ncores == self.ncores:
                busy = P.cpu_busy
                ids = self.core_ids
                for i, (pv, cv) in enumerate(zip(self.cores_prev, cur)):
                    b = busy(pv, cv)
                    if b is not None:
                        setf(ids[i], 1, b)
            self.total_prev = st.total
            self.ncores = st.ncores
            self.cores_prev = cur
            sset(self.i_run, to_i64(st.procs_running))
            sset(self.i_blk, to_i64(st.procs_blocked))
            if self.forks_prev is not None and dt > 0:
                setf(self.i_forks, 1, sig(float(max(st.forks - self.forks_prev, 0)) / dt, 2))
            self.forks_prev = st.forks
        text = self._read_fd(self.fd_load)
        if text is not None:
            lv = P.parse_load(text)
            if lv is not None:
                for k in range(3):
                    setf(self.i_load[k], 100, lv[k])
        t = tc(); prof[5] += t - pt; pt = t  # noqa: E702

        for k in range(3):
            text = self._read_fd(self.fd_psi[k])
            if text is None:
                continue
            pr = P.parse_pressure(text)
            cv2 = (pr.some_us, pr.full_us)
            pp = self.psi_prev[k]
            for j in range(2):
                v = cv2[j]
                pvv = pp[j]
                if v is not None and pvv is not None and dt > 0:
                    setf(self.i_psi[k * 2 + j], 1, min(100.0, float(max(v - pvv, 0)) / (dt * 1e4)))
                pp[j] = v
        t = tc(); prof[6] += t - pt; pt = t  # noqa: E702

        meminfo = None
        text = self._read_fd(self.fd_mem)
        if text is not None:
            m = P.parse_meminfo(text)
            meminfo = m

            def mib(kb: int) -> int:
                return min(kb + 512, (1 << 64) - 1) // 1024

            sset(self.i_mtotal, mib(m.total))
            sset(self.i_mavail, mib(m.available))
            sset(self.i_mused, mib(max(m.total - m.available, 0)))
            sset(self.i_mcache, mib(min(m.buffers + m.cached + m.sreclaimable, (1 << 64) - 1)))
            sset(self.i_swtotal, mib(m.swap_total))
            sset(self.i_swused, mib(max(m.swap_total - m.swap_free, 0)))
            sset(self.i_mfree, mib(m.free))
            sset(self.i_mwired, mib(m.wired()))
        text = self._read_fd(self.fd_vm)
        if text is not None:
            vm = P.parse_vmstat(text)
            pvm = self.vm_prev
            if pvm is not None and dt > 0:
                setf(self.i_swin, 1, sig(float(max(vm.pswpin - pvm.pswpin, 0)) / dt, 2))
                setf(self.i_swout, 1, sig(float(max(vm.pswpout - pvm.pswpout, 0)) / dt, 2))
                setf(self.i_majflt, 1, sig(float(max(vm.pgmajfault - pvm.pgmajfault, 0)) / dt, 2))
            self.vm_prev = vm
        zram_kb = 0
        if self.zram:
            orig = used = 0
            for fd in self.zram:
                tx = self._read_fd(fd)
                if tx is None:
                    continue
                mm = P.parse_mm_stat(tx)
                if mm is None:
                    continue
                orig = P.sat_add(orig, mm[0])
                used = P.sat_add(used, mm[2])
            sset(self.i_zorig, orig >> 20)
            sset(self.i_zmem, used >> 20)
            zram_kb = used >> 10
        if meminfo is not None:
            m = meminfo
            x = max(max(max(m.total - m.available, 0) - m.wired(), 0) - zram_kb, 0)
            sset(self.i_mapp, min(x + 512, (1 << 64) - 1) // 1024)
        if self.fd_arc >= 0:
            text = self._read_fd(self.fd_arc)
            if text is not None:
                arc = P.parse_arcstats(text)
                sset(self.i_arc, arc.size >> 20)
                pa = self.arc_prev
                if pa is not None:
                    h = max(arc.hits - pa.hits, 0)
                    mi = max(arc.misses - pa.misses, 0)
                    if h + mi > 0:
                        setf(self.i_archit, 1, 100 * float(h) / float(min(h + mi, (1 << 64) - 1)))
                self.arc_prev = arc
        t = tc(); prof[7] += t - pt; pt = t  # noqa: E702

        text = self._read_fd(self.fd_disk)
        if text is not None:
            dmap = {d.name: d for d in self.disks}
            for name, rd, wr, io in P.diskstats(text):
                ds = dmap.get(name)
                if ds is None or not ds.seen:
                    continue
                p3 = ds.prev
                if p3 is not None and dt > 0:
                    setf(ds.r, 1, sig(float(max(rd - p3[0], 0)) * 0.5 / dt, 2))
                    setf(ds.w, 1, sig(float(max(wr - p3[1], 0)) * 0.5 / dt, 2))
                    setf(ds.u, 1, min(100.0, float(max(io - p3[2], 0)) / 10 / dt))
                ds.prev = (rd, wr, io)
        text = self._read_fd(self.fd_net)
        if text is not None:
            nmap = {n.name: n for n in self.nets}
            for name, nrx, ntx in P.netdev(text):
                ns = nmap.get(name)
                if ns is None or not ns.seen:
                    continue
                p2 = ns.prev
                if p2 is not None and dt > 0 and nrx >= p2[0] and ntx >= p2[1]:
                    setf(ns.rx, 1, sig(float(nrx - p2[0]) / 1024 / dt, 2))
                    setf(ns.tx, 1, sig(float(ntx - p2[1]) / 1024 / dt, 2))
                ns.prev = (nrx, ntx)
                sset(ns.rxt, nrx >> 20)
                sset(ns.txt, ntx >> 20)
        t = tc(); prof[8] += t - pt; pt = t  # noqa: E702

        slow_tick = now_ns - self.last_slow_dev >= 10_000_000_000
        for ts in self.temps:
            if slow_tick or ts.last is None or ts.is_cpu:
                tv = read_signed(ts.fd)
                if tv is not None:
                    ts.last = min(tv + 500, I64_MAX) // 1000
            if ts.last is not None:
                sset(ts.id, ts.last)
        if now_ns - self.last_medium >= MEDIUM_NS:
            self.last_medium = now_ns
            for k, fd in enumerate(self.ct_fds):
                tv = read_signed(fd)
                self.ct_last[k] = None if tv is None else min(tv + 500, I64_MAX) // 1000
            if self.freq_fds or self.fd_cpuinfo >= 0:
                self.mhz_last = self._read_mhz()
        if self.ct_fds:
            for cpu in range(min(self.ncores, MAX_CORES)):
                slot = self.ct_of_cpu[cpu]
                if slot < 0:
                    continue
                cl = self.ct_last[slot]
                if cl is not None:
                    sset(self.ct_ids[cpu], cl)
        if self.mhz_last is not None:
            setf(self.i_mhz, 1, self.mhz_last)
        if slow_tick:
            self.hw.refresh_stored()
        if self.board_id is not None:
            bm = self.hw.board_max()
            if bm is not None:
                sset(self.board_id, int(util.round_half_away(bm)))
        for k, fid in enumerate(self.fan_ids):
            fv = self.hw.value_at(self.fan_items[k])
            if fv is not None:
                sset(fid, int(util.round_half_away(fv)))
        if self.batt_id is not None:
            batt = sensors.linux_battery()
            if batt is not None and batt.watts is not None:
                setf(self.batt_id, 10, batt.watts)
        t = tc(); prof[0] += t - pt; pt = t  # noqa: E702

        if self.rapl.mode != "none":
            w = self.rapl.watts(now_ns)
            if w[0] is not None:
                setf(self.i_pkg, 10, w[0])
            if w[1] is not None:
                setf(self.i_core, 10, w[1])
            sh.pkg_w = w[0]
        t = tc(); prof[1] += t - pt; pt = t  # noqa: E702

        nv = self.nv
        if nv is not None:
            for i in range(nv.n):
                g = nv.read(i, slow_tick)
                ids = self.nv_ids[i]
                sl = self.nv_slow[i]
                if slow_tick:
                    sl[0] = g.limit_w
                    sl[1] = None if g.fan is None else float(g.fan)
                    sl[2] = None if g.pstate is None else float(g.pstate)
                else:
                    g.limit_w = sl[0]
                    if sl[1] is not None:
                        g.fan = int(sl[1])
                    if sl[2] is not None:
                        g.pstate = int(sl[2])
                if g.util is not None:
                    sset(ids[0], g.util)
                if g.mem_util is not None:
                    sset(ids[1], g.mem_util)
                if g.mem_used is not None:
                    sset(ids[2], g.mem_used >> 20)
                if g.mem_total is not None:
                    sset(ids[3], g.mem_total >> 20)
                if g.power_w is not None:
                    setf(ids[4], 10, g.power_w)
                sh.gpu_w[i] = g.power_w
                if g.limit_w is not None:
                    setf(ids[5], 1, g.limit_w)
                if g.temp is not None:
                    sset(ids[6], g.temp)
                if g.sm_mhz is not None:
                    sset(ids[7], g.sm_mhz)
                if g.mem_mhz is not None:
                    sset(ids[8], g.mem_mhz)
                if g.reasons is not None:
                    sset(ids[9], g.reasons & 0x7FFFFFFF)
                if g.fan is not None:
                    sset(ids[10], g.fan)
                if g.pstate is not None:
                    sset(ids[11], g.pstate)
        t = tc(); prof[2] += t - pt; pt = t  # noqa: E702

        for a in self.amd:
            v = read_num(a.busy)
            if v is not None:
                sset(a.ids[0], to_i64(v))
            v = read_num(a.vram)
            if v is not None:
                sset(a.ids[1], v >> 20)
            sset(a.ids[2], a.vram_total >> 20)
            v = read_num(a.gtt)
            if v is not None:
                sset(a.ids[3], v >> 20)
            sset(a.ids[4], a.gtt_total >> 20)
            sv = read_signed(a.temp)
            if sv is not None:
                sset(a.ids[9], min(sv + 500, I64_MAX) // 1000)
            pw: float | None = None
            v = read_num(a.power)
            if v is not None:
                pw = float(v) / 1e6
            if a.apu and a.metrics >= 0:
                mb = _pread(a.metrics, 512) or b""
                spl = P.parse_gpu_metrics_v2(mb)
                if spl is not None:
                    if spl.socket is not None:
                        pw = spl.socket
                    setf(a.ids[6], 10, spl.cpu)
                    if spl.gfx is not None:
                        setf(a.ids[8], 10, spl.gfx)
                        setf(a.ids[7], 10, max(0.0, spl.soc - spl.gfx))
                    else:
                        setf(a.ids[7], 10, spl.soc)
            if pw is not None:
                setf(a.ids[5], 10, pw)
        t = tc(); prof[3] += t - pt; pt = t  # noqa: E702

        if slow_tick:
            self.last_slow_dev = now_ns
        self.fs.sample(self.reg, s, now_ns)
        if now_ns - self.last_slow >= SLOW_NS:
            self.last_slow = now_ns
            self._scan_procs(s)
        t = tc(); prof[4] += t - pt  # noqa: E702
        self.prev_ns = now_ns

    def _scan_procs(self, s: Sample) -> None:
        try:
            ents = os.listdir(b"/proc")
        except OSError:
            return
        total = 0
        ag = [0, 0, 0]
        for name in ents:
            if not name or not 48 <= name[0] <= 57:
                continue
            total += 1
            comm = read_small(b"/proc/" + name + b"/comm", 32)
            if comm is None:
                continue
            k = agent_kind(comm.decode("utf-8", "surrogateescape"))
            if k is not None:
                ag[k] += 1
        s.set(self.i_procs, total)
        for k in range(3):
            s.set(self.i_ag[k], ag[k])

    def info(self, out: bytearray) -> None:
        out += b"os=linux\n"
        self.fs.info(out)
        out += b"cpu=" + self.cpu_name + b"\ncores=%d\n" % self.ncores
        if self.boot_time is not None:
            out += b"boot=%d\n" % self.boot_time
        if self.nv is not None:
            for i, nm in enumerate(self.nv.names):
                out += f"gpu.g{i}={nm}\n".encode("utf-8", "surrogateescape")
        for i, a in enumerate(self.amd):
            out += f"gpu.a{i}={'Radeon (integrated)' if a.apu else 'Radeon'}\n".encode()
        for n in self.nets:
            out += b"if." + n.name + b"=" + n.kind.encode() + b"\n"
            ad = util.ipv4_of(_s(n.name))
            if ad is not None:
                out += b"addr." + n.name + b"=" + ad.encode() + b"\n"
        if self.rapl.problem and self.rapl.mode == "none":
            out += f"note.rapl={self.rapl.problem}\n".encode()
        if self.rapl.mode == "helper":
            out += b"rapl=helper-legacy\n" if self.rapl.legacy else b"rapl=helper\n"
        if self.rapl.mode == "direct":
            out += b"rapl=direct\n"
        for k, idx in enumerate(self.fan_items):
            it = self.hw.items[idx]
            out += f"fan.{k}={it.label}\n".encode("utf-8", "surrogateescape")
            if it.max is not None:
                out += f"fan.{k}.max={util.zfmt(it.max, 0)}\n".encode()
        out += b"sensors=1\n"
        if self.nv_paged > 0:
            out += b"nvml_paged_kib=%d\n" % (self.nv_paged // 1024)

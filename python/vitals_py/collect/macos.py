"""macOS sampler (Apple Silicon and Intel), no sudo, no subprocesses (collect_macos.zig).

CPU ticks per core with E/P cluster averages; host_statistics64 memory;
NET_RT_IFLIST2 network counters; IOBlockStorageDriver disk statistics;
IOReport energy and GPU residency (every ~4 s); SMC PSTR/PDBR; battery
telemetry; IOHID temperatures (every 10 s); thermal pressure; process counts.
"""
from __future__ import annotations

import ctypes as C
import struct
import time
from typing import Any
from ctypes import POINTER, byref, c_double, c_int, c_size_t, c_uint, c_uint64

from .. import util
from ..codec import MISSING
from ..sensors import Battery, smc_group, write_row
from ..series import Registry, Sample
from ..util import zfmt
from . import darwin as d
from .common import agent_kind, sig
from .fs import Fs

MAX_CORES = 64
MAX_NETS = 8
MAX_DISKS = 4
MAX_TEMPS = 16
IOR_EVERY_NS = 3_900_000_000

PROF_NAMES = ["scan", "cpu", "mem", "net", "disk", "ioreport", "battery", "temps", "thermal", "procs"]
CPU, GPU, SSD, BATT = 0, 1, 2, 3
MAX_FANS = 4


def smc_plausible(kind: str, v: float) -> bool:
    """A reading worth listing: absent temperature sensors read 0 or a few
    degrees, rails at 0 are off or unused, and round values of 100 W or
    more, huge voltages or currents are limits or flags."""
    if kind == "T":
        return 10 < v < 150
    if kind == "P":
        return v != 0 and abs(v) < 400 and not (abs(v) >= 100 and v == util.round_half_away(v))
    if kind == "V":
        return v != 0 and abs(v) <= 60
    return v != 0 and abs(v) <= 40


def classify_temp(name: str) -> int | None:
    if name.startswith("PMU tdie") or "ACC MTR Temp" in name:
        return CPU
    if name.startswith("GPU MTR Temp"):
        return GPU
    if name.startswith("PMU TP") and len(name) > 6 and name[-1] == "g":
        return GPU
    if name.startswith("NAND"):
        return SSD
    if name == "gas gauge battery":
        return BATT
    return None


def want_channel(name: str) -> bool:
    if "DTL" in name:
        return False
    return name in ("CPU Energy", "GPU Energy", "GPUPH", "GPU0") or name.startswith("ANE") or name.startswith("DRAM")


def energy_j(v: float, unit: str) -> float:
    if unit == "uJ":
        return v / 1e6
    if unit == "nJ":
        return v / 1e9
    return v / 1e3


def _cut(s: str, n: int = 32) -> str:
    return util.utf8_prefix(s.encode("utf-8", "surrogateescape"), n).decode("utf-8", "surrogateescape")


class Net:
    __slots__ = ("name", "kind", "index", "rx", "tx", "rxt", "txt", "prev", "seen")

    def __init__(self, name: str, kind: str, index: int) -> None:
        self.name = name
        self.kind = kind
        self.index = index
        self.rx = self.tx = self.rxt = self.txt = 0
        self.prev: tuple[int, int] | None = None
        self.seen = True


class Disk:
    __slots__ = ("obj", "name", "r", "w", "u", "prev")

    def __init__(self, obj: int, name: str) -> None:
        self.obj = obj
        self.name = name
        self.r = self.w = self.u = 0
        self.prev: tuple[int, int, int] | None = None


_RT_MIB = (C.c_int * 6)(4, 17, 0, 0, 6, 0)
_IFI = struct.Struct("<I")


class Mac:
    prof_names = PROF_NAMES

    def __init__(self, reg: Registry) -> None:
        self.reg = reg
        self.prof_ns = [0] * len(PROF_NAMES)
        self.host = d.mach_host_self()
        self.page = d.sysctl_int("hw.pagesize") or 16384
        self.mem_total = d.sysctl_int("hw.memsize") or 0
        self.ncores = min(d.sysctl_int("hw.ncpu", C.c_uint32) or 1, MAX_CORES)
        self.n_e = 0
        if (d.sysctl_int("hw.nperflevels", C.c_uint32) or 1) > 1:
            self.n_e = d.sysctl_int("hw.perflevel1.logicalcpu", C.c_uint32) or 0
        self.cpu_name = _cut(d.sysctl_str("machdep.cpu.brand_string") or "Mac")
        self.k = {n: d.cfstr(n) for n in ("Statistics", "Bytes (Read)", "Bytes (Write)", "Total Time (Read)",
                                            "Total Time (Write)", "BSD Name", "PowerTelemetryData", "SystemLoad",
                                            "CurrentCapacity", "MaxCapacity", "ExternalConnected", "IOReportChannels",
                                            "Product", "Protocol Characteristics", "Physical Interconnect",
                                            "PerformanceStatistics", "In use system memory", "Alloc system memory")}
        a = reg.add
        self.i_cpu = a("cpu", 10)
        self.i_usr = a("cpu.usr", 1)
        self.i_sys = a("cpu.sys", 1)
        self.i_nice = a("cpu.nice", 1)
        self.i_cpu_e = a("cpu.e", 1)
        self.i_cpu_p = a("cpu.p", 1)
        self.i_load = [a("load1", 100), a("load5", 100), a("load15", 100)]
        self.i_mtotal = a("mem.total", 1)
        self.i_mavail = a("mem.avail", 1)
        self.i_mused = a("mem.used", 1)
        self.i_mcache = a("mem.cache", 1)
        self.i_mapp = a("mem.app", 1)
        self.i_mwired = a("mem.wired", 1)
        self.i_mcomp = a("mem.comp", 1)
        self.i_mfree = a("mem.free", 1)
        self.i_swtotal = a("swap.total", 1)
        self.i_swused = a("swap.used", 1)
        self.i_swin = a("swap.in", 1)
        self.i_swout = a("swap.out", 1)
        self.i_majflt = a("majflt", 1)
        self.i_procs = a("procs", 1)
        self.i_ag = [a("ag.claude", 1), a("ag.codex", 1), a("ag.node", 1)]
        self.i_p_cpu = a("p.cpu", 10)
        self.i_p_gpu = a("p.gpu", 10)
        self.i_p_ane = a("p.ane", 10)
        self.i_p_dram = a("p.dram", 10)
        self.i_p_sys = a("p.sys", 10)
        self.i_p_disp = a("p.display", 10)
        self.i_gmem = a("m0.mem", 1)
        self.i_gmemt = a("m0.memt", 1)
        self.i_gpu_u = a("m0.u", 1)
        self.i_t = [a("t.cpu", 1), a("m0.t", 1), a("t.ssd", 1), a("t.batt", 1)]
        self.i_batt = a("batt", 1)
        self.i_ac = a("ac", 1)
        self.i_thermal = a("thermal", 1)
        self.core_ids = [reg.add(f"c.{i}", 1) for i in range(self.ncores)]
        self.power_ids = [self.i_p_cpu, self.i_p_gpu, self.i_p_ane, self.i_p_dram, self.i_gpu_u]
        self.power_last: list[float | None] = [None] * 5
        self.prev_ticks: list[int] = []
        self.prev_vm: tuple[int, int, int] | None = None
        self.prev_ns = 0
        self.nets: list[Net] = []
        self.disks: list[Disk] = []
        self._sc: Any = None
        self._sc_tried = False
        self.fs = Fs()
        self.rtbuf = C.create_string_buffer(64 * 1024)
        self.rtlen = c_size_t(0)
        self.last_scan = 0
        self.last_slow = 0
        self.last_procs = 0
        self.sys_from_smc = False
        self.temp_last: list[float | None] = [None] * 4
        self.dt_s = 0.0
        self.busy_us = 0.0
        # reused ctypes objects
        self._ncpu = C.c_uint(0)
        self._pinfo = POINTER(c_int)()
        self._pcnt = C.c_uint(0)
        self._vm = d.VmStats64()
        self._vmcnt = C.c_uint(0)
        self._xsw = d.XswUsage()
        self._xswlen = c_size_t(C.sizeof(d.XswUsage))
        self._la = (c_double * 3)()
        self._tstate = c_uint64(0)
        self.ior: d.IOReport | None = None
        self.ior_sub: int | None = None
        self.ior_chans: int | None = None
        self.ior_subbed: int | None = None
        self.ior_prev: int | None = None
        self.ior_prev_ns = 0
        self._init_ioreport()
        self.hid: d.Hid | None = None
        self.hid_client = self.hid_services = None
        self.temps: list[tuple[int, int]] = []
        self._init_temps()
        self.batt = d.IOServiceGetMatchingService(0, d.IOServiceMatching(b"AppleSmartBattery"))
        self.smc: d.Smc | None = None
        self.smc_sys: tuple[int, int] | None = None
        self.smc_disp: tuple[int, int] | None = None
        self.smc_disp_key = 0
        self._init_smc()
        for n in ("Voltage", "Amperage", "CycleCount", "DesignCycleCount9C", "AvgTimeToEmpty", "AvgTimeToFull",
                  "IsCharging", "FullyCharged", "BatteryData", "DesignCapacity", "AppleRawMaxCapacity",
                  "NominalChargeCapacity", "AdapterDetails", "Watts", "Temperature"):
            self.k[n] = d.cfstr(n)
        # fans (SMC F<n>Ac) and battery power, every 10 s
        self.batt_w_id: int | None = reg.add("batt.w", 10) if self.batt else None
        self.batt_w_last: float | None = None
        self.fan_info: list[tuple[int, int]] = []
        self.fan_ids: list[int] = []
        self.fan_max: list[float | None] = []
        self.fan_min: list[float | None] = []
        self.fan_last: list[float | None] = []
        self._init_fans()
        # sensors panel: every SMC temperature, power, voltage and current key
        self.smc_list: list[list[Any]] = []  # [key, info, group, what, value, rail]
        self.smc_enumerated = False
        self.smc_temps_ns = 0
        self.smc_tcur = 0
        self.smc_rcur = 0
        self._pidlist = d.PidList()
        self.agx = d.IOServiceGetMatchingService(0, d.IOServiceMatching(b"AGXAccelerator"))
        tok = c_int(0)
        self.thermal_token: int | None = tok.value if d.notify_register_check(b"com.apple.system.thermalpressurelevel", byref(tok)) == 0 else None
        self._scan()
        self.last_scan = util.mono_ns()

    def close(self) -> None:
        for dk in self.disks:
            d.IOObjectRelease(dk.obj)
        self.disks = []
        if self.batt:
            d.IOObjectRelease(self.batt)
        if self.agx:
            d.IOObjectRelease(self.agx)
        self.batt = self.agx = 0
        if self.smc is not None:
            self.smc.close()
            self.smc = None
        for p in (self.ior_prev, self.ior_sub, self.ior_chans, self.ior_subbed, self.hid_services, self.hid_client):
            if p:
                d.CFRelease(p)
        self.ior_prev = self.ior_sub = self.ior_chans = self.ior_subbed = self.hid_services = self.hid_client = None
        self.ior = None
        if self.thermal_token is not None:
            d.notify_cancel(self.thermal_token)
            self.thermal_token = None
        for k in self.k.values():
            d.CFRelease(k)
        self.k = {}
        # mach_host_self() returned a send right
        if self.host:
            d.mach_port_deallocate(d.mach_task_self_.value, self.host)
            self.host = 0

    # ------------------------------------------------------------ setup

    def _init_ioreport(self) -> None:
        try:
            r = d.IOReport()
        except OSError:
            return
        chans = None
        for g0s, g1s in (("Energy Model", None), ("GPU Stats", "GPU Performance States")):
            g0 = d.cfstr(g0s)
            g1 = d.cfstr(g1s) if g1s else None
            ch = r.copyChannelsInGroup(g0, g1, 0, 0, 0)
            d.CFRelease(g0)
            if g1:
                d.CFRelease(g1)
            if not ch:
                continue
            if chans is None:
                chans = d.CFDictionaryCreateMutableCopy(None, d.CFDictionaryGetCount(ch), ch)
            else:
                r.mergeChannels(chans, ch, None)
            d.CFRelease(ch)
        if not chans:
            return
        ch = d.CFDictionaryCreateMutableCopy(None, 0, chans)
        ok = False
        try:
            if not ch:
                return
            arr = d.CFDictionaryGetValue(chans, self.k["IOReportChannels"])
            if arr:
                keep = d.CFArrayCreateMutable(None, 0, C.addressof(d.kCFTypeArrayCallBacks))
                if not keep:
                    return
                for i in range(d.CFArrayGetCount(arr)):
                    it = d.CFArrayGetValueAtIndex(arr, i)
                    if it and want_channel(d.cf_to_str(r.channelGetChannelName(it), 64)):
                        d.CFArrayAppendValue(keep, it)
                d.CFDictionarySetValue(ch, self.k["IOReportChannels"], keep)
                d.CFRelease(keep)
            subbed = C.c_void_p(None)
            sub = r.createSubscription(None, ch, byref(subbed), 0, None)
            if not sub:
                if subbed.value:
                    d.CFRelease(subbed.value)
                return
            ok = True
            self.ior = r
            self.ior_sub = sub
            self.ior_chans = ch
            self.ior_subbed = subbed.value
        finally:
            d.CFRelease(chans)
            if not ok and ch:
                d.CFRelease(ch)

    def _init_temps(self) -> None:
        try:
            h = d.Hid()
        except OSError:
            return
        cl = h.clientCreate(None)
        if not cl:
            return
        match = d.CFDictionaryCreateMutable(None, 0, C.addressof(d.kCFTypeDictionaryKeyCallBacks), C.addressof(d.kCFTypeDictionaryValueCallBacks))
        if not match:
            d.CFRelease(cl)
            return
        page = C.c_int32(0xFF00)
        usage = C.c_int32(5)
        np_ = d.CFNumberCreate(None, d.kCFNumberSInt32Type, byref(page))
        nu = d.CFNumberCreate(None, d.kCFNumberSInt32Type, byref(usage))
        kp = d.cfstr("PrimaryUsagePage")
        ku = d.cfstr("PrimaryUsage")
        d.CFDictionarySetValue(match, kp, np_)
        d.CFDictionarySetValue(match, ku, nu)
        h.setMatching(cl, match)
        for x in (np_, nu, kp, ku, match):
            d.CFRelease(x)
        svcs = h.copyServices(cl)
        if not svcs:
            d.CFRelease(cl)
            return
        self.hid = h
        self.hid_client = cl
        self.hid_services = svcs
        per = [0, 0, 0, 0]
        for i in range(d.CFArrayGetCount(svcs)):
            s = d.CFArrayGetValueAtIndex(svcs, i)
            if not s:
                continue
            p = h.serviceCopyProperty(s, self.k["Product"])
            if not p:
                continue
            name = d.cf_to_str(p, 96)
            d.CFRelease(p)
            kind = classify_temp(name)
            if kind is None:
                continue
            cap = 6 if kind == CPU else 4 if kind == GPU else 1
            if per[kind] >= cap or len(self.temps) == MAX_TEMPS:
                continue
            per[kind] += 1
            self.temps.append((s, kind))

    def _init_smc(self) -> None:
        sm = d.Smc.open()
        if sm is None:
            return
        self.smc_sys = sm.key_info(d.fourcc("PSTR"))
        for k in ("PDBR", "PBwo"):
            inf = sm.key_info(d.fourcc(k))
            if inf is not None:
                self.smc_disp_key = d.fourcc(k)
                self.smc_disp = inf
                break
        # kept open even without power keys: fans and the sensors panel use it
        self.smc = sm

    def _init_fans(self) -> None:
        """Fans from the SMC: F<n>Ac (actual rpm), F<n>Mn / F<n>Mx (limits)."""
        sm = self.smc
        if sm is None:
            return
        n = 0
        inf = sm.key_info(d.fourcc("FNum"))
        if inf is not None:
            v = sm.read_value(d.fourcc("FNum"), inf)
            n = 0 if v is None else util.clamp_usize(v, MAX_FANS)
        for i in range(min(n, MAX_FANS)):
            key = d.fourcc(f"F{i}Ac")
            inf = sm.key_info(key)
            if inf is None or not d.numeric_type(inf):
                continue
            k = len(self.fan_ids)
            self.fan_info.append(inf)
            self.fan_ids.append(self.reg.add(f"fan.{k}", 1))
            lim: list[float | None] = []
            for ch in "xn":
                lk = d.fourcc(f"F{i}M{ch}")
                li = sm.key_info(lk)
                lim.append(None if li is None else sm.read_value(lk, li))
            self.fan_max.append(lim[0])
            self.fan_min.append(lim[1])
            self.fan_last.append(None)

    def _read_fans(self) -> None:
        sm = self.smc
        if sm is None:
            return
        for k in range(len(self.fan_ids)):
            # Zig reads F<k>Ac with the k-th fan's info (fans are numbered from 0)
            v = sm.read_value(d.fourcc(f"F{k}Ac"), self.fan_info[k])
            self.fan_last[k] = v if v is not None and 0 <= v < 30000 else None

    def _battery_watts(self) -> float | None:
        """Battery power: + charging, - discharging (Voltage mV x Amperage mA)."""
        if not self.batt:
            return None
        v = self._prop("Voltage")
        if v is None:
            return None
        a = self._prop("Amperage")
        if a is None:
            return None
        return float(v) * float(a) / 1e6

    def _battery(self, s: Sample) -> Battery | None:
        if not self.batt:
            return None
        b = Battery()
        cur = self._prop("CurrentCapacity")
        mx = self._prop("MaxCapacity")
        if cur is not None and mx is not None and mx > 0:
            b.pct = 100 * float(cur) / float(mx)

        def f(v: int | None) -> float | None:
            return None if v is None else float(v)
        b.cycles = f(self._prop("CycleCount"))
        b.design_cycles = f(self._prop("DesignCycleCount9C"))
        v = self._prop("Voltage")
        if v is not None:
            b.volts = float(v) / 1000
        a = self._prop("Amperage")
        if a is not None:
            b.amps = float(a) / 1000
        if b.volts is not None and b.amps is not None:
            b.watts = b.volts * b.amps
        ext = (self._prop("ExternalConnected") or 0) != 0
        charging = (self._prop("IsCharging") or 0) != 0
        full = (self._prop("FullyCharged") or 0) != 0
        b.state = "charging" if charging else "full" if full else "on AC, not charging" if ext else "discharging"
        mins = self._prop("AvgTimeToFull") if charging else (self._prop("AvgTimeToEmpty") if not ext else None)
        if mins is not None and 0 < mins < 65535:
            b.minutes = float(mins)
        dd = d.IORegistryEntryCreateCFProperty(self.batt, self.k["BatteryData"], None, 0)
        if dd:
            try:
                if d.is_dict(dd):
                    design = d.dict_i64(dd, self.k["DesignCapacity"])
                    raw = d.dict_i64(dd, self.k["AppleRawMaxCapacity"])
                    if raw is None:
                        raw = d.dict_i64(dd, self.k["NominalChargeCapacity"])
                    b.design_mah = f(design)
                    b.full_mah = f(raw)
                    if design is not None and raw is not None and design > 0:
                        b.health = 100 * float(raw) / float(design)
            finally:
                d.CFRelease(dd)
        ad = d.IORegistryEntryCreateCFProperty(self.batt, self.k["AdapterDetails"], None, 0)
        if ad:
            try:
                if ext and d.is_dict(ad):
                    b.adapter_w = f(d.dict_i64(ad, self.k["Watts"]))
            finally:
                d.CFRelease(ad)
        # Intel Macs report Temperature in 0.01 C; Apple Silicon has the gas gauge sensor
        t = self._prop("Temperature")
        if t is not None:
            b.temp = float(t) / 100
        elif s.get(self.i_t[3]) != MISSING:
            b.temp = float(s.get(self.i_t[3]))
        return b

    def _enumerate_smc(self) -> None:
        """Every SMC temperature, power, voltage and current key, once."""
        self.smc_enumerated = True
        sm = self.smc
        if sm is None:
            return
        n = sm.key_count()
        i = 0
        while i < n and i < 8192:
            key = sm.key_at(i)
            i += 1
            if key is None:
                continue
            kb = key.to_bytes(4, "big").decode("latin-1")
            grp = smc_group(kb)
            if grp is None:
                continue
            inf = sm.key_info(key)
            if inf is None or not d.numeric_type(inf):
                continue
            v = sm.read_value(key, inf)
            if v is None:
                continue
            if not smc_plausible(kb[0], v):
                continue
            self.smc_list.append([key, inf, grp[0], grp[1], v, kb[0] != "T", kb])
        self.smc_temps_ns = util.mono_ns()

    def sensor_list(self, out: bytearray, s: Sample) -> None:
        """Sensor list for the sensors panel (docs/PROTOCOL.md, `N`). Each
        refresh (at most every 4 s) re-reads a slice of the SMC keys in turn:
        40 temperatures and 8 rails."""
        if not self.smc_enumerated:
            self._enumerate_smc()
        now = util.mono_ns()
        lst = self.smc_list
        if now - self.smc_temps_ns >= 4_000_000_000:
            self.smc_temps_ns = now
            sm = self.smc
            if sm is not None:
                n = len(lst)
                temps = rails = i = 0
                while i < n and temps < 40:
                    i += 1
                    self.smc_tcur = (self.smc_tcur + 1) % n
                    k = lst[self.smc_tcur]
                    if k[5]:
                        continue
                    k[4] = sm.read_value(k[0], k[1])
                    temps += 1
                i = 0
                while i < n and rails < 8:
                    i += 1
                    self.smc_rcur = (self.smc_rcur + 1) % n
                    k = lst[self.smc_rcur]
                    if not k[5]:
                        continue
                    k[4] = sm.read_value(k[0], k[1])
                    rails += 1
        for key, _inf, group, what, val, _rail, kb in lst:
            label = f"{what} {kb}" if what else kb
            unit = {"T": "C", "P": "W", "V": "V"}.get(kb[0], "A")
            v = val if val is not None and smc_plausible(kb[0], val) else None
            write_row(out, group, label, unit, v, None)
        for fi in range(len(self.fan_ids)):
            write_row(out, "fans", f"Fan {fi + 1}", "rpm", self.fan_last[fi], self.fan_max[fi])
        b = self._battery(s)
        if b is not None:
            b.write(out)

    def _scan(self) -> None:
        self._scan_nets()
        if not self.disks:
            self._scan_disks()

    def _scan_nets(self) -> None:
        wifi: list[str] = []
        ether: list[str] = []
        # SystemConfiguration, loaded on the first interface scan and kept
        if not self._sc_tried:
            self._sc_tried = True
            try:
                self._sc = d.SC()
            except OSError:
                self._sc = None
        sc = self._sc
        alls = sc.copyAll() if sc is not None else None
        if alls:
            for i in range(d.CFArrayGetCount(alls)):
                ifc = d.CFArrayGetValueAtIndex(alls, i)
                if not ifc:
                    continue
                bsd = d.cf_to_str(sc.getBSDName(ifc), 32)
                ty = d.cf_to_str(sc.getType(ifc), 32)
                if not bsd:
                    continue
                if ty == "IEEE80211" and len(wifi) < 8:
                    wifi.append(_cut(bsd))
                elif ty == "Ethernet" and len(ether) < 8:
                    ether.append(_cut(bsd))
            d.CFRelease(alls)
        ts_name = ""
        ifap = POINTER(d.IfAddrs)()
        if d.getifaddrs(byref(ifap)) == 0:
            it = ifap
            while it:
                ifa = it.contents
                if ifa.addr and ifa.addr.contents.family == 2:
                    a = ifa.addr.contents.data
                    nm = (ifa.name or b"").decode("utf-8", "surrogateescape")
                    if nm.startswith("utun") and a[2] == 100 and (a[3] & 0xC0) == 64:
                        ts_name = _cut(nm)
                it = ifa.next
            d.freeifaddrs(ifap)
        for n in self.nets:
            n.seen = False
        nb = C.create_string_buffer(32)
        for index, flags, ib, ob in self._rt():
            r = d.if_indextoname(index, nb)
            if not r:
                continue
            name = r.decode("utf-8", "surrogateescape")
            if ts_name and name == ts_name:
                kind = "tailscale"
            elif name in wifi:
                kind = "wifi"
            elif name in ether:
                kind = "ether"
            else:
                continue
            if flags & 1 == 0 or (ib == 0 and ob == 0):
                continue
            found = next((n for n in self.nets if n.name == name), None)
            if found is not None:
                found.seen = True
                found.index = index
                continue
            if len(self.nets) == MAX_NETS:
                continue
            n = Net(_cut(name), kind, index)
            n.rx = self.reg.add(f"n.{name}.rx", 1)
            n.tx = self.reg.add(f"n.{name}.tx", 1)
            n.rxt = self.reg.add(f"n.{name}.rxtot", 1)
            n.txt = self.reg.add(f"n.{name}.txtot", 1)
            self.nets.append(n)

    def _scan_disks(self) -> None:
        it = c_uint(0)
        if d.IOServiceGetMatchingServices(0, d.IOServiceMatching(b"IOBlockStorageDriver"), byref(it)) != 0:
            return
        try:
            while True:
                obj = d.IOIteratorNext(it.value)
                if obj == 0:
                    break
                nm = ""
                child = c_uint(0)
                if d.IORegistryEntryGetChildEntry(obj, b"IOService", byref(child)) == 0:
                    p = d.IORegistryEntryCreateCFProperty(child.value, self.k["BSD Name"], None, 0)
                    if p:
                        nm = d.cf_to_str(p, 32)
                        d.CFRelease(p)
                    d.IOObjectRelease(child.value)
                if not nm or len(self.disks) == MAX_DISKS or self._is_virtual(obj) or not self._disk_has_io(obj):
                    d.IOObjectRelease(obj)
                    continue
                dk = Disk(obj, _cut(nm))
                dk.r = self.reg.add(f"d.{nm}.r", 1)
                dk.w = self.reg.add(f"d.{nm}.w", 1)
                dk.u = self.reg.add(f"d.{nm}.u", 1)
                self.disks.append(dk)
        finally:
            d.IOObjectRelease(it.value)

    def _rt(self) -> list[tuple[int, int, int, int]]:
        """NET_RT_IFLIST2 RTM_IFINFO2 entries: (index, flags, ibytes, obytes)."""
        need = c_size_t(0)
        if d.sysctl(_RT_MIB, 6, None, byref(need), None, 0) == 0 and need.value > len(self.rtbuf):
            self.rtbuf = C.create_string_buffer(need.value + need.value // 4)
        ln = c_size_t(len(self.rtbuf))
        if d.sysctl(_RT_MIB, 6, self.rtbuf, byref(ln), None, 0) != 0:
            return []
        buf = self.rtbuf.raw[: ln.value]
        out = []
        pos = 0
        n = len(buf)
        unpack = struct.unpack_from
        while pos + 4 <= n:
            mlen = buf[pos] | buf[pos + 1] << 8
            if mlen < 4 or mlen > n - pos:
                break
            if buf[pos + 3] == 0x12 and mlen >= 112:
                flags, index = unpack("<IH", buf, pos + 8)
                ib, ob = unpack("<QQ", buf, pos + 96)
                out.append((index, flags, ib, ob))
            pos += mlen
        return out

    def _is_virtual(self, obj: int) -> bool:
        pc = d.IORegistryEntrySearchCFProperty(obj, b"IOService", self.k["Protocol Characteristics"], None, 3)
        if not pc:
            return False
        try:
            if not d.is_dict(pc):
                return False
            return d.cf_to_str(d.CFDictionaryGetValue(pc, self.k["Physical Interconnect"]), 64) == "Virtual Interface"
        finally:
            d.CFRelease(pc)

    def _disk_has_io(self, obj: int) -> bool:
        st = self._disk_stats(obj)
        return st is not None and st[0] + st[1] > 0

    def _disk_stats(self, obj: int) -> tuple[int, int, int] | None:
        p = d.IORegistryEntryCreateCFProperty(obj, self.k["Statistics"], None, 0)
        if not p:
            return None
        try:
            if not d.is_dict(p):
                return None
            k = self.k
            r = max(d.dict_i64(p, k["Bytes (Read)"]) or 0, 0)
            w = max(d.dict_i64(p, k["Bytes (Write)"]) or 0, 0)
            tr = max(d.dict_i64(p, k["Total Time (Read)"]) or 0, 0)
            tw = max(d.dict_i64(p, k["Total Time (Write)"]) or 0, 0)
            return r, w, min(tr + tw, (1 << 64) - 1)
        finally:
            d.CFRelease(p)

    # ------------------------------------------------------------ sampling

    def sample(self, s: Sample) -> None:
        now_ns = util.mono_ns()
        dt = (now_ns - self.prev_ns) / 1e9 if self.prev_ns > 0 else 0.0
        self.prev_ns = now_ns
        self.dt_s = dt
        prof = self.prof_ns
        tc = time.thread_time_ns
        pt = tc()
        if now_ns - self.last_scan > 60_000_000_000:
            self.last_scan = now_ns
            self._scan()
        t = tc(); prof[0] += t - pt; pt = t  # noqa: E702
        self._sample_cpu(s)
        if d.getloadavg(self._la, 3) == 3:
            for i in range(3):
                s.set_f(self.i_load[i], 100, self._la[i])
        t = tc(); prof[1] += t - pt; pt = t  # noqa: E702
        self._sample_mem(s, dt)
        t = tc(); prof[2] += t - pt; pt = t  # noqa: E702
        self._sample_net(s, dt)
        t = tc(); prof[3] += t - pt; pt = t  # noqa: E702
        self._sample_disk(s, dt)
        self.fs.sample(self.reg, s, now_ns)
        t = tc(); prof[4] += t - pt; pt = t  # noqa: E702
        if self.ior_prev_ns == 0 or now_ns - self.ior_prev_ns >= IOR_EVERY_NS:
            self._sample_power(now_ns)
        for i, v in enumerate(self.power_last):
            if v is not None:
                s.set_f(self.power_ids[i], 1 if i == 4 else 10, v)
        t = tc(); prof[5] += t - pt; pt = t  # noqa: E702
        self._sample_smc(s)
        self._sample_battery(s)
        self._sample_gpu_mem(s)
        t = tc(); prof[6] += t - pt; pt = t  # noqa: E702
        if now_ns - self.last_slow >= 10_000_000_000 or self.last_slow == 0:
            self.last_slow = now_ns
            self._read_temps()
            self._read_fans()
            self.batt_w_last = self._battery_watts()
        for k, fid in enumerate(self.fan_ids):
            fv = self.fan_last[k]
            if fv is not None:
                s.set_f(fid, 1, fv)
        if self.batt_w_id is not None and self.batt_w_last is not None:
            s.set_f(self.batt_w_id, 10, self.batt_w_last)
        for i, tv in enumerate(self.temp_last):
            if tv is not None:
                s.set_f(self.i_t[i], 1, tv)
        t = tc(); prof[7] += t - pt; pt = t  # noqa: E702
        if self.thermal_token is not None:
            if d.notify_get_state(self.thermal_token, byref(self._tstate)) == 0:
                s.set(self.i_thermal, min(self._tstate.value, 100))
        t = tc(); prof[8] += t - pt; pt = t  # noqa: E702
        if now_ns - self.last_procs >= 30_000_000_000 or self.last_procs == 0:
            self.last_procs = now_ns
            self._scan_procs(s)
        t = tc(); prof[9] += t - pt  # noqa: E702

    def _sample_cpu(self, s: Sample) -> None:
        if d.host_processor_info(self.host, d.PROCESSOR_CPU_LOAD_INFO, byref(self._ncpu), byref(self._pinfo), byref(self._pcnt)) != 0:
            return
        arr = self._pinfo
        if not arr:
            return
        cnt = self._pcnt.value
        n = min(self._ncpu.value, self.ncores)
        cur = [x & 0xFFFFFFFF for x in arr[: n * 4]]
        d.vm_deallocate(d.mach_task_self_.value, C.cast(arr, C.c_void_p).value or 0, cnt * 4)
        prev = self.prev_ticks
        if len(prev) >= n * 4:
            tot = [0, 0, 0, 0]
            gb = [0.0, 0.0]
            ga = [0.0, 0.0]
            n_e = self.n_e
            for i in range(n):
                b = i * 4
                d0 = (cur[b] - prev[b]) & 0xFFFFFFFF
                d1 = (cur[b + 1] - prev[b + 1]) & 0xFFFFFFFF
                d2 = (cur[b + 2] - prev[b + 2]) & 0xFFFFFFFF
                d3 = (cur[b + 3] - prev[b + 3]) & 0xFFFFFFFF
                tot[0] += d0
                tot[1] += d1
                tot[2] += d2
                tot[3] += d3
                al = d0 + d1 + d2 + d3
                if al == 0:
                    continue
                busy = al - d2
                s.set_f(self.core_ids[i], 1, 100 * float(busy) / float(al))
                g = 0 if i < n_e else 1
                gb[g] += busy
                ga[g] += al
            al = tot[0] + tot[1] + tot[2] + tot[3]
            if al > 0:
                f = 100 / float(al)
                s.set_f(self.i_cpu, 10, float(al - tot[2]) * f)
                s.set_f(self.i_usr, 1, float(tot[0]) * f)
                s.set_f(self.i_sys, 1, float(tot[1]) * f)
                s.set_f(self.i_nice, 1, float(tot[3]) * f)
                self.busy_us = float(al - tot[2]) * 10000
            if n_e > 0 and ga[0] > 0:
                s.set_f(self.i_cpu_e, 1, 100 * gb[0] / ga[0])
            if n_e > 0 and ga[1] > 0:
                s.set_f(self.i_cpu_p, 1, 100 * gb[1] / ga[1])
        if len(prev) > n * 4:
            prev[: n * 4] = cur
        else:
            self.prev_ticks = cur

    def _sample_mem(self, s: Sample, dt: float) -> None:
        vm = self._vm
        self._vmcnt.value = C.sizeof(d.VmStats64) // 4
        if d.host_statistics64(self.host, d.HOST_VM_INFO64, byref(vm), byref(self._vmcnt)) == 0:
            pg = self.page
            app = max(vm.internal_page_count - vm.purgeable_count, 0) * pg
            wired = vm.wire_count * pg
            comp = vm.compressor_page_count * pg
            used = app + wired + comp
            cache = (vm.external_page_count + vm.purgeable_count) * pg
            s.set(self.i_mtotal, self.mem_total >> 20)
            s.set(self.i_mused, used >> 20)
            s.set(self.i_mavail, max(self.mem_total - used, 0) >> 20)
            s.set(self.i_mcache, cache >> 20)
            s.set(self.i_mapp, app >> 20)
            s.set(self.i_mwired, wired >> 20)
            s.set(self.i_mcomp, comp >> 20)
            s.set(self.i_mfree, (vm.free_count + vm.speculative_count) * pg >> 20)
            cur = (vm.swapins, vm.swapouts, vm.pageins)
            p = self.prev_vm
            if p is not None and dt > 0:
                s.set_f(self.i_swin, 1, sig(max(cur[0] - p[0], 0) / dt, 2))
                s.set_f(self.i_swout, 1, sig(max(cur[1] - p[1], 0) / dt, 2))
                s.set_f(self.i_majflt, 1, sig(max(cur[2] - p[2], 0) / dt, 2))
            self.prev_vm = cur
        self._xswlen.value = C.sizeof(d.XswUsage)
        if d.sysctlbyname(b"vm.swapusage", byref(self._xsw), byref(self._xswlen), None, 0) == 0:
            s.set(self.i_swtotal, self._xsw.total >> 20)
            s.set(self.i_swused, self._xsw.used >> 20)

    def _sample_net(self, s: Sample, dt: float) -> None:
        if not self.nets:
            return
        for index, _flags, ib, ob in self._rt():
            for n in self.nets:
                if n.index != index or not n.seen:
                    continue
                p = n.prev
                if p is not None and dt > 0 and ib >= p[0] and ob >= p[1]:
                    s.set_f(n.rx, 1, sig((ib - p[0]) / 1024 / dt, 2))
                    s.set_f(n.tx, 1, sig((ob - p[1]) / 1024 / dt, 2))
                n.prev = (ib, ob)
                s.set(n.rxt, ib >> 20)
                s.set(n.txt, ob >> 20)

    def _sample_disk(self, s: Sample, dt: float) -> None:
        for dk in self.disks:
            cur = self._disk_stats(dk.obj)
            if cur is None:
                continue
            p = dk.prev
            if p is not None and dt > 0:
                s.set_f(dk.r, 1, sig(max(cur[0] - p[0], 0) / 1024 / dt, 2))
                s.set_f(dk.w, 1, sig(max(cur[1] - p[1], 0) / 1024 / dt, 2))
                s.set_f(dk.u, 1, min(100.0, max(cur[2] - p[2], 0) / 1e7 / dt))
            dk.prev = cur

    def _sample_power(self, now_ns: int) -> None:
        r = self.ior
        if r is None:
            return
        cur = r.createSamples(self.ior_sub, self.ior_chans, None)
        if not cur:
            return
        prev, prev_ns = self.ior_prev, self.ior_prev_ns
        self.ior_prev = cur
        self.ior_prev_ns = now_ns
        if not prev:
            return
        try:
            dt = (now_ns - prev_ns) / 1e9
            if dt <= 0:
                return
            delta = r.createSamplesDelta(prev, cur, None)
            if not delta:
                return
            try:
                self._power_from(r, delta, dt)
            finally:
                d.CFRelease(delta)
        finally:
            d.CFRelease(prev)

    def _power_from(self, r: d.IOReport, delta: int, dt: float) -> None:
        arr = d.CFDictionaryGetValue(delta, self.k["IOReportChannels"])
        if not arr:
            return
        cpu_j = gpu_j = ane_j = dram_j = gpu0_j = 0.0
        gpu_busy = gpu_all = 0.0
        have_gpu = False
        cs = d.cf_to_str
        for i in range(d.CFArrayGetCount(arr)):
            it = d.CFArrayGetValueAtIndex(arr, i)
            if not it:
                continue
            grp = cs(r.channelGetGroup(it), 32)
            name = cs(r.channelGetChannelName(it), 64)
            if grp == "Energy Model":
                if "DTL" in name:
                    continue
                j = energy_j(float(r.simpleGetIntegerValue(it, 0)), cs(r.channelGetUnitLabel(it), 8))
                if name == "CPU Energy":
                    cpu_j += j
                elif name == "GPU Energy":
                    gpu_j += j
                    have_gpu = True
                elif name.startswith("GPU") and not name.startswith("GPU SRAM"):
                    gpu0_j += j
                elif name.startswith("ANE"):
                    ane_j += j
                elif name.startswith("DRAM"):
                    dram_j += j
            elif grp == "GPU Stats" and name == "GPUPH":
                for k in range(r.stateGetCount(it)):
                    res = float(r.stateGetResidency(it, k))
                    st = cs(r.stateGetNameForIndex(it, k), 32)
                    gpu_all += res
                    if st not in ("OFF", "IDLE", "DOWN"):
                        gpu_busy += res
        if not have_gpu:
            gpu_j = gpu0_j
        self.power_last = [cpu_j / dt, gpu_j / dt, ane_j / dt, dram_j / dt, 100 * gpu_busy / gpu_all if gpu_all > 0 else None]

    def _sample_smc(self, s: Sample) -> None:
        self.sys_from_smc = False
        sm = self.smc
        if sm is None:
            return
        if self.smc_sys is not None:
            w = sm.read_float(_PSTR, self.smc_sys)
            if w is not None and w > 0:
                s.set_f(self.i_p_sys, 10, w)
                self.sys_from_smc = True
        if self.smc_disp is not None:
            w = sm.read_float(self.smc_disp_key, self.smc_disp)
            if w is not None and w >= 0:
                s.set_f(self.i_p_disp, 10, w)

    def _sample_gpu_mem(self, s: Sample) -> None:
        if not self.agx:
            return
        ps = d.IORegistryEntryCreateCFProperty(self.agx, self.k["PerformanceStatistics"], None, 0)
        if not ps:
            return
        try:
            if not d.is_dict(ps):
                return
            used = d.dict_i64(ps, self.k["In use system memory"])
            alloc = d.dict_i64(ps, self.k["Alloc system memory"])
            if used is None or alloc is None or used < 0 or alloc <= 0:
                return
            s.set(self.i_gmem, used >> 20)
            s.set(self.i_gmemt, alloc >> 20)
        finally:
            d.CFRelease(ps)

    def _prop(self, key: str) -> int | None:
        p = d.IORegistryEntryCreateCFProperty(self.batt, self.k[key], None, 0)
        if not p:
            return None
        try:
            return d.cf_to_i64(p)
        finally:
            d.CFRelease(p)

    def _sample_battery(self, s: Sample) -> None:
        if not self.batt:
            return
        t = d.IORegistryEntryCreateCFProperty(self.batt, self.k["PowerTelemetryData"], None, 0)
        if t:
            if d.is_dict(t) and not self.sys_from_smc:
                mw = d.dict_i64(t, self.k["SystemLoad"])
                if mw is not None and mw > 0:
                    s.set_f(self.i_p_sys, 10, float(mw) / 1000)
            d.CFRelease(t)
        cur = self._prop("CurrentCapacity")
        mx = self._prop("MaxCapacity")
        if cur is not None and mx is not None and mx > 0:
            s.set_f(self.i_batt, 1, 100 * float(cur) / float(mx))
        e = self._prop("ExternalConnected")
        if e is not None:
            s.set(self.i_ac, e)

    def _read_temps(self) -> None:
        h = self.hid
        if h is None:
            return
        sm = [0.0] * 4
        mx = [-1000.0] * 4
        cnt = [0] * 4
        for svc, kind in self.temps:
            ev = h.serviceCopyEvent(svc, 15, 0, 0)
            if not ev:
                continue
            v = h.eventGetFloatValue(ev, 15 << 16)
            d.CFRelease(ev)
            # NaN fails every comparison: test the positive way
            if not (0 < v <= 150):
                continue
            sm[kind] += v
            cnt[kind] += 1
            mx[kind] = max(mx[kind], v)
        for k in range(4):
            self.temp_last[k] = None if cnt[k] == 0 else (mx[k] if k == 0 else sm[k] / cnt[k])

    _pname = C.create_string_buffer(64)

    def _scan_procs(self, s: Sample) -> None:
        # sized from the kernel's count: a fixed 8192-entry buffer cut the
        # list (and the counts) on hosts with more processes
        pids = self._pidlist.list()
        n = len(pids)
        if n == 0:
            return
        ag = [0, 0, 0]
        nb = self._pname
        for pid in pids:
            k = d.proc_name(pid, nb, 64)
            if k <= 0:
                continue
            a = agent_kind(nb.raw[:k].decode("utf-8", "surrogateescape"))
            if a is not None:
                ag[a] += 1
        s.set(self.i_procs, n)
        for k in range(3):
            s.set(self.i_ag[k], ag[k])

    def info(self, out: bytearray) -> None:
        out += b"os=macos\n"
        self.fs.info(out)
        out += f"cpu={self.cpu_name}\ncores={self.ncores}\n".encode("utf-8", "surrogateescape")
        if self.n_e > 0:
            out += f"cores.e={self.n_e}\n".encode()
        bt = (C.c_int64 * 2)()
        bl = c_size_t(16)
        if d.sysctlbyname(b"kern.boottime", bt, byref(bl), None, 0) == 0 and bt[0] > 0:
            out += f"boot={bt[0]}\n".encode()
        if self.ior is not None:
            out += f"gpu.m0={self.cpu_name} GPU\n".encode("utf-8", "surrogateescape")
        for n in self.nets:
            out += f"if.{n.name}={n.kind}\n".encode("utf-8", "surrogateescape")
            a = util.ipv4_of(n.name)
            if a is not None:
                out += f"addr.{n.name}={a}\n".encode("utf-8", "surrogateescape")
        if self.ior is None:
            out += b"note.power=IOReport unavailable\n"
        for k in range(len(self.fan_ids)):
            out += f"fan.{k}=Fan {k + 1}\n".encode()
            fm = self.fan_max[k]
            if fm is not None:
                out += f"fan.{k}.max={zfmt(fm, 0)}\n".encode()
        if self.smc is not None or self.batt:
            out += b"sensors=1\n"


_PSTR = d.fourcc("PSTR")

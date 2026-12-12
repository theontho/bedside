"""Native Windows collector via Win32 and Native APIs (ctypes stdlib only).

Modeled on src/collect/windows.rs and src/win/procs.rs — no WMI, no PDH, no
subprocesses, no administrator rights:
- CPU per logical processor: NtQuerySystemInformation(SystemProcessorPerformanceInformation)
- Load average (Unix-damped runnable threads), process counts, agent counts:
  NtQuerySystemInformation(SystemProcessInformation) every 5 s
- Memory: GlobalMemoryStatusEx + K32GetPerformanceInfo; swap via SystemPageFileInformation
- Disks: IOCTL_DISK_PERFORMANCE on \\\\.\\PhysicalDrive0..15
- Network: GetIfTable2 / GetIfEntry2 (physical Ethernet/Wi-Fi and Tailscale)
- Filesystems: fixed drives via collect/fs.py
- Battery: GetSystemPowerStatus
- CPU clock: CallNtPowerInformation(ProcessorInformation)
"""
from __future__ import annotations

import ctypes as C
from ctypes import wintypes
from dataclasses import dataclass
import math
import struct
from typing import Any, Callable

from .. import util
from ..series import Registry, Sample
from .common import agent_kind
from .fs import Fs

MAX_CORES = 1024
MAX_DISKS = 16
MAX_NETS = 16
RESCAN_NS = 60_000_000_000
MEDIUM_NS = 5_000_000_000
LOAD_NS = 5_000_000_000

PROF_NAMES = ["cpu", "procs", "mem", "disk+net", "other"]

SystemProcessInformation = 5
SystemProcessorPerformanceInformation = 8
SystemPageFileInformation = 18
ProcessCommandLineInformation = 60
STATUS_INFO_LENGTH_MISMATCH = -1073741820  # 0xC0000004 as i32
ProcessorInformation = 11

IOCTL_DISK_PERFORMANCE = 0x00070020
FILE_SHARE_READ = 1
FILE_SHARE_WRITE = 2
OPEN_EXISTING = 3
INVALID_HANDLE_VALUE = wintypes.HANDLE(-1).value
PROCESS_QUERY_LIMITED_INFORMATION = 0x1000
TOKEN_QUERY = 0x0008
TokenUser = 1


# ------------------------------------------------------------------ FFI structs

class MEMORYSTATUSEX(C.Structure):
    _fields_ = [
        ("dwLength", wintypes.DWORD),
        ("dwMemoryLoad", wintypes.DWORD),
        ("ullTotalPhys", C.c_uint64),
        ("ullAvailPhys", C.c_uint64),
        ("ullTotalPageFile", C.c_uint64),
        ("ullAvailPageFile", C.c_uint64),
        ("ullTotalVirtual", C.c_uint64),
        ("ullAvailVirtual", C.c_uint64),
        ("ullAvailExtendedVirtual", C.c_uint64),
    ]


class PERFORMANCE_INFORMATION(C.Structure):
    _fields_ = [
        ("cb", wintypes.DWORD),
        ("CommitTotal", C.c_size_t),
        ("CommitLimit", C.c_size_t),
        ("CommitPeak", C.c_size_t),
        ("PhysicalTotal", C.c_size_t),
        ("PhysicalAvailable", C.c_size_t),
        ("SystemCache", C.c_size_t),
        ("KernelTotal", C.c_size_t),
        ("KernelPaged", C.c_size_t),
        ("KernelNonpaged", C.c_size_t),
        ("PageSize", C.c_size_t),
        ("HandleCount", wintypes.DWORD),
        ("ProcessCount", wintypes.DWORD),
        ("ThreadCount", wintypes.DWORD),
    ]


class SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION(C.Structure):
    _fields_ = [
        ("IdleTime", C.c_int64),
        ("KernelTime", C.c_int64),
        ("UserTime", C.c_int64),
        ("DpcTime", C.c_int64),
        ("InterruptTime", C.c_int64),
        ("InterruptCount", C.c_uint32),
    ]


class UNICODE_STRING(C.Structure):
    _fields_ = [
        ("Length", C.c_uint16),
        ("MaximumLength", C.c_uint16),
        ("Buffer", C.c_void_p),
    ]


class SYSTEM_PROCESS_INFORMATION(C.Structure):
    _fields_ = [
        ("NextEntryOffset", C.c_uint32),
        ("NumberOfThreads", C.c_uint32),
        ("WorkingSetPrivateSize", C.c_int64),
        ("HardFaultCount", C.c_uint32),
        ("NumberOfThreadsHighWatermark", C.c_uint32),
        ("CycleTime", C.c_uint64),
        ("CreateTime", C.c_int64),
        ("UserTime", C.c_int64),
        ("KernelTime", C.c_int64),
        ("ImageName", UNICODE_STRING),
        ("BasePriority", C.c_int32),
        ("UniqueProcessId", C.c_size_t),
        ("InheritedFromUniqueProcessId", C.c_size_t),
        ("HandleCount", C.c_uint32),
        ("SessionId", C.c_uint32),
        ("UniqueProcessKey", C.c_size_t),
        ("PeakVirtualSize", C.c_size_t),
        ("VirtualSize", C.c_size_t),
        ("PageFaultCount", C.c_uint32),
        ("PeakWorkingSetSize", C.c_size_t),
        ("WorkingSetSize", C.c_size_t),
        ("QuotaPeakPagedPoolUsage", C.c_size_t),
        ("QuotaPagedPoolUsage", C.c_size_t),
        ("QuotaPeakNonPagedPoolUsage", C.c_size_t),
        ("QuotaNonPagedPoolUsage", C.c_size_t),
        ("PagefileUsage", C.c_size_t),
        ("PeakPagefileUsage", C.c_size_t),
        ("PrivatePageCount", C.c_size_t),
        ("ReadOperationCount", C.c_int64),
        ("WriteOperationCount", C.c_int64),
        ("OtherOperationCount", C.c_int64),
        ("ReadTransferCount", C.c_int64),
        ("WriteTransferCount", C.c_int64),
        ("OtherTransferCount", C.c_int64),
    ]


class SYSTEM_THREAD_INFORMATION(C.Structure):
    _fields_ = [
        ("KernelTime", C.c_int64),
        ("UserTime", C.c_int64),
        ("CreateTime", C.c_int64),
        ("WaitTime", C.c_uint32),
        ("StartAddress", C.c_void_p),
        ("UniqueProcess", C.c_size_t),
        ("UniqueThread", C.c_size_t),
        ("Priority", C.c_int32),
        ("BasePriority", C.c_int32),
        ("ContextSwitches", C.c_uint32),
        ("ThreadState", C.c_uint32),
        ("WaitReason", C.c_uint32),
    ]


class PROCESSOR_POWER_INFORMATION(C.Structure):
    _fields_ = [
        ("Number", C.c_uint32),
        ("MaxMhz", C.c_uint32),
        ("CurrentMhz", C.c_uint32),
        ("MhzLimit", C.c_uint32),
        ("MaxIdleState", C.c_uint32),
        ("CurrentIdleState", C.c_uint32),
    ]


class SYSTEM_POWER_STATUS(C.Structure):
    _fields_ = [
        ("ACLineStatus", C.c_uint8),
        ("BatteryFlag", C.c_uint8),
        ("BatteryLifePercent", C.c_uint8),
        ("SystemStatusFlag", C.c_uint8),
        ("BatteryLifeTime", C.c_uint32),
        ("BatteryFullLifeTime", C.c_uint32),
    ]


class GUID(C.Structure):
    _fields_ = [
        ("d1", C.c_uint32),
        ("d2", C.c_uint16),
        ("d3", C.c_uint16),
        ("d4", C.c_uint8 * 8),
    ]


class MIB_IF_ROW2(C.Structure):
    _fields_ = [
        ("InterfaceLuid", C.c_uint64),
        ("InterfaceIndex", C.c_uint32),
        ("InterfaceGuid", GUID),
        ("Alias", C.c_uint16 * 257),
        ("Description", C.c_uint16 * 257),
        ("PhysicalAddressLength", C.c_uint32),
        ("PhysicalAddress", C.c_uint8 * 32),
        ("PermanentPhysicalAddress", C.c_uint8 * 32),
        ("Mtu", C.c_uint32),
        ("Type", C.c_uint32),
        ("TunnelType", C.c_uint32),
        ("MediaType", C.c_uint32),
        ("PhysicalMediumType", C.c_uint32),
        ("AccessType", C.c_uint32),
        ("DirectionType", C.c_uint32),
        ("InterfaceAndOperStatusFlags", C.c_uint8),
        ("OperStatus", C.c_uint32),
        ("AdminStatus", C.c_uint32),
        ("MediaConnectState", C.c_uint32),
        ("NetworkGuid", GUID),
        ("ConnectionType", C.c_uint32),
        ("TransmitLinkSpeed", C.c_uint64),
        ("ReceiveLinkSpeed", C.c_uint64),
        ("InOctets", C.c_uint64),
        ("InUcastPkts", C.c_uint64),
        ("InNUcastPkts", C.c_uint64),
        ("InDiscards", C.c_uint64),
        ("InErrors", C.c_uint64),
        ("InUnknownProtos", C.c_uint64),
        ("InUcastOctets", C.c_uint64),
        ("InMulticastOctets", C.c_uint64),
        ("InBroadcastOctets", C.c_uint64),
        ("OutOctets", C.c_uint64),
        ("OutUcastPkts", C.c_uint64),
        ("OutNUcastPkts", C.c_uint64),
        ("OutDiscards", C.c_uint64),
        ("OutErrors", C.c_uint64),
        ("OutUcastOctets", C.c_uint64),
        ("OutMulticastOctets", C.c_uint64),
        ("OutBroadcastOctets", C.c_uint64),
        ("OutQLen", C.c_uint64),
    ]


class DISK_PERFORMANCE(C.Structure):
    _fields_ = [
        ("BytesRead", C.c_int64),
        ("BytesWritten", C.c_int64),
        ("ReadTime", C.c_int64),
        ("WriteTime", C.c_int64),
        ("IdleTime", C.c_int64),
        ("ReadCount", C.c_uint32),
        ("WriteCount", C.c_uint32),
        ("QueueDepth", C.c_uint32),
        ("SplitCount", C.c_uint32),
        ("QueryTime", C.c_int64),
        ("StorageDeviceNumber", C.c_uint32),
        ("StorageManagerName", C.c_uint16 * 8),
    ]


# ------------------------------------------------------------------ DLL bindings

_dlls: dict[str, Any] = {}


def _load_dlls() -> dict[str, Any]:
    if _dlls:
        return _dlls
    k32 = C.WinDLL("kernel32", use_last_error=True)
    nt = C.WinDLL("ntdll", use_last_error=True)
    iphlp = C.WinDLL("iphlpapi", use_last_error=True)
    powr = C.WinDLL("powrprof", use_last_error=True)
    adv = C.WinDLL("advapi32", use_last_error=True)

    k32.GetTickCount64.argtypes = []
    k32.GetTickCount64.restype = C.c_uint64
    k32.GetActiveProcessorCount.argtypes = [C.c_uint16]
    k32.GetActiveProcessorCount.restype = wintypes.DWORD
    k32.GlobalMemoryStatusEx.argtypes = [C.POINTER(MEMORYSTATUSEX)]
    k32.GlobalMemoryStatusEx.restype = wintypes.BOOL
    k32.GetSystemPowerStatus.argtypes = [C.POINTER(SYSTEM_POWER_STATUS)]
    k32.GetSystemPowerStatus.restype = wintypes.BOOL
    k32.CreateFileW.argtypes = [
        wintypes.LPCWSTR, wintypes.DWORD, wintypes.DWORD, C.c_void_p,
        wintypes.DWORD, wintypes.DWORD, wintypes.HANDLE,
    ]
    k32.CreateFileW.restype = wintypes.HANDLE
    k32.DeviceIoControl.argtypes = [
        wintypes.HANDLE, wintypes.DWORD, C.c_void_p, wintypes.DWORD,
        C.c_void_p, wintypes.DWORD, C.POINTER(wintypes.DWORD), C.c_void_p,
    ]
    k32.DeviceIoControl.restype = wintypes.BOOL
    k32.CloseHandle.argtypes = [wintypes.HANDLE]
    k32.CloseHandle.restype = wintypes.BOOL
    k32.OpenProcess.argtypes = [wintypes.DWORD, wintypes.BOOL, wintypes.DWORD]
    k32.OpenProcess.restype = wintypes.HANDLE

    try:
        get_perf = k32.K32GetPerformanceInfo
    except AttributeError:
        get_perf = C.WinDLL("psapi", use_last_error=True).GetPerformanceInfo
    get_perf.argtypes = [C.POINTER(PERFORMANCE_INFORMATION), wintypes.DWORD]
    get_perf.restype = wintypes.BOOL

    nt.NtQuerySystemInformation.argtypes = [
        C.c_uint32, C.c_void_p, C.c_uint32, C.POINTER(C.c_uint32),
    ]
    nt.NtQuerySystemInformation.restype = C.c_int32
    nt.NtQueryInformationProcess.argtypes = [
        wintypes.HANDLE, C.c_uint32, C.c_void_p, C.c_uint32, C.POINTER(C.c_uint32),
    ]
    nt.NtQueryInformationProcess.restype = C.c_int32

    iphlp.GetIfTable2.argtypes = [C.POINTER(C.c_void_p)]
    iphlp.GetIfTable2.restype = C.c_uint32
    iphlp.GetIfEntry2.argtypes = [C.POINTER(MIB_IF_ROW2)]
    iphlp.GetIfEntry2.restype = C.c_uint32
    iphlp.FreeMibTable.argtypes = [C.c_void_p]
    iphlp.FreeMibTable.restype = None

    powr.CallNtPowerInformation.argtypes = [
        C.c_uint32, C.c_void_p, C.c_uint32, C.c_void_p, C.c_uint32,
    ]
    powr.CallNtPowerInformation.restype = C.c_int32

    adv.OpenProcessToken.argtypes = [wintypes.HANDLE, wintypes.DWORD, C.POINTER(wintypes.HANDLE)]
    adv.OpenProcessToken.restype = wintypes.BOOL
    adv.GetTokenInformation.argtypes = [
        wintypes.HANDLE, C.c_uint32, C.c_void_p, wintypes.DWORD, C.POINTER(wintypes.DWORD),
    ]
    adv.GetTokenInformation.restype = wintypes.BOOL
    adv.GetLengthSid.argtypes = [C.c_void_p]
    adv.GetLengthSid.restype = wintypes.DWORD
    adv.LookupAccountSidW.argtypes = [
        wintypes.LPCWSTR, C.c_void_p, wintypes.LPWSTR, C.POINTER(wintypes.DWORD),
        wintypes.LPWSTR, C.POINTER(wintypes.DWORD), C.POINTER(wintypes.DWORD),
    ]
    adv.LookupAccountSidW.restype = wintypes.BOOL

    _dlls.update(k32=k32, nt=nt, iphlp=iphlp, powr=powr, adv=adv, get_perf=get_perf)
    return _dlls


# ------------------------------------------------------------------ Helpers

def clean_cpu_name(raw: str) -> str:
    """Shorten a CPU model string (matching src/collect/mod.rs clean_cpu_name)."""
    s = raw.strip()
    for drop in ("(R)", "(TM)", "(r)", "(tm)", "CPU", "Processor"):
        s = s.replace(drop, "")
    # Drop trailing "@ X.XXGHz" or "N-Core"
    at = s.find("@")
    if at >= 0:
        s = s[:at]
    s = " ".join(s.split())
    return s[:64] if s else "CPU"


def net_name(alias: str) -> str:
    """'Ethernet 2' -> 'ethernet-2': series names keep [a-z0-9_.-]."""
    out: list[str] = []
    for c in alias:
        if "A" <= c <= "Z":
            out.append(c.lower())
        elif ("a" <= c <= "z") or ("0" <= c <= "9") or c in ("_", "-"):
            out.append(c)
        elif not out or out[-1] != "-":
            out.append("-")
    t = "".join(out).strip("-")
    return t[:32] if t else "if"


def damp(load: list[float], n: float, dt: float) -> None:
    for i, period in enumerate((60.0, 300.0, 900.0)):
        e = math.exp(-dt / period)
        load[i] = load[i] * e + n * (1.0 - e)


def _from_wide_array(arr: Any) -> str:
    chars: list[int] = []
    for v in arr:
        if v == 0:
            break
        chars.append(v)
    return bytes(struct.pack(f"<{len(chars)}H", *chars)).decode("utf-16-le", "replace")


def _read_cpu_name() -> str:
    try:
        import winreg
        with winreg.OpenKey(winreg.HKEY_LOCAL_MACHINE, r"HARDWARE\DESCRIPTION\System\CentralProcessor\0") as k:
            val, _ = winreg.QueryValueEx(k, "ProcessorNameString")
            if isinstance(val, str) and val.strip():
                return clean_cpu_name(val)
    except OSError:
        pass
    return "CPU"


# ------------------------------------------------------------------ Process scan (shared with procs.py)

@dataclass
class WinProc:
    pid: int
    ppid: int
    name: str
    start: int
    cpu_ns: int
    mem: int
    rd: int
    wr: int
    threads: int
    handles: int
    state: str
    runnable: int


def scan_processes(buf_holder: list[bytearray], cb: Callable[[WinProc], None]) -> bool:
    """Scan all Windows processes in one NtQuerySystemInformation call."""
    nt = _load_dlls()["nt"]
    if not buf_holder:
        buf_holder.append(bytearray(512 * 1024))
    buf = buf_holder[0]
    ok = False
    ret = C.c_uint32(0)
    for _ in range(5):
        cbuf = (C.c_char * len(buf)).from_buffer(buf)
        st = nt.NtQuerySystemInformation(SystemProcessInformation, cbuf, len(buf), C.byref(ret))
        if st == STATUS_INFO_LENGTH_MISMATCH:
            new_sz = max(int(ret.value), len(buf)) * 5 // 4
            buf = bytearray(new_sz)
            buf_holder[0] = buf
            continue
        ok = st == 0
        break
    if not ok:
        return False

    spi_sz = C.sizeof(SYSTEM_PROCESS_INFORMATION)
    sti_sz = C.sizeof(SYSTEM_THREAD_INFORMATION)
    total = len(buf)
    base_addr = C.addressof((C.c_char * total).from_buffer(buf))
    off = 0
    while off + spi_sz <= total:
        e = SYSTEM_PROCESS_INFORMATION.from_buffer(buf, off)
        pid = int(e.UniqueProcessId) & 0xFFFFFFFF
        if pid != 0:
            if e.ImageName.Buffer and e.ImageName.Length > 0:
                img_off = int(e.ImageName.Buffer) - base_addr
                img_len = int(e.ImageName.Length)
                if 0 <= img_off and img_off + img_len <= total:
                    name = bytes(buf[img_off:img_off + img_len]).decode("utf-16-le", "replace")
                else:
                    name = ""
            else:
                name = ""
            state = "S"
            runnable = 0
            nth = int(e.NumberOfThreads)
            t0 = off + spi_sz
            if nth > 0 and t0 + nth * sti_sz <= total:
                suspended = 0
                for k in range(nth):
                    t = SYSTEM_THREAD_INFORMATION.from_buffer(buf, t0 + k * sti_sz)
                    ts = t.ThreadState
                    if ts in (1, 2, 7):
                        state = "R"
                        runnable += 1
                    elif ts == 5 and t.WaitReason == 5:
                        suspended += 1
                if state != "R" and suspended == nth:
                    state = "T"
            cb(WinProc(
                pid=pid,
                ppid=int(e.InheritedFromUniqueProcessId) & 0xFFFFFFFF,
                name=name,
                start=max(0, int(e.CreateTime)),
                cpu_ns=max(0, (int(e.UserTime) + int(e.KernelTime)) * 100),
                mem=max(0, int(e.WorkingSetPrivateSize)),
                rd=max(0, int(e.ReadTransferCount)),
                wr=max(0, int(e.WriteTransferCount)),
                threads=nth,
                handles=int(e.HandleCount),
                state=state,
                runnable=runnable,
            ))
        if e.NextEntryOffset == 0:
            break
        off += int(e.NextEntryOffset)
    if len(buf) > (16 << 20):
        buf_holder[0] = bytearray(512 * 1024)
    return True


_sid_cache: dict[bytes, str] = {}


def user_of_pid(pid: int) -> str | None:
    """Return the account name for `pid`, or None if unreadable."""
    d = _load_dlls()
    k32, adv = d["k32"], d["adv"]
    hp = k32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
    if not hp:
        return None
    try:
        tok = wintypes.HANDLE(0)
        if not adv.OpenProcessToken(hp, TOKEN_QUERY, C.byref(tok)):
            return None
        try:
            buf = (C.c_uint8 * 512)()
            n = wintypes.DWORD(0)
            if not adv.GetTokenInformation(tok, TokenUser, buf, 512, C.byref(n)):
                return None
            sid_ptr = C.c_void_p.from_buffer(buf).value
            if not sid_ptr:
                return None
            slen = min(int(adv.GetLengthSid(sid_ptr)), 512)
            key = C.string_at(sid_ptr, slen)
            cached = _sid_cache.get(key)
            if cached is not None:
                return cached
            name_buf = C.create_unicode_buffer(128)
            dom_buf = C.create_unicode_buffer(128)
            nn = wintypes.DWORD(128)
            dn = wintypes.DWORD(128)
            use = wintypes.DWORD(0)
            if not adv.LookupAccountSidW(None, sid_ptr, name_buf, C.byref(nn), dom_buf, C.byref(dn), C.byref(use)):
                return None
            res = name_buf.value
            if len(_sid_cache) >= 64:
                _sid_cache.clear()
            _sid_cache[key] = res
            return res
        finally:
            k32.CloseHandle(tok)
    finally:
        k32.CloseHandle(hp)


def cmdline_of_pid(pid: int) -> str | None:
    """Return the command line for `pid` via NtQueryInformationProcess, or None."""
    d = _load_dlls()
    k32, nt = d["k32"], d["nt"]
    hp = k32.OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, False, pid)
    if not hp:
        return None
    try:
        buf = bytearray(4096)
        ret = C.c_uint32(0)
        cbuf = (C.c_char * len(buf)).from_buffer(buf)
        st = nt.NtQueryInformationProcess(hp, ProcessCommandLineInformation, cbuf, len(buf), C.byref(ret))
        if st == STATUS_INFO_LENGTH_MISMATCH and 0 < ret.value <= 65536:
            buf = bytearray(ret.value)
            cbuf = (C.c_char * len(buf)).from_buffer(buf)
            st = nt.NtQueryInformationProcess(hp, ProcessCommandLineInformation, cbuf, len(buf), C.byref(ret))
        if st != 0:
            return None
        us = UNICODE_STRING.from_buffer(buf, 0)
        if not us.Buffer or us.Length == 0:
            return None
        base_addr = C.addressof(cbuf)
        off = int(us.Buffer) - base_addr
        length = int(us.Length)
        if 0 <= off and off + length <= len(buf):
            return bytes(buf[off:off + length]).decode("utf-16-le", "replace")
        return None
    finally:
        k32.CloseHandle(hp)


# ------------------------------------------------------------------ Collector

@dataclass
class _Disk:
    name: str
    handle: int
    ids: tuple[int, int, int]
    prev: tuple[int, int, int, int] | None = None


@dataclass
class _Net:
    luid: int
    index: int
    name: str
    kind: str
    ids: tuple[int, int, int, int]
    prev: tuple[int, int] | None = None
    seen: bool = False


class Windows:
    def __init__(self, reg: Registry) -> None:
        self._d = _load_dlls()
        self.reg = reg
        self.prof_names = list(PROF_NAMES)
        self.prof_ns = [0] * len(PROF_NAMES)
        self.busy_us = 0.0
        self.dt_s = 0.0

        self.id_cpu = reg.add("cpu", 10)
        self.id_usr = reg.add("cpu.usr", 1)
        self.id_sys = reg.add("cpu.sys", 1)
        self.id_load1 = reg.add("load1", 100)
        self.id_load5 = reg.add("load5", 100)
        self.id_load15 = reg.add("load15", 100)
        self.id_run = reg.add("procs.run", 1)
        self.id_mtotal = reg.add("mem.total", 1)
        self.id_mavail = reg.add("mem.avail", 1)
        self.id_mused = reg.add("mem.used", 1)
        self.id_mcache = reg.add("mem.cache", 1)
        self.id_mfree = reg.add("mem.free", 1)
        self.id_mwired = reg.add("mem.wired", 1)
        self.id_mapp = reg.add("mem.app", 1)
        self.id_swused = reg.add("swap.used", 1)
        self.id_swtotal = reg.add("swap.total", 1)
        self.id_procs = reg.add("procs", 1)
        self.id_ag = (reg.add("ag.claude", 1), reg.add("ag.codex", 1), reg.add("ag.node", 1))
        self.id_cmax = reg.add("cpu.max", 10)
        self.id_cbusy = reg.add("cpu.nbusy", 1)
        self.id_mhz = reg.add("cpu.mhz", 1)

        self.core_ids: list[int] = []
        self.prev_cpu: list[tuple[int, int, int]] = []
        self.ncores = 0
        self.prev_ns = 0
        self.disks: list[_Disk] = []
        self.nets: list[_Net] = []
        self.last_scan = 0
        self.last_medium: int | None = None
        self.mhz_last: float | None = None
        self.fs = Fs()
        self.cpu_name = _read_cpu_name()
        self.boot = util.now() - int(self._d["k32"].GetTickCount64() // 1000)
        self.load: list[float] | None = None
        self.last_load: int | None = None
        self._proc_buf: list[bytearray] = []
        self._pf_buf = bytearray(4096)

        self.batt_ids: tuple[int, int, int] | None = None
        ps = SYSTEM_POWER_STATUS()
        if self._d["k32"].GetSystemPowerStatus(C.byref(ps)) and ps.BatteryFlag not in (128, 255):
            self.batt_ids = (reg.add("batt", 1), reg.add("ac", 1), reg.add("batt.min", 1))

        self._rescan()
        self.last_scan = util.mono_ns()

    def close(self) -> None:
        k32 = self._d["k32"]
        for d in self.disks:
            if d.handle:
                k32.CloseHandle(d.handle)
                d.handle = 0
        self.disks.clear()

    def _disk_perf(self, h: int) -> DISK_PERFORMANCE | None:
        dp = DISK_PERFORMANCE()
        ret = wintypes.DWORD(0)
        ok = self._d["k32"].DeviceIoControl(
            h, IOCTL_DISK_PERFORMANCE, None, 0,
            C.byref(dp), C.sizeof(dp), C.byref(ret), None,
        )
        return dp if ok else None

    def _scan_disks(self) -> None:
        k32 = self._d["k32"]
        existing = {d.name for d in self.disks}
        for n in range(MAX_DISKS):
            name = f"disk{n}"
            if name in existing:
                continue
            path = f"\\\\.\\PhysicalDrive{n}"
            h = k32.CreateFileW(path, 0, FILE_SHARE_READ | FILE_SHARE_WRITE, None, OPEN_EXISTING, 0, None)
            if h == INVALID_HANDLE_VALUE or not h:
                continue
            if self._disk_perf(int(h)) is None:
                k32.CloseHandle(h)
                continue
            ids = (
                self.reg.add(f"disk.{name}.r", 1),
                self.reg.add(f"disk.{name}.w", 1),
                self.reg.add(f"disk.{name}.busy", 1),
            )
            self.disks.append(_Disk(name=name, handle=int(h), ids=ids))

    def _rescan(self) -> None:
        self._scan_disks()

    def sample(self, s: Sample) -> None:
        now_ns = util.mono_ns()
        t0 = now_ns
        rescan = (now_ns - self.last_scan) >= RESCAN_NS
        if rescan:
            self._rescan()
            self.last_scan = now_ns
        dt = (now_ns - self.prev_ns) / 1e9 if self.prev_ns != 0 else 0.0
        self.dt_s = dt

        self._sample_cpu(s)
        t1 = util.mono_ns()
        self.prof_ns[0] += t1 - t0

        if self.last_load is None or (now_ns - self.last_load) >= LOAD_NS:
            ldt = 0.0 if self.last_load is None else (now_ns - self.last_load) / 1e9
            self.last_load = now_ns
            self._sample_procs(s, ldt)
        if self.load is not None:
            s.set_f(self.id_load1, 100, self.load[0])
            s.set_f(self.id_load5, 100, self.load[1])
            s.set_f(self.id_load15, 100, self.load[2])
        t2 = util.mono_ns()
        self.prof_ns[1] += t2 - t1

        self._sample_mem(s)
        t3 = util.mono_ns()
        self.prof_ns[2] += t3 - t2

        self._sample_disks(s, dt)
        self._sample_nets(s, dt, rescan or self.prev_ns == 0)
        t4 = util.mono_ns()
        self.prof_ns[3] += t4 - t3

        if self.last_medium is None or (now_ns - self.last_medium) >= MEDIUM_NS:
            self.last_medium = now_ns
            self.mhz_last = self._cpu_mhz(max(self.ncores, 1))
        if self.mhz_last is not None:
            s.set_f(self.id_mhz, 1, self.mhz_last)
        self._sample_battery(s)
        self.fs.sample(self.reg, s, now_ns)
        t5 = util.mono_ns()
        self.prof_ns[4] += t5 - t4

        self.prev_ns = now_ns

    def _sample_cpu(self, s: Sample) -> None:
        self.busy_us = 0.0
        n = max(1, min(int(self._d["k32"].GetActiveProcessorCount(0xFFFF)), MAX_CORES))
        arr = (SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION * n)()
        ret = C.c_uint32(0)
        st = self._d["nt"].NtQuerySystemInformation(
            SystemProcessorPerformanceInformation, arr, C.sizeof(arr), C.byref(ret),
        )
        if st != 0:
            return
        sz = C.sizeof(SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION)
        n = min(int(ret.value) // sz, n)
        while len(self.core_ids) < n:
            self.core_ids.append(self.reg.add(f"c.{len(self.core_ids)}", 1))
        cur = [(arr[i].IdleTime, arr[i].KernelTime, arr[i].UserTime) for i in range(n)]
        if len(self.prev_cpu) == n:
            tot = idle = user = 0
            busy_vals: list[float] = []
            for i, ((ci, ck, cu), (pi, pk, pu)) in enumerate(zip(cur, self.prev_cpu)):
                di = max(0, ci - pi)
                dk = max(0, ck - pk)
                du = max(0, cu - pu)
                t = dk + du  # KernelTime includes IdleTime
                tot += t
                idle += min(di, t)
                user += du
                if t > 0:
                    b = 100.0 * (t - min(di, t)) / t
                    s.set_f(self.core_ids[i], 1, b)
                    busy_vals.append(b)
            if tot > 0:
                b = float(tot - idle)
                s.set_f(self.id_cpu, 10, 100.0 * b / tot)
                s.set_f(self.id_usr, 1, 100.0 * user / tot)
                s.set_f(self.id_sys, 1, 100.0 * max(0.0, b - user) / tot)
                self.busy_us = b / 10.0
            if busy_vals:
                s.set_f(self.id_cmax, 10, max(busy_vals))
                s.set(self.id_cbusy, sum(1 for v in busy_vals if v >= 50.0))
        self.ncores = n
        self.prev_cpu = cur

    def _sample_procs(self, s: Sample, dt: float) -> None:
        n = 0
        run = 0
        ag = [0, 0, 0]

        def on_proc(p: WinProc) -> None:
            nonlocal n, run
            n += 1
            run += p.runnable
            low = p.name.lower()
            if low.endswith(".exe"):
                low = low[:-4]
            k = agent_kind(low)
            if k is not None:
                ag[k] += 1

        if not scan_processes(self._proc_buf, on_proc):
            return
        s.set(self.id_procs, n)
        s.set(self.id_run, run)
        for sid, cnt in zip(self.id_ag, ag):
            s.set(sid, cnt)
        r = float(run)
        if self.load is None:
            self.load = [r, r, r]
        elif dt > 0.0:
            damp(self.load, r, dt)

    def _sample_mem(self, s: Sample) -> None:
        m = MEMORYSTATUSEX()
        m.dwLength = C.sizeof(MEMORYSTATUSEX)
        pi = PERFORMANCE_INFORMATION()
        pi.cb = C.sizeof(PERFORMANCE_INFORMATION)
        ok = bool(self._d["k32"].GlobalMemoryStatusEx(C.byref(m)))
        ok_pi = bool(self._d["get_perf"](C.byref(pi), pi.cb))
        mib = lambda b: (b + (1 << 19)) >> 20  # noqa: E731
        if ok:
            used = max(0, m.ullTotalPhys - m.ullAvailPhys)
            s.set(self.id_mtotal, mib(m.ullTotalPhys))
            s.set(self.id_mavail, mib(m.ullAvailPhys))
            s.set(self.id_mused, mib(used))
            if ok_pi:
                page = int(pi.PageSize)
                wired = int(pi.KernelNonpaged) * page
                cache = int(pi.SystemCache) * page
                s.set(self.id_mwired, mib(wired))
                s.set(self.id_mcache, mib(cache))
                s.set(self.id_mfree, mib(max(0, m.ullAvailPhys - cache)))
                s.set(self.id_mapp, mib(max(0, used - wired)))
        pf = self._pagefiles()
        if pf is not None:
            s.set(self.id_swtotal, mib(pf[0]))
            s.set(self.id_swused, mib(pf[1]))

    def _pagefiles(self) -> tuple[int, int] | None:
        ret = C.c_uint32(0)
        cbuf = (C.c_char * len(self._pf_buf)).from_buffer(self._pf_buf)
        st = self._d["nt"].NtQuerySystemInformation(
            SystemPageFileInformation, cbuf, len(self._pf_buf), C.byref(ret),
        )
        if st != 0:
            return None
        page = 4096
        total = used = off = 0
        lim = int(ret.value)
        while off + 16 <= lim:
            nxt, tot_p, use_p, _ = struct.unpack_from("<IIII", self._pf_buf, off)
            total += tot_p * page
            used += use_p * page
            if nxt == 0:
                break
            off += nxt
        return (total, used)

    def _sample_disks(self, s: Sample, dt: float) -> None:
        for d in self.disks:
            p = self._disk_perf(d.handle)
            if p is None:
                continue
            cur = (max(0, p.BytesRead), max(0, p.BytesWritten), max(0, p.IdleTime), max(0, p.QueryTime))
            if d.prev is not None and dt > 0.0:
                dr = max(0, cur[0] - d.prev[0])
                dw = max(0, cur[1] - d.prev[1])
                s.set_f(d.ids[0], 1, dr / 1024.0 / dt)
                s.set_f(d.ids[1], 1, dw / 1024.0 / dt)
                q = max(0, cur[3] - d.prev[3])
                if q > 0:
                    idle = min(max(0, cur[2] - d.prev[2]), q)
                    s.set_f(d.ids[2], 1, 100.0 * (q - idle) / q)
            d.prev = cur

    def _scan_nets(self) -> None:
        iphlp = self._d["iphlp"]
        tbl = C.c_void_p(0)
        if iphlp.GetIfTable2(C.byref(tbl)) != 0 or not tbl.value:
            return
        try:
            num = C.c_uint32.from_address(tbl.value).value
            row_sz = C.sizeof(MIB_IF_ROW2)
            # MIB_IF_TABLE2: NumEntries (u32) + 4-byte padding + Table[0]
            base = tbl.value + 8
            for i in range(num):
                if len(self.nets) >= MAX_NETS:
                    break
                r = MIB_IF_ROW2.from_address(base + i * row_sz)
                if any(n.luid == r.InterfaceLuid for n in self.nets):
                    continue
                alias = _from_wide_array(r.Alias)
                hw = bool(r.InterfaceAndOperStatusFlags & 1)
                flt = bool(r.InterfaceAndOperStatusFlags & 2)
                if alias.lower().startswith("tailscale"):
                    kind = "tailscale"
                elif not hw or flt:
                    continue
                elif r.Type == 71:
                    kind = "wifi"
                elif r.Type == 6:
                    kind = "ether"
                else:
                    continue
                name = net_name(alias)
                if any(n.name == name for n in self.nets):
                    name = f"{name}-{r.InterfaceIndex}"
                ids = (
                    self.reg.add(f"net.{name}.rx", 1),
                    self.reg.add(f"net.{name}.tx", 1),
                    self.reg.add(f"net.{name}.rx_total", 1),
                    self.reg.add(f"net.{name}.tx_total", 1),
                )
                self.nets.append(_Net(
                    luid=int(r.InterfaceLuid),
                    index=int(r.InterfaceIndex),
                    name=name,
                    kind=kind,
                    ids=ids,
                ))
        finally:
            iphlp.FreeMibTable(tbl)

    def _sample_nets(self, s: Sample, dt: float, rescan: bool) -> None:
        if rescan:
            self._scan_nets()
        iphlp = self._d["iphlp"]
        for n in self.nets:
            row = MIB_IF_ROW2()
            row.InterfaceLuid = n.luid
            n.seen = iphlp.GetIfEntry2(C.byref(row)) == 0
            if not n.seen:
                n.prev = None
                continue
            rx = int(row.InOctets)
            tx = int(row.OutOctets)
            s.set(n.ids[2], rx >> 20)
            s.set(n.ids[3], tx >> 20)
            if n.prev is not None and dt > 0.0:
                drx = max(0, rx - n.prev[0])
                dtx = max(0, tx - n.prev[1])
                s.set_f(n.ids[0], 1, drx / 1024.0 / dt)
                s.set_f(n.ids[1], 1, dtx / 1024.0 / dt)
            n.prev = (rx, tx)

    def _cpu_mhz(self, n: int) -> float | None:
        arr = (PROCESSOR_POWER_INFORMATION * n)()
        if self._d["powr"].CallNtPowerInformation(ProcessorInformation, None, 0, arr, C.sizeof(arr)) != 0:
            return None
        vals = [p.CurrentMhz for p in arr if p.CurrentMhz > 0]
        return sum(vals) / len(vals) if vals else None

    def _sample_battery(self, s: Sample) -> None:
        if self.batt_ids is None:
            return
        ps = SYSTEM_POWER_STATUS()
        if not self._d["k32"].GetSystemPowerStatus(C.byref(ps)):
            return
        if ps.BatteryLifePercent <= 100:
            s.set(self.batt_ids[0], int(ps.BatteryLifePercent))
        if ps.ACLineStatus <= 1:
            s.set(self.batt_ids[1], int(ps.ACLineStatus))
        if ps.BatteryLifeTime != 0xFFFFFFFF and ps.ACLineStatus == 0:
            s.set(self.batt_ids[2], int(ps.BatteryLifeTime // 60))

    def sensor_list(self, _out: bytearray, _s: Sample) -> None:
        return

    def info(self, out: bytearray) -> None:
        out += b"os=windows\n"
        self.fs.info(out)
        out += f"cpu={self.cpu_name}\ncores={self.ncores}\nboot={self.boot}\n".encode("utf-8", "surrogateescape")
        addrs = util._ifaddrs_v4()
        for n in self.nets:
            if not n.seen:
                continue
            out += f"if.{n.name}={n.kind}\n".encode("utf-8", "surrogateescape")
            idx_s = str(n.index)
            for ifn, ip in addrs:
                if ifn == idx_s and not ip.startswith("127."):
                    out += f"addr.{n.name}={ip}\n".encode("utf-8", "surrogateescape")
                    break

"""ctypes bindings for the macOS APIs the collector uses: mach, sysctl,
CoreFoundation, IOKit, SMC, IOReport, IOHIDEventSystem and SystemConfiguration.
All function prototypes are declared once at import."""
from __future__ import annotations

from typing import Any

import ctypes as C
from ctypes import POINTER, Structure, byref, c_char_p, c_double, c_int, c_int32, c_int64, c_long, c_uint, c_uint8, c_uint32, c_uint64, c_void_p, c_size_t

libc = C.CDLL("/usr/lib/libSystem.B.dylib", use_errno=True)
cf = C.CDLL("/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation")
iokit = C.CDLL("/System/Library/Frameworks/IOKit.framework/IOKit")


def _fn(lib: C.CDLL, name: str, res: object, *args: object) -> C._CFuncPtr:  # type: ignore[name-defined]
    f = getattr(lib, name)
    f.restype = res
    f.argtypes = list(args)
    return f


# ---------------------------------------------------------------- mach / libc

mach_host_self = _fn(libc, "mach_host_self", c_uint)
mach_task_self_ = C.c_uint.in_dll(libc, "mach_task_self_")
host_processor_info = _fn(libc, "host_processor_info", c_int, c_uint, c_int, POINTER(c_uint), POINTER(POINTER(c_int)), POINTER(c_uint))
host_statistics64 = _fn(libc, "host_statistics64", c_int, c_uint, c_int, c_void_p, POINTER(c_uint))
vm_deallocate = _fn(libc, "vm_deallocate", c_int, c_uint, c_size_t, c_size_t)
getloadavg = _fn(libc, "getloadavg", c_int, POINTER(c_double), c_int)
sysctl = _fn(libc, "sysctl", c_int, POINTER(c_int), c_uint, c_void_p, POINTER(c_size_t), c_void_p, c_size_t)
sysctlbyname = _fn(libc, "sysctlbyname", c_int, c_char_p, c_void_p, POINTER(c_size_t), c_void_p, c_size_t)
proc_listallpids = _fn(libc, "proc_listallpids", c_int, c_void_p, c_int)
proc_name = _fn(libc, "proc_name", c_int, c_int, c_void_p, c_uint32)
if_indextoname = _fn(libc, "if_indextoname", c_char_p, c_uint, c_char_p)
notify_register_check = _fn(libc, "notify_register_check", c_uint32, c_char_p, POINTER(c_int))
notify_get_state = _fn(libc, "notify_get_state", c_uint32, c_int, POINTER(c_uint64))
notify_cancel = _fn(libc, "notify_cancel", c_uint32, c_int)
dlopen = _fn(libc, "dlopen", c_void_p, c_char_p, c_int)
dlsym = _fn(libc, "dlsym", c_void_p, c_void_p, c_char_p)

proc_pid_rusage = _fn(libc, "proc_pid_rusage", c_int, c_int, c_int, c_void_p)
proc_pidinfo = _fn(libc, "proc_pidinfo", c_int, c_int, c_int, c_uint64, c_void_p, c_int)
mach_port_deallocate = _fn(libc, "mach_port_deallocate", c_int, c_uint, c_uint)


class TimebaseInfo(Structure):
    _fields_ = [("numer", c_uint32), ("denom", c_uint32)]


mach_timebase_info = _fn(libc, "mach_timebase_info", c_int, POINTER(TimebaseInfo))


def make_rusage_buf() -> Any:
    """struct rusage_info_v6: a 16-byte UUID, then u64 fields (f[k] at
    16 + 8k): 0 user_time, 1 system_time (mach absolute units), 7
    phys_footprint, 8 proc_start_abstime, 16/17 diskio bytes read/written,
    31 billed_energy, 40 energy_nj. Sized past every SDK's v6."""
    return (C.c_uint8 * (16 + 80 * 8))()


class PidList:
    """Every pid, in a buffer grown to what the kernel reports (plus slack
    for processes started meanwhile; a full buffer is grown and asked again)."""

    def __init__(self) -> None:
        self.buf = (c_int * 0)()

    def list(self) -> list[int]:
        while True:
            need = proc_listallpids(None, 0)
            want = max(need, 64) + 64
            if len(self.buf) < want:
                self.buf = (c_int * (want + want // 4))()
            n = proc_listallpids(self.buf, C.sizeof(self.buf))
            if n <= 0:
                return []
            if n < len(self.buf):
                return self.buf[:n]
            self.buf = (c_int * (len(self.buf) * 2))()


_pname = C.create_string_buffer(64)


def proc_name_of(pid: int) -> bytes:
    k = proc_name(pid, _pname, 64)
    return _pname.raw[:k] if k > 0 else b""


class BsdShortInfo(Structure):
    _fields_ = [("pid", c_uint32), ("ppid", c_uint32), ("pgid", c_uint32), ("status", c_uint32), ("comm", C.c_char * 16),
                ("flags", c_uint32), ("uid", c_uint32), ("gid", c_uint32), ("ruid", c_uint32), ("rgid", c_uint32),
                ("svuid", c_uint32), ("svgid", c_uint32), ("rfu", c_uint32)]


assert C.sizeof(BsdShortInfo) == 64
_bsi = BsdShortInfo()


def bsd_short_info(pid: int) -> tuple[int, bytes] | None:
    """(uid, comm) from PROC_PIDTBSDSHORTINFO (13)."""
    if proc_pidinfo(pid, 13, 0, byref(_bsi), 64) != 64:
        return None
    return _bsi.uid, _bsi.comm


_args_buf: Any = None


def proc_args2_raw(pid: int) -> bytes | None:
    """KERN_PROCARGS2: the argument area includes the environment, so it can
    be far over a page, and a short buffer fails the call."""
    global _args_buf
    if _args_buf is None:
        _args_buf = C.create_string_buffer(256 * 1024)
    ln = c_size_t(256 * 1024)
    mib = (c_int * 3)(1, 49, pid)
    if sysctl(mib, 3, _args_buf, byref(ln), None, 0) != 0:
        return None
    # string_at copies only what was written (.raw would copy all 256 KiB)
    return C.string_at(_args_buf, min(ln.value, 256 * 1024))


PROCESSOR_CPU_LOAD_INFO = 2
HOST_VM_INFO64 = 4


class VmStats64(Structure):
    _fields_ = [("free_count", c_uint), ("active_count", c_uint), ("inactive_count", c_uint), ("wire_count", c_uint),
                ("zero_fill_count", c_uint64), ("reactivations", c_uint64), ("pageins", c_uint64), ("pageouts", c_uint64),
                ("faults", c_uint64), ("cow_faults", c_uint64), ("lookups", c_uint64), ("hits", c_uint64), ("purges", c_uint64),
                ("purgeable_count", c_uint), ("speculative_count", c_uint), ("decompressions", c_uint64),
                ("compressions", c_uint64), ("swapins", c_uint64), ("swapouts", c_uint64), ("compressor_page_count", c_uint),
                ("throttled_count", c_uint), ("external_page_count", c_uint), ("internal_page_count", c_uint),
                ("total_uncompressed_pages_in_compressor", c_uint64)]


class XswUsage(Structure):
    _fields_ = [("total", c_uint64), ("avail", c_uint64), ("used", c_uint64), ("pagesize", c_uint32), ("encrypted", c_uint32)]


class SockAddr(Structure):
    _fields_ = [("len", c_uint8), ("family", c_uint8), ("data", c_uint8 * 14)]


class IfAddrs(Structure):
    pass


IfAddrs._fields_ = [("next", POINTER(IfAddrs)), ("name", c_char_p), ("flags", c_uint), ("addr", POINTER(SockAddr)),
                    ("netmask", POINTER(SockAddr)), ("dstaddr", POINTER(SockAddr)), ("data", c_void_p)]
getifaddrs = _fn(libc, "getifaddrs", c_int, POINTER(POINTER(IfAddrs)))
freeifaddrs = _fn(libc, "freeifaddrs", None, POINTER(IfAddrs))


def sysctl_int(name: str, ty: type = c_uint64) -> int | None:
    v = ty()
    ln = c_size_t(C.sizeof(v))
    if sysctlbyname(name.encode(), byref(v), byref(ln), None, 0) != 0:
        return None
    return int(v.value)


def sysctl_str(name: str) -> str | None:
    buf = C.create_string_buffer(256)
    ln = c_size_t(256)
    if sysctlbyname(name.encode(), buf, byref(ln), None, 0) != 0 or ln.value == 0:
        return None
    return buf.raw[: ln.value].split(b"\0", 1)[0].decode("utf-8", "replace")


# ---------------------------------------------------------------- CoreFoundation

CFRelease = _fn(cf, "CFRelease", None, c_void_p)
CFGetTypeID = _fn(cf, "CFGetTypeID", c_long, c_void_p)
_str_tid = _fn(cf, "CFStringGetTypeID", c_long)()
_num_tid = _fn(cf, "CFNumberGetTypeID", c_long)()
_dict_tid = _fn(cf, "CFDictionaryGetTypeID", c_long)()
_bool_tid = _fn(cf, "CFBooleanGetTypeID", c_long)()
CFBooleanGetValue = _fn(cf, "CFBooleanGetValue", c_uint8, c_void_p)
CFStringCreateWithCString = _fn(cf, "CFStringCreateWithCString", c_void_p, c_void_p, c_char_p, c_uint32)
CFStringGetCString = _fn(cf, "CFStringGetCString", c_uint8, c_void_p, c_char_p, c_long, c_uint32)
CFDictionaryGetValue = _fn(cf, "CFDictionaryGetValue", c_void_p, c_void_p, c_void_p)
CFDictionaryGetCount = _fn(cf, "CFDictionaryGetCount", c_long, c_void_p)
CFDictionaryCreateMutableCopy = _fn(cf, "CFDictionaryCreateMutableCopy", c_void_p, c_void_p, c_long, c_void_p)
CFDictionaryCreateMutable = _fn(cf, "CFDictionaryCreateMutable", c_void_p, c_void_p, c_long, c_void_p, c_void_p)
CFDictionarySetValue = _fn(cf, "CFDictionarySetValue", None, c_void_p, c_void_p, c_void_p)
CFArrayCreateMutable = _fn(cf, "CFArrayCreateMutable", c_void_p, c_void_p, c_long, c_void_p)
CFArrayAppendValue = _fn(cf, "CFArrayAppendValue", None, c_void_p, c_void_p)
CFArrayGetCount = _fn(cf, "CFArrayGetCount", c_long, c_void_p)
CFArrayGetValueAtIndex = _fn(cf, "CFArrayGetValueAtIndex", c_void_p, c_void_p, c_long)
CFNumberCreate = _fn(cf, "CFNumberCreate", c_void_p, c_void_p, c_long, c_void_p)
CFNumberGetValue = _fn(cf, "CFNumberGetValue", c_uint8, c_void_p, c_long, c_void_p)
kCFTypeArrayCallBacks = C.c_void_p.in_dll(cf, "kCFTypeArrayCallBacks")
kCFTypeDictionaryKeyCallBacks = C.c_void_p.in_dll(cf, "kCFTypeDictionaryKeyCallBacks")
kCFTypeDictionaryValueCallBacks = C.c_void_p.in_dll(cf, "kCFTypeDictionaryValueCallBacks")

UTF8 = 0x08000100
kCFNumberSInt32Type = 3
kCFNumberSInt64Type = 4

_sbuf = C.create_string_buffer(256)
_i64 = c_int64()


def cfstr(s: str) -> int:
    return CFStringCreateWithCString(None, s.encode(), UTF8)  # type: ignore[no-any-return]


def cf_to_str(x: int | None, size: int = 256) -> str:
    """CFString -> str ('' for null, other types or too long, as Zig's fixed buffers)."""
    if not x or CFGetTypeID(x) != _str_tid:
        return ""
    buf = _sbuf if size <= 256 else C.create_string_buffer(size)
    if CFStringGetCString(x, buf, size, UTF8) == 0:
        return ""
    return buf.value.decode("utf-8", "surrogateescape")


def cf_to_i64(x: int | None) -> int | None:
    if not x:
        return None
    t = CFGetTypeID(x)
    if t == _bool_tid:
        return int(CFBooleanGetValue(x))
    if t != _num_tid:
        return None
    if CFNumberGetValue(x, kCFNumberSInt64Type, byref(_i64)) == 0:
        return None
    return _i64.value


def dict_i64(d: int, key: int) -> int | None:
    return cf_to_i64(CFDictionaryGetValue(d, key))


def is_dict(x: int) -> bool:
    return bool(x) and CFGetTypeID(x) == _dict_tid


# ---------------------------------------------------------------- IOKit

IOServiceMatching = _fn(iokit, "IOServiceMatching", c_void_p, c_char_p)
IOServiceGetMatchingService = _fn(iokit, "IOServiceGetMatchingService", c_uint, c_uint, c_void_p)
IOServiceGetMatchingServices = _fn(iokit, "IOServiceGetMatchingServices", c_int, c_uint, c_void_p, POINTER(c_uint))
IOIteratorNext = _fn(iokit, "IOIteratorNext", c_uint, c_uint)
IOObjectRelease = _fn(iokit, "IOObjectRelease", c_int, c_uint)
IORegistryEntryCreateCFProperty = _fn(iokit, "IORegistryEntryCreateCFProperty", c_void_p, c_uint, c_void_p, c_void_p, c_uint32)
IORegistryEntrySearchCFProperty = _fn(iokit, "IORegistryEntrySearchCFProperty", c_void_p, c_uint, c_char_p, c_void_p, c_void_p, c_uint32)
IORegistryEntryGetChildEntry = _fn(iokit, "IORegistryEntryGetChildEntry", c_int, c_uint, c_char_p, POINTER(c_uint))
IORegistryEntryGetName = _fn(iokit, "IORegistryEntryGetName", c_int, c_uint, c_char_p)
IOServiceOpen = _fn(iokit, "IOServiceOpen", c_int, c_uint, c_uint, c_uint32, POINTER(c_uint))
IOServiceClose = _fn(iokit, "IOServiceClose", c_int, c_uint)
IOConnectCallStructMethod = _fn(iokit, "IOConnectCallStructMethod", c_int, c_uint, c_uint32, c_void_p, c_size_t, c_void_p, POINTER(c_size_t))


class SmcKeyData(Structure):
    _fields_ = [("key", c_uint32), ("vers", c_uint8 * 8), ("plimit", c_uint8 * 16), ("info_size", c_uint32),
                ("info_type", c_uint32), ("info_attr", c_uint8), ("_pad0", c_uint8 * 3), ("result", c_uint8),
                ("status", c_uint8), ("data8", c_uint8), ("_pad1", c_uint8), ("data32", c_uint32), ("bytes", c_uint8 * 32)]


assert C.sizeof(SmcKeyData) == 80


def fourcc(k: str) -> int:
    b = k.encode()
    return b[0] << 24 | b[1] << 16 | b[2] << 8 | b[3]


class Smc:
    def __init__(self, conn: int) -> None:
        self.conn = conn
        self._in = SmcKeyData()
        self._out = SmcKeyData()
        self._sz = c_size_t(80)

    @staticmethod
    def open() -> Smc | None:
        it = c_uint(0)
        if IOServiceGetMatchingServices(0, IOServiceMatching(b"AppleSMC"), byref(it)) != 0:
            return None
        try:
            nb = C.create_string_buffer(128)
            while True:
                o = IOIteratorNext(it.value)
                if o == 0:
                    return None
                try:
                    if IORegistryEntryGetName(o, nb) != 0 or nb.value != b"AppleSMCKeysEndpoint":
                        continue
                    conn = c_uint(0)
                    if IOServiceOpen(o, mach_task_self_.value, 0, byref(conn)) != 0:
                        return None
                    return Smc(conn.value)
                finally:
                    IOObjectRelease(o)
        finally:
            IOObjectRelease(it.value)

    def close(self) -> None:
        IOServiceClose(self.conn)

    def _call(self) -> SmcKeyData | None:
        C.memset(byref(self._out), 0, 80)
        self._sz.value = 80
        if IOConnectCallStructMethod(self.conn, 2, byref(self._in), 80, byref(self._out), byref(self._sz)) != 0:
            return None
        if self._out.result != 0:
            return None
        return self._out

    def key_info(self, key: int) -> tuple[int, int] | None:
        C.memset(byref(self._in), 0, 80)
        self._in.key = key
        self._in.data8 = 9
        out = self._call()
        return None if out is None else (out.info_size, out.info_type)

    def read_float(self, key: int, info: tuple[int, int]) -> float | None:
        if info[0] != 4 or info[1] != _FLT:
            return None
        C.memset(byref(self._in), 0, 80)
        self._in.key = key
        self._in.info_size = info[0]
        self._in.info_type = info[1]
        self._in.data8 = 5
        out = self._call()
        if out is None:
            return None
        import math
        import struct
        v = struct.unpack("<f", bytes(out.bytes[:4]))[0]
        return v if math.isfinite(v) else None


    def key_at(self, index: int) -> int | None:
        """The key at `index` (0 .. key_count), for enumeration."""
        C.memset(byref(self._in), 0, 80)
        self._in.data8 = 8
        self._in.data32 = index
        out = self._call()
        return None if out is None else out.key

    def key_count(self) -> int:
        """Number of keys ('#KEY', big-endian ui32)."""
        k = fourcc("#KEY")
        inf = self.key_info(k)
        if inf is None:
            return 0
        out = self._read(k, inf)
        if out is None:
            return 0
        b = bytes(out.bytes[:4])
        return b[0] << 24 | b[1] << 16 | b[2] << 8 | b[3]

    def _read(self, key: int, info: tuple[int, int]) -> SmcKeyData | None:
        C.memset(byref(self._in), 0, 80)
        self._in.key = key
        self._in.info_size = info[0]
        self._in.info_type = info[1]
        self._in.data8 = 5
        return self._call()

    def read_value(self, key: int, info: tuple[int, int]) -> float | None:
        """A numeric key of a known type: 'flt ', 'sp78', 'fpe2', 'ui8 ', 'ui16', 'ui32'."""
        if not numeric_type(info):
            return None
        if info[1] == _FLT:
            return self.read_float(key, info)
        out = self._read(key, info)
        if out is None:
            return None
        b = bytes(out.bytes[:4])
        t = info[1]
        if t == _SP78:
            v = b[0] << 8 | b[1]
            return float(v - 65536 if v >= 32768 else v) / 256
        if t == _FPE2:
            return float(b[0] << 8 | b[1]) / 4
        if t == _UI8:
            return float(b[0])
        if t == _UI16:
            return float(b[0] << 8 | b[1])
        if t == _UI32:
            return float(b[0] << 24 | b[1] << 16 | b[2] << 8 | b[3])
        return None


_FLT = fourcc("flt ")
_SP78 = fourcc("sp78")
_FPE2 = fourcc("fpe2")
_UI8 = fourcc("ui8 ")
_UI16 = fourcc("ui16")
_UI32 = fourcc("ui32")


def numeric_type(info: tuple[int, int]) -> bool:
    t = info[1]
    if t == _FLT or t == _UI32:
        return info[0] == 4
    if t in (_SP78, _FPE2, _UI16):
        return info[0] == 2
    if t == _UI8:
        return info[0] == 1
    return False


# ---------------------------------------------------------------- dlopen'd private APIs

def _sym(h: int, name: str, res: object, *args: object) -> C._CFuncPtr | None:  # type: ignore[name-defined]
    p = dlsym(h, name.encode())
    if not p:
        return None
    return C.CFUNCTYPE(res, *args)(p)  # type: ignore[arg-type]


class IOReport:
    def __getattr__(self, name: str) -> Any:  # ctypes functions set in __init__
        raise AttributeError(name)

    def __init__(self) -> None:
        h = dlopen(b"/usr/lib/libIOReport.dylib", 1)
        if not h:
            raise OSError("no IOReport")
        V = c_void_p
        spec: dict[str, tuple[Any, ...]] = {
            "copyChannelsInGroup": ("IOReportCopyChannelsInGroup", V, V, V, c_uint64, c_uint64, c_uint64),
            "mergeChannels": ("IOReportMergeChannels", None, V, V, V),
            "createSubscription": ("IOReportCreateSubscription", V, V, V, POINTER(c_void_p), c_uint64, V),
            "createSamples": ("IOReportCreateSamples", V, V, V, V),
            "createSamplesDelta": ("IOReportCreateSamplesDelta", V, V, V, V),
            "channelGetGroup": ("IOReportChannelGetGroup", V, V),
            "channelGetChannelName": ("IOReportChannelGetChannelName", V, V),
            "channelGetUnitLabel": ("IOReportChannelGetUnitLabel", V, V),
            "simpleGetIntegerValue": ("IOReportSimpleGetIntegerValue", c_int64, V, c_int32),
            "stateGetCount": ("IOReportStateGetCount", c_int32, V),
            "stateGetNameForIndex": ("IOReportStateGetNameForIndex", V, V, c_int32),
            "stateGetResidency": ("IOReportStateGetResidency", c_int64, V, c_int32),
        }
        for attr, (sym, res, *args) in spec.items():
            f = _sym(h, sym, res, *args)
            if f is None:
                raise OSError(sym)
            setattr(self, attr, f)


class Hid:
    def __getattr__(self, name: str) -> Any:  # ctypes functions set in __init__
        raise AttributeError(name)

    def __init__(self) -> None:
        h = dlopen(b"/System/Library/Frameworks/IOKit.framework/IOKit", 1)
        V = c_void_p
        spec: dict[str, tuple[Any, ...]] = {
            "clientCreate": ("IOHIDEventSystemClientCreate", V, V),
            "setMatching": ("IOHIDEventSystemClientSetMatching", c_int, V, V),
            "copyServices": ("IOHIDEventSystemClientCopyServices", V, V),
            "serviceCopyProperty": ("IOHIDServiceClientCopyProperty", V, V, V),
            "serviceCopyEvent": ("IOHIDServiceClientCopyEvent", V, V, c_int64, c_int32, c_int64),
            "eventGetFloatValue": ("IOHIDEventGetFloatValue", c_double, V, c_int32),
        }
        for attr, (sym, res, *args) in spec.items():
            f = _sym(h, sym, res, *args) if h else None
            if f is None:
                raise OSError(sym)
            setattr(self, attr, f)


class SC:
    def __init__(self) -> None:
        h = dlopen(b"/System/Library/Frameworks/SystemConfiguration.framework/SystemConfiguration", 1)
        V = c_void_p
        self.copyAll = _sym(h, "SCNetworkInterfaceCopyAll", V) if h else None
        self.getBSDName = _sym(h, "SCNetworkInterfaceGetBSDName", V, V) if h else None
        self.getType = _sym(h, "SCNetworkInterfaceGetInterfaceType", V, V) if h else None
        if not (self.copyAll and self.getBSDName and self.getType):
            raise OSError("no SystemConfiguration")

// darwin.zig: macOS FFI. Mach host statistics, sysctl, libproc, notify,
// CoreFoundation and IOKit (P/Invoke), plus private IOReport /
// IOHIDEventSystem / SystemConfiguration symbols resolved at run time
// (NativeLibrary.Load + TryGetExport -> unmanaged function pointers, as Zig's
// dlopen/dlsym). Every signature is blittable (pointers, ints, nint) so the
// NativeAOT build needs no marshalling.
using System;
using System.Buffers.Binary;
using System.Runtime.InteropServices;

namespace Vitals;

public static unsafe partial class Darwin
{
    const string LibC = "libc"; // libSystem on macOS
    const string CF = "/System/Library/Frameworks/CoreFoundation.framework/CoreFoundation";
    const string IOKitPath = "/System/Library/Frameworks/IOKit.framework/IOKit";

    // ------------------------------------------------------------ Mach, sysctl, libproc

    [LibraryImport(LibC, EntryPoint = "mach_host_self")] public static partial uint MachHostSelf();
    [LibraryImport(LibC, EntryPoint = "mach_task_self")] public static partial uint MachTaskSelf();
    [LibraryImport(LibC, EntryPoint = "host_processor_info")] public static partial int HostProcessorInfo(uint host, int flavor, uint* outCount, int** info, uint* infoCount);
    [LibraryImport(LibC, EntryPoint = "host_statistics64")] public static partial int HostStatistics64(uint host, int flavor, void* info, uint* count);
    [LibraryImport(LibC, EntryPoint = "vm_deallocate")] public static partial int VmDeallocate(uint task, nuint addr, nuint size);
    [LibraryImport(LibC, EntryPoint = "mach_port_deallocate")] public static partial int MachPortDeallocate(uint task, uint name);
    [LibraryImport(LibC, EntryPoint = "getloadavg")] public static partial int Getloadavg(double* loads, int n);
    [LibraryImport(LibC, EntryPoint = "sysctl")] public static partial int Sysctl(int* name, uint namelen, void* oldp, nuint* oldlenp, void* newp, nuint newlen);
    [LibraryImport(LibC, EntryPoint = "sysctlbyname")] public static partial int Sysctlbyname(byte* name, void* oldp, nuint* oldlenp, void* newp, nuint newlen);
    [LibraryImport(LibC, EntryPoint = "proc_listallpids")] public static partial int ProcListallpids(void* buf, int size);
    [LibraryImport(LibC, EntryPoint = "proc_name")] public static partial int ProcName(int pid, byte* buf, uint size);
    [LibraryImport(LibC, EntryPoint = "proc_pid_rusage")] public static partial int ProcPidRusage(int pid, int flavor, RusageV6* buf);
    [LibraryImport(LibC, EntryPoint = "proc_pidinfo")] public static partial int ProcPidinfo(int pid, int flavor, ulong arg, void* buf, int size);
    [LibraryImport(LibC, EntryPoint = "mach_timebase_info")] public static partial int MachTimebaseInfo(TimebaseInfo* info);

    [StructLayout(LayoutKind.Sequential)]
    public struct TimebaseInfo { public uint Numer; public uint Denom; }

    /// struct rusage_info_v6 (sys/resource.h): a 16-byte UUID, then u64 fields.
    /// `F[k]` is the k-th u64: 0 user_time, 1 system_time (mach absolute units),
    /// 7 phys_footprint, 8 proc_start_abstime, 16/17 diskio bytes read/written,
    /// 31 billed_energy, 40 energy_nj. Sized past every SDK's v6 so a newer
    /// kernel's longer struct never overruns it.
    [StructLayout(LayoutKind.Sequential)]
    public struct RusageV6
    {
        public fixed byte Uuid[16];
        public fixed ulong F[80];
    }

    /// struct proc_bsdshortinfo (PROC_PIDTBSDSHORTINFO = 13), 64 bytes.
    [StructLayout(LayoutKind.Sequential)]
    public struct BsdShortInfo
    {
        public uint Pid, Ppid, Pgid, Status;
        public fixed byte Comm[16];
        public uint Flags, Uid, Gid, Ruid, Rgid, Svuid, Svgid, Rfu;
    }

    /// Every pid, in a buffer grown to what the kernel reports (plus slack for
    /// processes started meanwhile; a full buffer is grown and asked again).
    /// `buf` is kept by the caller between calls (Zig's ArrayList); the
    /// result is the number of pids at its start.
    public static int ListAllPids(ref int[] buf)
    {
        while (true)
        {
            int need = ProcListallpids(null, 0);
            int want = Math.Max(need, 64) + 64;
            if (buf.Length < want) buf = new int[want + want / 4];
            int n;
            fixed (int* p = buf) n = ProcListallpids(p, buf.Length * sizeof(int));
            if (n <= 0) return 0;
            if (n < buf.Length) return n;
            Array.Resize(ref buf, buf.Length * 2);
        }
    }

    [LibraryImport(LibC, EntryPoint = "if_indextoname")] public static partial byte* IfIndextoname(uint index, byte* name);
    [LibraryImport(LibC, EntryPoint = "notify_register_check")] public static partial uint NotifyRegisterCheck(byte* name, int* token);
    [LibraryImport(LibC, EntryPoint = "notify_get_state")] public static partial uint NotifyGetState(int token, ulong* state);
    [LibraryImport(LibC, EntryPoint = "notify_cancel")] public static partial uint NotifyCancel(int token);

    [StructLayout(LayoutKind.Sequential)]
    public struct SockAddr { public byte Len; public byte Family; public fixed byte Data[14]; }

    [StructLayout(LayoutKind.Sequential)]
    public struct IfAddrs
    {
        public IfAddrs* Next;
        public byte* Name;
        public uint Flags;
        public SockAddr* Addr;
        public SockAddr* Netmask;
        public SockAddr* Dstaddr;
        public void* Data;
    }
    [LibraryImport(LibC, EntryPoint = "getifaddrs")] public static partial int Getifaddrs(IfAddrs** ifap);
    [LibraryImport(LibC, EntryPoint = "freeifaddrs")] public static partial void Freeifaddrs(IfAddrs* ifa);
    public const byte AF_INET = 2;

    public const int PROCESSOR_CPU_LOAD_INFO = 2;
    public const int HOST_VM_INFO64 = 4;

    [StructLayout(LayoutKind.Sequential)]
    public struct VmStats64
    {
        public uint FreeCount, ActiveCount, InactiveCount, WireCount;
        public ulong ZeroFillCount, Reactivations, Pageins, Pageouts, Faults, CowFaults, Lookups, Hits, Purges;
        public uint PurgeableCount, SpeculativeCount;
        public ulong Decompressions, Compressions, Swapins, Swapouts;
        public uint CompressorPageCount, ThrottledCount, ExternalPageCount, InternalPageCount;
        public ulong TotalUncompressedPagesInCompressor;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct XswUsage
    {
        public ulong Total, Avail, Used;
        public uint Pagesize, Encrypted;
    }

    /// sysctlInt(u32/u64, name): the value, or null.
    public static ulong? SysctlU64(string name)
    {
        ulong v = 0;
        nuint len = 8;
        fixed (byte* n = Libc.Z(name))
            if (Sysctlbyname(n, &v, &len, null, 0) != 0) return null;
        return v;
    }

    public static uint? SysctlU32(string name)
    {
        uint v = 0;
        nuint len = 4;
        fixed (byte* n = Libc.Z(name))
            if (Sysctlbyname(n, &v, &len, null, 0) != 0) return null;
        return v;
    }

    /// sysctlStr: the string value read into a `cap`-byte buffer (cut at the
    /// first NUL), or null when the call fails or returns nothing.
    public static string? SysctlStr(string name, int cap)
    {
        var buf = new byte[cap];
        nuint len = (nuint)cap;
        fixed (byte* n = Libc.Z(name))
        fixed (byte* b = buf)
            if (Sysctlbyname(n, b, &len, null, 0) != 0 || len == 0) return null;
        return SliceTo(buf, (int)len);
    }

    static string SliceTo(byte[] buf, int len)
    {
        int z = Array.IndexOf(buf, (byte)0, 0, len);
        return B.FromBytes(buf, 0, z < 0 ? len : z);
    }

    // ------------------------------------------------------------ CoreFoundation

    [LibraryImport(CF, EntryPoint = "CFRelease")] public static partial void CFRelease(nint cf);
    [LibraryImport(CF, EntryPoint = "CFRetain")] public static partial nint CFRetain(nint cf);
    [LibraryImport(CF, EntryPoint = "CFGetTypeID")] public static partial nuint CFGetTypeID(nint cf);
    [LibraryImport(CF, EntryPoint = "CFStringGetTypeID")] public static partial nuint CFStringGetTypeID();
    [LibraryImport(CF, EntryPoint = "CFNumberGetTypeID")] public static partial nuint CFNumberGetTypeID();
    [LibraryImport(CF, EntryPoint = "CFDictionaryGetTypeID")] public static partial nuint CFDictionaryGetTypeID();
    [LibraryImport(CF, EntryPoint = "CFBooleanGetTypeID")] public static partial nuint CFBooleanGetTypeID();
    [LibraryImport(CF, EntryPoint = "CFBooleanGetValue")] public static partial byte CFBooleanGetValue(nint b);
    [LibraryImport(CF, EntryPoint = "CFStringCreateWithCString")] public static partial nint CFStringCreateWithCString(nint alloc, byte* s, uint enc);
    [LibraryImport(CF, EntryPoint = "CFStringGetCString")] public static partial byte CFStringGetCString(nint s, byte* buf, nint size, uint enc);
    [LibraryImport(CF, EntryPoint = "CFDictionaryGetValue")] public static partial nint CFDictionaryGetValue(nint d, nint key);
    [LibraryImport(CF, EntryPoint = "CFDictionaryGetCount")] public static partial nint CFDictionaryGetCount(nint d);
    [LibraryImport(CF, EntryPoint = "CFDictionaryCreateMutableCopy")] public static partial nint CFDictionaryCreateMutableCopy(nint alloc, nint cap, nint d);
    [LibraryImport(CF, EntryPoint = "CFDictionaryCreateMutable")] public static partial nint CFDictionaryCreateMutable(nint alloc, nint cap, nint kcb, nint vcb);
    [LibraryImport(CF, EntryPoint = "CFDictionarySetValue")] public static partial void CFDictionarySetValue(nint d, nint key, nint value);
    [LibraryImport(CF, EntryPoint = "CFArrayCreateMutable")] public static partial nint CFArrayCreateMutable(nint alloc, nint cap, nint cb);
    [LibraryImport(CF, EntryPoint = "CFArrayAppendValue")] public static partial void CFArrayAppendValue(nint a, nint v);
    [LibraryImport(CF, EntryPoint = "CFArrayGetCount")] public static partial nint CFArrayGetCount(nint a);
    [LibraryImport(CF, EntryPoint = "CFArrayGetValueAtIndex")] public static partial nint CFArrayGetValueAtIndex(nint a, nint i);
    [LibraryImport(CF, EntryPoint = "CFNumberCreate")] public static partial nint CFNumberCreate(nint alloc, nint ty, void* v);
    [LibraryImport(CF, EntryPoint = "CFNumberGetValue")] public static partial byte CFNumberGetValue(nint n, nint ty, void* v);

    // The callback structs are exported variables: their addresses.
    static nint cfLib;
    static nint CfExport(string name)
    {
        if (cfLib == 0) cfLib = NativeLibrary.Load(CF);
        return NativeLibrary.GetExport(cfLib, name);
    }
    public static nint KCFTypeArrayCallBacks => CfExport("kCFTypeArrayCallBacks");
    public static nint KCFTypeDictionaryKeyCallBacks => CfExport("kCFTypeDictionaryKeyCallBacks");
    public static nint KCFTypeDictionaryValueCallBacks => CfExport("kCFTypeDictionaryValueCallBacks");

    public const uint Utf8 = 0x08000100;
    public const nint kCFNumberSInt32Type = 3;
    public const nint kCFNumberSInt64Type = 4;
    public const nint kCFNumberDoubleType = 13;

    /// A CFString made from a byte string (the caller releases it; Zig's
    /// "constants" are released in Mac.deinit).
    public static nint Cfstr(string s)
    {
        fixed (byte* p = Libc.Z(s)) return CFStringCreateWithCString(0, p, Utf8);
    }

    /// A CFString as a byte string, through a `cap`-byte buffer as Zig's
    /// cfToStr: "" when it is not a string or does not fit.
    public static string CfToStr(nint s, int cap)
    {
        if (s == 0) return "";
        if (CFGetTypeID(s) != CFStringGetTypeID()) return "";
        byte* buf = stackalloc byte[cap];
        if (CFStringGetCString(s, buf, cap, Utf8) == 0) return "";
        int n = 0;
        while (n < cap && buf[n] != 0) n++;
        return B.FromBytes(new ReadOnlySpan<byte>(buf, n));
    }

    public static long? CfToI64(nint v)
    {
        if (v == 0) return null;
        nuint t = CFGetTypeID(v);
        if (t == CFBooleanGetTypeID()) return CFBooleanGetValue(v);
        if (t != CFNumberGetTypeID()) return null;
        long o = 0;
        if (CFNumberGetValue(v, kCFNumberSInt64Type, &o) == 0) return null;
        return o;
    }

    public static long? DictI64(nint d, nint key) => CfToI64(CFDictionaryGetValue(d, key));

    // ------------------------------------------------------------ IOKit

    [LibraryImport(IOKitPath, EntryPoint = "IOServiceMatching")] public static partial nint IOServiceMatching(byte* name);
    [LibraryImport(IOKitPath, EntryPoint = "IOServiceGetMatchingService")] public static partial uint IOServiceGetMatchingService(uint main, nint matching);
    [LibraryImport(IOKitPath, EntryPoint = "IOServiceGetMatchingServices")] public static partial int IOServiceGetMatchingServices(uint main, nint matching, uint* it);
    [LibraryImport(IOKitPath, EntryPoint = "IOIteratorNext")] public static partial uint IOIteratorNext(uint it);
    [LibraryImport(IOKitPath, EntryPoint = "IOObjectRelease")] public static partial int IOObjectRelease(uint o);
    [LibraryImport(IOKitPath, EntryPoint = "IORegistryEntryCreateCFProperty")] public static partial nint IORegistryEntryCreateCFProperty(uint e, nint key, nint alloc, uint opts);
    [LibraryImport(IOKitPath, EntryPoint = "IORegistryEntrySearchCFProperty")] public static partial nint IORegistryEntrySearchCFProperty(uint e, byte* plane, nint key, nint alloc, uint opts);
    [LibraryImport(IOKitPath, EntryPoint = "IORegistryEntryGetChildEntry")] public static partial int IORegistryEntryGetChildEntry(uint e, byte* plane, uint* child);
    [LibraryImport(IOKitPath, EntryPoint = "IORegistryEntryGetName")] public static partial int IORegistryEntryGetName(uint e, byte* name);
    [LibraryImport(IOKitPath, EntryPoint = "IOServiceOpen")] public static partial int IOServiceOpen(uint svc, uint task, uint ty, uint* conn);
    [LibraryImport(IOKitPath, EntryPoint = "IOServiceClose")] public static partial int IOServiceClose(uint conn);
    [LibraryImport(IOKitPath, EntryPoint = "IOConnectCallStructMethod")] public static partial int IOConnectCallStructMethod(uint conn, uint sel, void* input, nuint inSize, void* output, nuint* outSize);

    /// IOServiceMatching with a byte-string class name.
    public static nint IOServiceMatching(string name)
    {
        fixed (byte* p = Libc.Z(name)) return IOServiceMatching(p);
    }

    // ------------------------------------------------------------ SMC
    // AppleSMC user client (no root needed), as used by macmon: open the
    // "AppleSMCKeysEndpoint" service and call selector 2 with SMCKeyData_t.

    /// SMCKeyData_t, 80 bytes (Zig's extern struct, field for field).
    [StructLayout(LayoutKind.Sequential, Size = 80)]
    public struct SmcKeyData
    {
        public uint Key;
        public fixed byte Vers[8]; // major, minor, build, reserved, u16 release, 2 pad
        public fixed byte Plimit[16];
        public uint InfoSize;
        public uint InfoType;
        public byte InfoAttr;
        public fixed byte Pad0[3];
        public byte Result;
        public byte Status;
        public byte Data8;
        public byte Pad1;
        public uint Data32;
        public fixed byte Bytes[32];
    }

    public static uint Fourcc(string k) => (uint)k[0] << 24 | (uint)k[1] << 16 | (uint)k[2] << 8 | k[3];

    public sealed class Smc
    {
        public uint Conn;

        public static Smc? Open()
        {
            uint it = 0;
            if (IOServiceGetMatchingServices(0, IOServiceMatching("AppleSMC"), &it) != 0) return null;
            try
            {
                byte* nb = stackalloc byte[128];
                while (true)
                {
                    uint o = IOIteratorNext(it);
                    if (o == 0) return null;
                    try
                    {
                        if (IORegistryEntryGetName(o, nb) != 0) continue;
                        int n = 0;
                        while (n < 128 && nb[n] != 0) n++;
                        if (B.FromBytes(new ReadOnlySpan<byte>(nb, n)) != "AppleSMCKeysEndpoint") continue;
                        uint conn = 0;
                        if (IOServiceOpen(o, MachTaskSelf(), 0, &conn) != 0) return null;
                        return new Smc { Conn = conn };
                    }
                    finally { IOObjectRelease(o); }
                }
            }
            finally { IOObjectRelease(it); }
        }

        public void Close() => IOServiceClose(Conn);

        bool Call(SmcKeyData input, out SmcKeyData output)
        {
            SmcKeyData o = default;
            nuint sz = (nuint)sizeof(SmcKeyData);
            int r = IOConnectCallStructMethod(Conn, 2, &input, (nuint)sizeof(SmcKeyData), &o, &sz);
            output = o;
            return r == 0 && o.Result == 0;
        }

        /// Key info (size, type) for `key`, or null if the key does not exist.
        public (uint, uint)? KeyInfo(uint key)
        {
            var i = new SmcKeyData { Key = key, Data8 = 9 };
            if (!Call(i, out var o)) return null;
            return (o.InfoSize, o.InfoType);
        }

        /// The key at `index` (0 .. keyCount), for enumeration.
        public uint? KeyAt(uint index)
        {
            var i = new SmcKeyData { Data8 = 8, Data32 = index };
            if (!Call(i, out var o)) return null;
            return o.Key;
        }

        /// Number of keys ('#KEY', big-endian ui32).
        public uint KeyCount()
        {
            if (KeyInfo(Fourcc("#KEY")) is not (uint sz, uint ty)) return 0;
            var i = new SmcKeyData { Key = Fourcc("#KEY"), InfoSize = sz, InfoType = ty, Data8 = 5 };
            if (!Call(i, out var o)) return 0;
            return BinaryPrimitives.ReadUInt32BigEndian(new ReadOnlySpan<byte>(o.Bytes, 4));
        }

        /// Read a numeric key of a known type: 'flt ' (Apple Silicon), 'sp78'
        /// (Intel temperatures), 'fpe2' (Intel fans), 'ui8 '/'ui16'/'ui32'.
        public double? ReadValue(uint key, (uint, uint) info)
        {
            if (!NumericType(info)) return null;
            if (info.Item2 == Fourcc("flt ")) return ReadFloat(key, info) is float f ? (double)f : null;
            var i = new SmcKeyData { Key = key, InfoSize = info.Item1, InfoType = info.Item2, Data8 = 5 };
            if (!Call(i, out var o)) return null;
            var b = new ReadOnlySpan<byte>(o.Bytes, 32);
            uint t = info.Item2;
            if (t == Fourcc("sp78")) return (double)BinaryPrimitives.ReadInt16BigEndian(b) / 256;
            if (t == Fourcc("fpe2")) return (double)BinaryPrimitives.ReadUInt16BigEndian(b) / 4;
            if (t == Fourcc("ui8 ")) return b[0];
            if (t == Fourcc("ui16")) return BinaryPrimitives.ReadUInt16BigEndian(b);
            if (t == Fourcc("ui32")) return BinaryPrimitives.ReadUInt32BigEndian(b);
            return null;
        }

        public static bool NumericType((uint, uint) info)
        {
            uint t = info.Item2;
            if (t == Fourcc("flt ")) return info.Item1 == 4;
            if (t == Fourcc("sp78") || t == Fourcc("fpe2") || t == Fourcc("ui16")) return info.Item1 == 2;
            if (t == Fourcc("ui8 ")) return info.Item1 == 1;
            if (t == Fourcc("ui32")) return info.Item1 == 4;
            return false;
        }

        /// Read a 'flt ' key (little-endian f32). `info` comes from KeyInfo.
        public float? ReadFloat(uint key, (uint, uint) info)
        {
            if (info.Item1 != 4 || info.Item2 != Fourcc("flt ")) return null;
            var i = new SmcKeyData { Key = key, InfoSize = info.Item1, InfoType = info.Item2, Data8 = 5 };
            if (!Call(i, out var o)) return null;
            float v = BitConverter.Int32BitsToSingle(BinaryPrimitives.ReadInt32LittleEndian(new ReadOnlySpan<byte>(o.Bytes, 4)));
            return float.IsFinite(v) ? v : null;
        }
    }

    // ------------------------------------------------------------ private (dlsym)

    static nint Dlopen(string path) => NativeLibrary.TryLoad(path, out nint h) ? h : 0;
    static nint Dlsym(nint h, string name) => NativeLibrary.TryGetExport(h, name, out nint p) ? p : 0;

    public sealed class IOReport
    {
        public delegate* unmanaged<nint, nint, ulong, ulong, ulong, nint> CopyChannelsInGroup;
        public delegate* unmanaged<nint, nint, nint, void> MergeChannels;
        public delegate* unmanaged<nint, nint, nint*, ulong, nint, nint> CreateSubscription;
        public delegate* unmanaged<nint, nint, nint, nint> CreateSamples;
        public delegate* unmanaged<nint, nint, nint, nint> CreateSamplesDelta;
        public delegate* unmanaged<nint, nint> ChannelGetGroup;
        public delegate* unmanaged<nint, nint> ChannelGetSubGroup;
        public delegate* unmanaged<nint, nint> ChannelGetChannelName;
        public delegate* unmanaged<nint, nint> ChannelGetUnitLabel;
        public delegate* unmanaged<nint, int, long> SimpleGetIntegerValue;
        public delegate* unmanaged<nint, int> StateGetCount;
        public delegate* unmanaged<nint, int, nint> StateGetNameForIndex;
        public delegate* unmanaged<nint, int, long> StateGetResidency;

        public static IOReport? Load()
        {
            nint h = Dlopen("/usr/lib/libIOReport.dylib");
            if (h == 0) return null;
            var p = new nint[13];
            string[] names = {
                "IOReportCopyChannelsInGroup", "IOReportMergeChannels", "IOReportCreateSubscription",
                "IOReportCreateSamples", "IOReportCreateSamplesDelta", "IOReportChannelGetGroup",
                "IOReportChannelGetSubGroup", "IOReportChannelGetChannelName", "IOReportChannelGetUnitLabel",
                "IOReportSimpleGetIntegerValue", "IOReportStateGetCount", "IOReportStateGetNameForIndex",
                "IOReportStateGetResidency",
            };
            for (int i = 0; i < names.Length; i++)
            {
                p[i] = Dlsym(h, names[i]);
                if (p[i] == 0) return null;
            }
            return new IOReport
            {
                CopyChannelsInGroup = (delegate* unmanaged<nint, nint, ulong, ulong, ulong, nint>)p[0],
                MergeChannels = (delegate* unmanaged<nint, nint, nint, void>)p[1],
                CreateSubscription = (delegate* unmanaged<nint, nint, nint*, ulong, nint, nint>)p[2],
                CreateSamples = (delegate* unmanaged<nint, nint, nint, nint>)p[3],
                CreateSamplesDelta = (delegate* unmanaged<nint, nint, nint, nint>)p[4],
                ChannelGetGroup = (delegate* unmanaged<nint, nint>)p[5],
                ChannelGetSubGroup = (delegate* unmanaged<nint, nint>)p[6],
                ChannelGetChannelName = (delegate* unmanaged<nint, nint>)p[7],
                ChannelGetUnitLabel = (delegate* unmanaged<nint, nint>)p[8],
                SimpleGetIntegerValue = (delegate* unmanaged<nint, int, long>)p[9],
                StateGetCount = (delegate* unmanaged<nint, int>)p[10],
                StateGetNameForIndex = (delegate* unmanaged<nint, int, nint>)p[11],
                StateGetResidency = (delegate* unmanaged<nint, int, long>)p[12],
            };
        }
    }

    public sealed class Hid
    {
        public delegate* unmanaged<nint, nint> ClientCreate;
        public delegate* unmanaged<nint, nint, int> SetMatching;
        public delegate* unmanaged<nint, nint> CopyServices;
        public delegate* unmanaged<nint, nint, nint> ServiceCopyProperty;
        public delegate* unmanaged<nint, long, int, long, nint> ServiceCopyEvent;
        public delegate* unmanaged<nint, int, double> EventGetFloatValue;

        public static Hid? Load()
        {
            nint h = Dlopen(IOKitPath);
            if (h == 0) return null;
            string[] names = {
                "IOHIDEventSystemClientCreate", "IOHIDEventSystemClientSetMatching",
                "IOHIDEventSystemClientCopyServices", "IOHIDServiceClientCopyProperty",
                "IOHIDServiceClientCopyEvent", "IOHIDEventGetFloatValue",
            };
            var p = new nint[names.Length];
            for (int i = 0; i < names.Length; i++)
            {
                p[i] = Dlsym(h, names[i]);
                if (p[i] == 0) return null;
            }
            return new Hid
            {
                ClientCreate = (delegate* unmanaged<nint, nint>)p[0],
                SetMatching = (delegate* unmanaged<nint, nint, int>)p[1],
                CopyServices = (delegate* unmanaged<nint, nint>)p[2],
                ServiceCopyProperty = (delegate* unmanaged<nint, nint, nint>)p[3],
                ServiceCopyEvent = (delegate* unmanaged<nint, long, int, long, nint>)p[4],
                EventGetFloatValue = (delegate* unmanaged<nint, int, double>)p[5],
            };
        }
    }

    public sealed class SC
    {
        public delegate* unmanaged<nint> CopyAll;
        public delegate* unmanaged<nint, nint> GetBSDName;
        public delegate* unmanaged<nint, nint> GetType_;

        public static SC? Load()
        {
            nint h = Dlopen("/System/Library/Frameworks/SystemConfiguration.framework/SystemConfiguration");
            if (h == 0) return null;
            nint a = Dlsym(h, "SCNetworkInterfaceCopyAll");
            if (a == 0) return null;
            nint b = Dlsym(h, "SCNetworkInterfaceGetBSDName");
            if (b == 0) return null;
            nint c = Dlsym(h, "SCNetworkInterfaceGetInterfaceType");
            if (c == 0) return null;
            return new SC
            {
                CopyAll = (delegate* unmanaged<nint>)a,
                GetBSDName = (delegate* unmanaged<nint, nint>)b,
                GetType_ = (delegate* unmanaged<nint, nint>)c,
            };
        }
    }
}

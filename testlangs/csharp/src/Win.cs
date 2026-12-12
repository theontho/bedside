// Windows Win32 and Native API P/Invoke (source-generated [LibraryImport],
// NativeAOT-compatible), clocks, process enumeration, registry, IPv4, and
// VT console helpers. Modeled on src/win/ in the Rust bedside implementation.
using System;
using System.Collections.Generic;
using System.Net.Sockets;
using System.Runtime.InteropServices;
using System.Threading;

namespace Vitals;

public static unsafe partial class Win
{
    public const nint INVALID_HANDLE_VALUE = -1;

    // ------------------------------------------------------------ structs

    [StructLayout(LayoutKind.Sequential)]
    public struct FILETIME
    {
        public uint Lo;
        public uint Hi;
        public readonly ulong U64 => ((ulong)Hi << 32) | Lo;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct MEMORYSTATUSEX
    {
        public uint dwLength;
        public uint dwMemoryLoad;
        public ulong ullTotalPhys;
        public ulong ullAvailPhys;
        public ulong ullTotalPageFile;
        public ulong ullAvailPageFile;
        public ulong ullTotalVirtual;
        public ulong ullAvailVirtual;
        public ulong ullAvailExtendedVirtual;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct PERFORMANCE_INFORMATION
    {
        public uint cb;
        public nuint CommitTotal;
        public nuint CommitLimit;
        public nuint CommitPeak;
        public nuint PhysicalTotal;
        public nuint PhysicalAvailable;
        public nuint SystemCache;
        public nuint KernelTotal;
        public nuint KernelPaged;
        public nuint KernelNonpaged;
        public nuint PageSize;
        public uint HandleCount;
        public uint ProcessCount;
        public uint ThreadCount;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct PROCESS_MEMORY_COUNTERS_EX
    {
        public uint cb;
        public uint PageFaultCount;
        public nuint PeakWorkingSetSize;
        public nuint WorkingSetSize;
        public nuint QuotaPeakPagedPoolUsage;
        public nuint QuotaPagedPoolUsage;
        public nuint QuotaPeakNonPagedPoolUsage;
        public nuint QuotaNonPagedPoolUsage;
        public nuint PagefileUsage;
        public nuint PeakPagefileUsage;
        public nuint PrivateUsage;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION
    {
        public long IdleTime;
        public long KernelTime;
        public long UserTime;
        public long DpcTime;
        public long InterruptTime;
        public uint InterruptCount;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct UNICODE_STRING
    {
        public ushort Length;
        public ushort MaximumLength;
        public char* Buffer;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct SYSTEM_PROCESS_INFORMATION
    {
        public uint NextEntryOffset;
        public uint NumberOfThreads;
        public long WorkingSetPrivateSize;
        public uint HardFaultCount;
        public uint NumberOfThreadsHighWatermark;
        public ulong CycleTime;
        public long CreateTime;
        public long UserTime;
        public long KernelTime;
        public UNICODE_STRING ImageName;
        public int BasePriority;
        public nuint UniqueProcessId;
        public nuint InheritedFromUniqueProcessId;
        public uint HandleCount;
        public uint SessionId;
        public nuint UniqueProcessKey;
        public nuint PeakVirtualSize;
        public nuint VirtualSize;
        public uint PageFaultCount;
        public nuint PeakWorkingSetSize;
        public nuint WorkingSetSize;
        public nuint QuotaPeakPagedPoolUsage;
        public nuint QuotaPagedPoolUsage;
        public nuint QuotaPeakNonPagedPoolUsage;
        public nuint QuotaNonPagedPoolUsage;
        public nuint PagefileUsage;
        public nuint PeakPagefileUsage;
        public nuint PrivatePageCount;
        public long ReadOperationCount;
        public long WriteOperationCount;
        public long OtherOperationCount;
        public long ReadTransferCount;
        public long WriteTransferCount;
        public long OtherTransferCount;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct SYSTEM_THREAD_INFORMATION
    {
        public long KernelTime;
        public long UserTime;
        public long CreateTime;
        public uint WaitTime;
        public void* StartAddress;
        public nuint UniqueProcess;
        public nuint UniqueThread;
        public int Priority;
        public int BasePriority;
        public uint ContextSwitches;
        public uint ThreadState;
        public uint WaitReason;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct PROCESSOR_POWER_INFORMATION
    {
        public uint Number;
        public uint MaxMhz;
        public uint CurrentMhz;
        public uint MhzLimit;
        public uint MaxIdleState;
        public uint CurrentIdleState;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct SYSTEM_POWER_STATUS
    {
        public byte ACLineStatus;
        public byte BatteryFlag;
        public byte BatteryLifePercent;
        public byte SystemStatusFlag;
        public uint BatteryLifeTime;
        public uint BatteryFullLifeTime;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct WIN_GUID
    {
        public uint d1;
        public ushort d2;
        public ushort d3;
        public fixed byte d4[8];
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct MIB_IF_ROW2
    {
        public ulong InterfaceLuid;
        public uint InterfaceIndex;
        public WIN_GUID InterfaceGuid;
        public fixed char Alias[257];
        public fixed char Description[257];
        public uint PhysicalAddressLength;
        public fixed byte PhysicalAddress[32];
        public fixed byte PermanentPhysicalAddress[32];
        public uint Mtu;
        public uint Type;
        public uint TunnelType;
        public uint MediaType;
        public uint PhysicalMediumType;
        public uint AccessType;
        public uint DirectionType;
        public byte InterfaceAndOperStatusFlags;
        public uint OperStatus;
        public uint AdminStatus;
        public uint MediaConnectState;
        public WIN_GUID NetworkGuid;
        public uint ConnectionType;
        public ulong TransmitLinkSpeed;
        public ulong ReceiveLinkSpeed;
        public ulong InOctets;
        public ulong InUcastPkts;
        public ulong InNUcastPkts;
        public ulong InDiscards;
        public ulong InErrors;
        public ulong InUnknownProtos;
        public ulong InUcastOctets;
        public ulong InMulticastOctets;
        public ulong InBroadcastOctets;
        public ulong OutOctets;
        public ulong OutUcastPkts;
        public ulong OutNUcastPkts;
        public ulong OutDiscards;
        public ulong OutErrors;
        public ulong OutUcastOctets;
        public ulong OutMulticastOctets;
        public ulong OutBroadcastOctets;
        public ulong OutQLen;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct MIB_IF_TABLE2
    {
        public uint NumEntries;
        public MIB_IF_ROW2 FirstRow;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct MIB_IPADDRROW
    {
        public uint dwAddr;
        public uint dwIndex;
        public uint dwMask;
        public uint dwBCastAddr;
        public uint dwReasmSize;
        public ushort unused1;
        public ushort wType;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct DISK_PERFORMANCE
    {
        public long BytesRead;
        public long BytesWritten;
        public long ReadTime;
        public long WriteTime;
        public long IdleTime;
        public uint ReadCount;
        public uint WriteCount;
        public uint QueueDepth;
        public uint SplitCount;
        public long QueryTime;
        public uint StorageDeviceNumber;
        public fixed char StorageManagerName[8];
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct COORD
    {
        public short X;
        public short Y;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct SMALL_RECT
    {
        public short Left;
        public short Top;
        public short Right;
        public short Bottom;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct CONSOLE_SCREEN_BUFFER_INFO
    {
        public COORD dwSize;
        public COORD dwCursorPosition;
        public ushort wAttributes;
        public SMALL_RECT srWindow;
        public COORD dwMaximumWindowSize;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct INPUT_RECORD
    {
        public ushort EventType;
        public int bKeyDown;
        public ushort wRepeatCount;
        public ushort wVirtualKeyCode;
        public ushort wVirtualScanCode;
        public ushort UnicodeChar;
        public uint dwControlKeyState;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct OVERLAPPED
    {
        public nuint Internal;
        public nuint InternalHigh;
        public uint Offset;
        public uint OffsetHigh;
        public nint hEvent;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct SECURITY_ATTRIBUTES
    {
        public uint nLength;
        public void* lpSecurityDescriptor;
        public int bInheritHandle;
    }

    [StructLayout(LayoutKind.Sequential)]
    public struct WSAPOLLFD
    {
        public nint fd;
        public short events;
        public short revents;
    }

    // ------------------------------------------------------------ constants

    public const uint SystemProcessInformation = 5;
    public const uint SystemProcessorPerformanceInformation = 8;
    public const uint SystemPageFileInformation = 18;
    public const uint ProcessCommandLineInformation = 60;
    public const int STATUS_INFO_LENGTH_MISMATCH = unchecked((int)0xC0000004);
    public const uint ProcessorInformation = 11;
    public const uint IOCTL_DISK_PERFORMANCE = 0x00070020;

    public const ushort KEY_EVENT = 1;
    public const ushort WINDOW_BUFFER_SIZE_EVENT = 4;

    public const uint STD_INPUT_HANDLE = unchecked((uint)-10);
    public const uint STD_OUTPUT_HANDLE = unchecked((uint)-11);
    public const uint STD_ERROR_HANDLE = unchecked((uint)-12);

    public const uint ENABLE_PROCESSED_INPUT = 0x1;
    public const uint ENABLE_WINDOW_INPUT = 0x8;
    public const uint ENABLE_EXTENDED_FLAGS = 0x80;
    public const uint ENABLE_VIRTUAL_TERMINAL_INPUT = 0x200;
    public const uint ENABLE_PROCESSED_OUTPUT = 0x1;
    public const uint ENABLE_VIRTUAL_TERMINAL_PROCESSING = 0x4;
    public const uint DISABLE_NEWLINE_AUTO_RETURN = 0x8;
    public const uint CP_UTF8 = 65001;

    public const uint PROCESS_QUERY_LIMITED_INFORMATION = 0x1000;
    public const uint TOKEN_QUERY = 0x0008;
    public const uint TokenUser = 1;

    public const uint GENERIC_READ = 0x80000000;
    public const uint GENERIC_WRITE = 0x40000000;
    public const uint FILE_APPEND_DATA = 0x0004;
    public const uint FILE_SHARE_READ = 1;
    public const uint FILE_SHARE_WRITE = 2;
    public const uint FILE_SHARE_DELETE = 4;
    public const uint CREATE_NEW = 1;
    public const uint CREATE_ALWAYS = 2;
    public const uint OPEN_EXISTING = 3;
    public const uint OPEN_ALWAYS = 4;
    public const uint TRUNCATE_EXISTING = 5;
    public const uint FILE_ATTRIBUTE_NORMAL = 0x80;
    public const uint FILE_FLAG_OVERLAPPED = 0x40000000;
    public const uint FILE_FLAG_FIRST_PIPE_INSTANCE = 0x00080000;
    public const uint LOCKFILE_FAIL_IMMEDIATELY = 0x1;
    public const uint LOCKFILE_EXCLUSIVE_LOCK = 0x2;

    public const uint PIPE_ACCESS_DUPLEX = 3;
    public const uint PIPE_TYPE_BYTE = 0;
    public const uint PIPE_REJECT_REMOTE_CLIENTS = 8;
    public const uint PIPE_UNLIMITED_INSTANCES = 255;
    public const uint SECURITY_SQOS_PRESENT = 0x00100000;
    public const uint SECURITY_IDENTIFICATION = 0x00010000;

    public const uint ERROR_FILE_NOT_FOUND = 2;
    public const uint ERROR_PATH_NOT_FOUND = 3;
    public const uint ERROR_ACCESS_DENIED = 5;
    public const uint ERROR_LOCK_VIOLATION = 33;
    public const uint ERROR_FILE_EXISTS = 80;
    public const uint ERROR_BROKEN_PIPE = 109;
    public const uint ERROR_ALREADY_EXISTS = 183;
    public const uint ERROR_PIPE_BUSY = 231;
    public const uint ERROR_PIPE_CONNECTED = 535;
    public const uint ERROR_IO_PENDING = 997;

    public const uint WAIT_OBJECT_0 = 0;
    public const uint INFINITE = 0xFFFFFFFF;
    public const uint SE_KERNEL_OBJECT = 6;
    public const uint OWNER_SECURITY_INFORMATION = 1;
    public const uint SDDL_REVISION_1 = 1;

    public const uint DRIVE_FIXED = 3;
    public static readonly nint HKEY_LOCAL_MACHINE = unchecked((nint)0x80000002u);
    public const uint RRF_RT_REG_SZ = 0x2;
    public const uint ComputerNameDnsHostname = 1;

    public const short WSA_POLLIN = 0x0100 | 0x0200; // POLLRDNORM | POLLRDBAND
    public const short WSA_POLLOUT = 0x0010;
    public const short WSA_POLLERR = 0x0001;
    public const short WSA_POLLHUP = 0x0002;
    public const short WSA_POLLNVAL = 0x0004;

    // ------------------------------------------------------------ P/Invoke

    [LibraryImport("kernel32.dll")] public static partial uint GetLastError();
    [LibraryImport("kernel32.dll")] public static partial int CloseHandle(nint h);
    [LibraryImport("kernel32.dll")] public static partial int QueryPerformanceCounter(long* c);
    [LibraryImport("kernel32.dll")] public static partial int QueryPerformanceFrequency(long* f);
    [LibraryImport("kernel32.dll")] public static partial ulong GetTickCount64();
    [LibraryImport("kernel32.dll")] public static partial nint GetCurrentThread();
    [LibraryImport("kernel32.dll")] public static partial nint GetCurrentProcess();
    [LibraryImport("kernel32.dll")] public static partial void* LocalFree(void* p);
    [LibraryImport("kernel32.dll")] public static partial int GetThreadTimes(nint h, FILETIME* c, FILETIME* e, FILETIME* k, FILETIME* u);
    [LibraryImport("kernel32.dll")] public static partial int GetProcessTimes(nint h, FILETIME* c, FILETIME* e, FILETIME* k, FILETIME* u);
    [LibraryImport("kernel32.dll")] public static partial int GlobalMemoryStatusEx(MEMORYSTATUSEX* m);
    [LibraryImport("kernel32.dll")] public static partial int K32GetPerformanceInfo(PERFORMANCE_INFORMATION* p, uint cb);
    [LibraryImport("kernel32.dll")] public static partial int K32GetProcessMemoryInfo(nint h, PROCESS_MEMORY_COUNTERS_EX* p, uint cb);
    [LibraryImport("kernel32.dll")] public static partial uint GetActiveProcessorCount(ushort group);
    [LibraryImport("kernel32.dll")] public static partial int GetComputerNameExW(uint kind, char* buf, uint* n);
    [LibraryImport("kernel32.dll")] public static partial nint OpenProcess(uint access, int inherit, uint pid);
    [LibraryImport("kernel32.dll")] public static partial int GetSystemPowerStatus(SYSTEM_POWER_STATUS* s);
    [LibraryImport("kernel32.dll")] public static partial uint GetLogicalDriveStringsW(uint n, char* buf);
    [LibraryImport("kernel32.dll")] public static partial uint GetDriveTypeW(char* root);
    [LibraryImport("kernel32.dll")] public static partial int GetDiskFreeSpaceExW(char* root, ulong* avail, ulong* total, ulong* free);
    [LibraryImport("kernel32.dll")] public static partial int GetVolumeInformationW(char* root, char* name, uint nameN, uint* serial, uint* maxComp, uint* flags, char* fs, uint fsN);
    [LibraryImport("kernel32.dll", SetLastError = true)] public static partial nint CreateFileW(char* name, uint access, uint share, void* sa, uint disp, uint flags, nint tmpl);
    [LibraryImport("kernel32.dll", SetLastError = true)] public static partial int ReadFile(nint h, byte* buf, uint n, uint* read, OVERLAPPED* ov);
    [LibraryImport("kernel32.dll", SetLastError = true)] public static partial int WriteFile(nint h, byte* buf, uint n, uint* written, OVERLAPPED* ov);
    [LibraryImport("kernel32.dll", SetLastError = true)] public static partial int FlushFileBuffers(nint h);
    [LibraryImport("kernel32.dll", SetLastError = true)] public static partial int SetFilePointerEx(nint h, long dist, long* newPos, uint moveMethod);
    [LibraryImport("kernel32.dll", SetLastError = true)] public static partial int SetEndOfFile(nint h);
    [LibraryImport("kernel32.dll", SetLastError = true)] public static partial int LockFileEx(nint h, uint flags, uint reserved, uint low, uint high, OVERLAPPED* ov);
    [LibraryImport("kernel32.dll", SetLastError = true)] public static partial int UnlockFileEx(nint h, uint reserved, uint low, uint high, OVERLAPPED* ov);
    [LibraryImport("kernel32.dll", SetLastError = true)] public static partial int DeviceIoControl(nint h, uint code, void* inb, uint inN, void* outb, uint outN, uint* ret, void* ov);
    [LibraryImport("kernel32.dll")] public static partial nint GetStdHandle(uint which);
    [LibraryImport("kernel32.dll")] public static partial int GetConsoleMode(nint h, uint* mode);
    [LibraryImport("kernel32.dll")] public static partial int SetConsoleMode(nint h, uint mode);
    [LibraryImport("kernel32.dll")] public static partial int GetConsoleScreenBufferInfo(nint h, CONSOLE_SCREEN_BUFFER_INFO* info);
    [LibraryImport("kernel32.dll")] public static partial int ReadConsoleInputW(nint h, INPUT_RECORD* buf, uint n, uint* read);
    [LibraryImport("kernel32.dll")] public static partial uint GetConsoleOutputCP();
    [LibraryImport("kernel32.dll")] public static partial int SetConsoleOutputCP(uint cp);
    [LibraryImport("kernel32.dll")] public static partial uint GetConsoleTitleW(char* buf, uint n);
    [LibraryImport("kernel32.dll")] public static partial int SetConsoleTitleW(char* title);
    [LibraryImport("kernel32.dll", SetLastError = true)] public static partial nint CreateNamedPipeW(char* name, uint openMode, uint pipeMode, uint max, uint outN, uint inN, uint timeout, SECURITY_ATTRIBUTES* sa);
    [LibraryImport("kernel32.dll", SetLastError = true)] public static partial int ConnectNamedPipe(nint h, OVERLAPPED* ov);
    [LibraryImport("kernel32.dll", SetLastError = true)] public static partial int WaitNamedPipeW(char* name, uint ms);
    [LibraryImport("kernel32.dll", SetLastError = true)] public static partial int GetOverlappedResult(nint h, OVERLAPPED* ov, uint* n, int wait);
    [LibraryImport("kernel32.dll", SetLastError = true)] public static partial nint CreateEventW(void* sa, int manual, int initial, char* name);
    [LibraryImport("kernel32.dll")] public static partial int SetEvent(nint h);
    [LibraryImport("kernel32.dll")] public static partial uint WaitForSingleObject(nint h, uint ms);
    [LibraryImport("kernel32.dll")] public static partial uint WaitForMultipleObjects(uint n, nint* hs, int all, uint ms);
    [LibraryImport("kernel32.dll")] public static partial int CancelIoEx(nint h, OVERLAPPED* ov);

    [LibraryImport("advapi32.dll")] public static partial int RegGetValueW(nint key, char* sub, char* value, uint flags, uint* ty, void* data, uint* n);
    [LibraryImport("advapi32.dll")] public static partial int OpenProcessToken(nint h, uint access, nint* token);
    [LibraryImport("advapi32.dll")] public static partial int GetTokenInformation(nint t, uint cls, void* buf, uint n, uint* ret);
    [LibraryImport("advapi32.dll")] public static partial int ConvertSidToStringSidW(void* sid, char** s);
    [LibraryImport("advapi32.dll")] public static partial uint GetLengthSid(void* sid);
    [LibraryImport("advapi32.dll")] public static partial int LookupAccountSidW(char* sys, void* sid, char* name, uint* nameN, char* dom, uint* domN, uint* use);
    [LibraryImport("advapi32.dll")] public static partial int ConvertStringSecurityDescriptorToSecurityDescriptorW(char* s, uint rev, void** sd, uint* len);
    [LibraryImport("advapi32.dll")] public static partial uint GetSecurityInfo(nint h, uint kind, uint info, void** owner, void** group, void** dacl, void** sacl, void** sd);

    [LibraryImport("ntdll.dll")] public static partial int NtQuerySystemInformation(uint cls, void* buf, uint n, uint* ret);
    [LibraryImport("ntdll.dll")] public static partial int NtQueryInformationProcess(nint h, uint cls, void* buf, uint n, uint* ret);

    [LibraryImport("powrprof.dll")] public static partial int CallNtPowerInformation(uint level, void* inb, uint inN, void* outb, uint outN);

    [LibraryImport("iphlpapi.dll")] public static partial uint GetIfEntry2(MIB_IF_ROW2* row);
    [LibraryImport("iphlpapi.dll")] public static partial uint GetIfTable2(MIB_IF_TABLE2** t);
    [LibraryImport("iphlpapi.dll")] public static partial void FreeMibTable(void* p);
    [LibraryImport("iphlpapi.dll")] public static partial uint GetIpAddrTable(byte* t, uint* n, int order);

    [LibraryImport("ws2_32.dll")] public static partial int WSAPoll(WSAPOLLFD* fds, uint n, int timeout);
}

public static unsafe partial class Win
{
    static long qpcFreq;

    public static ulong MonoNs()
    {
        long f = Volatile.Read(ref qpcFreq);
        if (f == 0)
        {
            QueryPerformanceFrequency(&f);
            if (f < 1) f = 1;
            Volatile.Write(ref qpcFreq, f);
        }
        long c = 0;
        QueryPerformanceCounter(&c);
        return (ulong)((Int128)c * 1_000_000_000 / f);
    }

    public static ulong ThreadCpuNs()
    {
        FILETIME a, b, k, u;
        GetThreadTimes(GetCurrentThread(), &a, &b, &k, &u);
        return unchecked((k.U64 + u.U64) * 100UL);
    }

    /// (userUs, sysUs, peakWorkingSetKib)
    public static (long userUs, long sysUs, long peakRssKib) Rusage()
    {
        FILETIME a, b, k, u;
        GetProcessTimes(GetCurrentProcess(), &a, &b, &k, &u);
        PROCESS_MEMORY_COUNTERS_EX m = default;
        m.cb = (uint)sizeof(PROCESS_MEMORY_COUNTERS_EX);
        K32GetProcessMemoryInfo(GetCurrentProcess(), &m, m.cb);
        return ((long)(u.U64 / 10UL), (long)(k.U64 / 10UL), (long)((ulong)m.PeakWorkingSetSize / 1024UL));
    }

    public static string FromWide(char* w, int maxLen)
    {
        int n = 0;
        while (n < maxLen && w[n] != '\0') n++;
        return new string(w, 0, n);
    }

    public static string Hostname()
    {
        char* buf = stackalloc char[256];
        uint n = 256;
        string s;
        if (GetComputerNameExW(ComputerNameDnsHostname, buf, &n) != 0 && n > 0)
            s = new string(buf, 0, (int)n);
        else
            s = Environment.MachineName;
        if (string.IsNullOrEmpty(s)) return "localhost";
        int dot = s.IndexOf('.');
        return B.FromUtf16(dot >= 0 ? s.Substring(0, dot) : s);
    }

    public static List<(string idx, string ip)> Ipv4Addrs()
    {
        var list = new List<(string, string)>();
        uint n = 0;
        GetIpAddrTable(null, &n, 0);
        if (n == 0) return list;
        var buf = new byte[n + 8];
        fixed (byte* p = buf)
        {
            if (GetIpAddrTable(p, &n, 0) != 0) return list;
            uint count = *(uint*)p;
            if (4 + (ulong)count * (ulong)sizeof(MIB_IPADDRROW) > (ulong)buf.Length) return list;
            var rows = (MIB_IPADDRROW*)(p + 4);
            for (uint i = 0; i < count; i++)
            {
                uint a = rows[i].dwAddr;
                string ip = $"{a & 0xFF}.{(a >> 8) & 0xFF}.{(a >> 16) & 0xFF}.{(a >> 24) & 0xFF}";
                list.Add((rows[i].dwIndex.ToString(System.Globalization.CultureInfo.InvariantCulture), ip));
            }
        }
        return list;
    }

    public static string? RegString(string subKey, string valueName)
    {
        char* buf = stackalloc char[512];
        uint n = 512 * 2;
        fixed (char* k = subKey)
        fixed (char* v = valueName)
        {
            if (RegGetValueW(HKEY_LOCAL_MACHINE, k, v, RRF_RT_REG_SZ, null, buf, &n) != 0) return null;
        }
        return FromWide(buf, 512).Trim();
    }

    static string? cachedMySid;

    public static string? MySid()
    {
        if (cachedMySid != null) return cachedMySid;
        ulong* buf = stackalloc ulong[64];
        void* sid = TokenUserOf(GetCurrentProcess(), buf);
        if (sid == null) return null;
        string? s = SidString(sid);
        if (s != null) cachedMySid = s;
        return s;
    }

    public static void* TokenUserOf(nint proc, ulong* buf64)
    {
        nint tok = 0;
        if (OpenProcessToken(proc, TOKEN_QUERY, &tok) == 0) return null;
        try
        {
            uint n = 0;
            if (GetTokenInformation(tok, TokenUser, buf64, 512, &n) == 0) return null;
            return (void*)(nuint)buf64[0];
        }
        finally { CloseHandle(tok); }
    }

    public static string? SidString(void* sid)
    {
        char* s = null;
        if (ConvertSidToStringSidW(sid, &s) == 0 || s == null) return null;
        try
        {
            int n = 0;
            while (s[n] != '\0') n++;
            return new string(s, 0, n);
        }
        finally { LocalFree(s); }
    }

    static readonly object userCacheLock = new();
    static readonly Dictionary<string, string> userCache = new();

    public static string? UserOf(uint pid)
    {
        nint p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if (p == 0) return null;
        try
        {
            ulong* buf = stackalloc ulong[64];
            void* sid = TokenUserOf(p, buf);
            if (sid == null) return null;
            string? key = SidString(sid);
            if (key == null) return null;
            lock (userCacheLock)
            {
                if (userCache.TryGetValue(key, out var cached)) return cached;
            }
            char* name = stackalloc char[128];
            char* dom = stackalloc char[128];
            uint nn = 128, dn = 128, use = 0;
            if (LookupAccountSidW(null, sid, name, &nn, dom, &dn, &use) == 0) return null;
            string res = B.FromUtf16(FromWide(name, 128));
            lock (userCacheLock)
            {
                if (userCache.Count >= 64) userCache.Clear();
                userCache[key] = res;
            }
            return res;
        }
        finally { CloseHandle(p); }
    }

    public static string? CommandLine(uint pid, ref ulong[] scratch)
    {
        nint p = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if (p == 0) return null;
        try
        {
            if (scratch.Length < 512) scratch = new ulong[512];
            for (int tries = 0; tries < 3; tries++)
            {
                uint ret = 0;
                uint bytes = (uint)(scratch.Length * 8);
                int st;
                fixed (ulong* bp = scratch)
                    st = NtQueryInformationProcess(p, ProcessCommandLineInformation, bp, bytes, &ret);
                if (st == STATUS_INFO_LENGTH_MISMATCH || unchecked((uint)st) == 0x80000005u || unchecked((uint)st) == 0xC0000023u)
                {
                    scratch = new ulong[(int)((ret + 7) / 8) + 8];
                    continue;
                }
                if (st != 0) return null;
                fixed (ulong* bp = scratch)
                {
                    var us = *(UNICODE_STRING*)bp;
                    if (us.Buffer == null || us.Length == 0) return "";
                    return B.FromUtf16(new string(us.Buffer, 0, us.Length / 2));
                }
            }
            return null;
        }
        finally { CloseHandle(p); }
    }

    public struct WinProc
    {
        public uint Pid;
        public uint Ppid;
        public string Name;
        public ulong Start;
        public ulong CpuNs;
        public ulong Mem;
        public ulong Rd;
        public ulong Wr;
        public uint Threads;
        public uint Handles;
        public char State;
        public uint Runnable;
    }

    public static bool ScanProcs(ref ulong[] buf, Action<WinProc> onProc)
    {
        if (buf.Length == 0) buf = new ulong[64 * 1024];
        bool ok = false;
        for (int tries = 0; tries < 5; tries++)
        {
            uint ret = 0;
            int st;
            fixed (ulong* p = buf)
                st = NtQuerySystemInformation(SystemProcessInformation, p, (uint)(buf.Length * 8), &ret);
            if (st == STATUS_INFO_LENGTH_MISMATCH)
            {
                long want = Math.Max((long)ret, (long)buf.Length * 8) * 5 / 4;
                buf = new ulong[(int)((want + 7) / 8)];
                continue;
            }
            ok = st == 0;
            break;
        }
        if (!ok) return false;
        int total = buf.Length * 8;
        int spSize = sizeof(SYSTEM_PROCESS_INFORMATION);
        int stSize = sizeof(SYSTEM_THREAD_INFORMATION);
        fixed (ulong* bp = buf)
        {
            byte* b = (byte*)bp;
            int off = 0;
            while (off + spSize <= total)
            {
                var e = *(SYSTEM_PROCESS_INFORMATION*)(b + off);
                uint pid = (uint)e.UniqueProcessId;
                if (pid != 0)
                {
                    string name = e.ImageName.Buffer == null || e.ImageName.Length == 0
                        ? ""
                        : new string(e.ImageName.Buffer, 0, e.ImageName.Length / 2);
                    char state = 'S';
                    uint runnable = 0;
                    int nt = (int)e.NumberOfThreads;
                    int t0 = off + spSize;
                    if (nt > 0 && t0 + (long)nt * stSize <= total)
                    {
                        int suspended = 0;
                        for (int k = 0; k < nt; k++)
                        {
                            var th = *(SYSTEM_THREAD_INFORMATION*)(b + t0 + k * stSize);
                            if (th.ThreadState == 1 || th.ThreadState == 2 || th.ThreadState == 7)
                            {
                                state = 'R';
                                runnable++;
                            }
                            else if (th.ThreadState == 5 && th.WaitReason == 5)
                            {
                                suspended++;
                            }
                        }
                        if (state != 'R' && suspended == nt) state = 'T';
                    }
                    onProc(new WinProc
                    {
                        Pid = pid,
                        Ppid = (uint)e.InheritedFromUniqueProcessId,
                        Name = name,
                        Start = unchecked((ulong)e.CreateTime),
                        CpuNs = unchecked(((ulong)e.UserTime + (ulong)e.KernelTime) * 100UL),
                        Mem = unchecked((ulong)e.WorkingSetPrivateSize),
                        Rd = unchecked((ulong)e.ReadTransferCount),
                        Wr = unchecked((ulong)e.WriteTransferCount),
                        Threads = e.NumberOfThreads,
                        Handles = e.HandleCount,
                        State = state,
                        Runnable = runnable,
                    });
                }
                if (e.NextEntryOffset == 0) break;
                off += (int)e.NextEntryOffset;
            }
        }
        return true;
    }

    // ------------------------------------------------------------ VT console

    public static class Console
    {
        static uint savedIn = uint.MaxValue;
        static uint savedOut = uint.MaxValue;
        static uint savedCp;
        static string? savedTitle;

        static nint StdHandle(int fd) => fd switch
        {
            0 => GetStdHandle(STD_INPUT_HANDLE),
            1 => GetStdHandle(STD_OUTPUT_HANDLE),
            2 => GetStdHandle(STD_ERROR_HANDLE),
            _ => 0,
        };

        public static bool IsTty(int fd)
        {
            nint h = StdHandle(fd);
            if (h == 0 || h == INVALID_HANDLE_VALUE) return false;
            uint m = 0;
            return GetConsoleMode(h, &m) != 0;
        }

        public static bool EnableVtOutput()
        {
            nint h = GetStdHandle(STD_OUTPUT_HANDLE);
            uint m = 0;
            if (GetConsoleMode(h, &m) == 0) return false;
            return SetConsoleMode(h, m | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0;
        }

        public static void Enter()
        {
            nint hi = GetStdHandle(STD_INPUT_HANDLE);
            uint m = 0;
            if (GetConsoleMode(hi, &m) != 0)
            {
                Interlocked.CompareExchange(ref savedIn, m, uint.MaxValue);
                uint raw = ENABLE_VIRTUAL_TERMINAL_INPUT | ENABLE_WINDOW_INPUT | ENABLE_PROCESSED_INPUT | ENABLE_EXTENDED_FLAGS;
                SetConsoleMode(hi, raw);
            }
            nint ho = GetStdHandle(STD_OUTPUT_HANDLE);
            if (GetConsoleMode(ho, &m) != 0)
            {
                Interlocked.CompareExchange(ref savedOut, m, uint.MaxValue);
                SetConsoleMode(ho, m | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING | DISABLE_NEWLINE_AUTO_RETURN);
                uint cp = GetConsoleOutputCP();
                if (cp != CP_UTF8)
                {
                    savedCp = cp;
                    SetConsoleOutputCP(CP_UTF8);
                }
                if (savedTitle == null)
                {
                    char* tb = stackalloc char[1024];
                    uint tn = GetConsoleTitleW(tb, 1024);
                    savedTitle = new string(tb, 0, (int)Math.Min(tn, 1023u));
                    fixed (char* nt = "vitals-cs") SetConsoleTitleW(nt);
                }
            }
        }

        public static void Leave()
        {
            uint mi = Interlocked.Exchange(ref savedIn, uint.MaxValue);
            if (mi != uint.MaxValue) SetConsoleMode(GetStdHandle(STD_INPUT_HANDLE), mi);
            uint mo = Interlocked.Exchange(ref savedOut, uint.MaxValue);
            if (mo != uint.MaxValue) SetConsoleMode(GetStdHandle(STD_OUTPUT_HANDLE), mo);
            uint cp = Interlocked.Exchange(ref savedCp, 0);
            if (cp != 0) SetConsoleOutputCP(cp);
            string? oldTitle = Interlocked.Exchange(ref savedTitle, null);
            if (oldTitle != null)
            {
                fixed (char* ot = oldTitle) SetConsoleTitleW(ot);
            }
        }

        public static int[]? Size()
        {
            CONSOLE_SCREEN_BUFFER_INFO info = default;
            if (GetConsoleScreenBufferInfo(GetStdHandle(STD_OUTPUT_HANDLE), &info) == 0) return null;
            int w = info.srWindow.Right - info.srWindow.Left + 1;
            int h = info.srWindow.Bottom - info.srWindow.Top + 1;
            return w > 0 && h > 0 ? new int[] { w, h } : null;
        }

        public static void SpawnReader(int keysWriteFd, int wakeWriteFd)
        {
            var t = new Thread(() =>
            {
                try
                {
                    nint hi = GetStdHandle(STD_INPUT_HANDLE);
                    uint m = 0;
                    if (GetConsoleMode(hi, &m) == 0)
                    {
                        var buf = new byte[256];
                        while (true)
                        {
                            uint n = 0;
                            fixed (byte* p = buf)
                                if (ReadFile(hi, p, (uint)buf.Length, &n, null) == 0 || n == 0) return;
                            try { Sys.WriteAll(keysWriteFd, buf.AsSpan(0, (int)n)); } catch { return; }
                        }
                    }
                    var recs = new INPUT_RECORD[64];
                    var outBuf = new List<byte>(256);
                    ushort high = 0;
                    byte[] utf8 = new byte[4];
                    byte[] wakeByte = { (byte)'r' };
                    while (true)
                    {
                        uint n = 0;
                        fixed (INPUT_RECORD* rp = recs)
                            if (ReadConsoleInputW(hi, rp, (uint)recs.Length, &n) == 0) return;
                        outBuf.Clear();
                        bool resized = false;
                        for (int i = 0; i < (int)n; i++)
                        {
                            var r = recs[i];
                            if (r.EventType == KEY_EVENT && r.bKeyDown != 0 && r.UnicodeChar != 0)
                            {
                                ushort c = r.UnicodeChar;
                                int cp;
                                if (c >= 0xD800 && c < 0xDC00)
                                {
                                    high = c;
                                    continue;
                                }
                                if (c >= 0xDC00 && c < 0xE000 && high != 0)
                                {
                                    cp = 0x10000 + ((high - 0xD800) << 10) + (c - 0xDC00);
                                    high = 0;
                                }
                                else
                                {
                                    high = 0;
                                    cp = c;
                                }
                                int ulen = Term.Utf8Encode(cp, utf8, 0);
                                int rep = Math.Max((int)r.wRepeatCount, 1);
                                for (int k = 0; k < rep; k++)
                                    for (int j = 0; j < ulen; j++) outBuf.Add(utf8[j]);
                            }
                            else if (r.EventType == WINDOW_BUFFER_SIZE_EVENT)
                            {
                                resized = true;
                            }
                        }
                        if (outBuf.Count > 0)
                        {
                            try { Sys.WriteAll(keysWriteFd, CollectionsMarshal.AsSpan(outBuf)); }
                            catch { return; }
                        }
                        if (resized && wakeWriteFd >= 0)
                        {
                            try { Sys.WriteAll(wakeWriteFd, wakeByte); } catch { }
                        }
                    }
                }
                catch { }
                finally { Sys.Close(keysWriteFd); }
            });
            t.IsBackground = true;
            t.Name = "console-input";
            t.Start();
        }
    }
}

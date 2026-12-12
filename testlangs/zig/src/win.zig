//! Native Windows Win32 / NT / Winsock2 FFI, named-pipe local IPC (bridged to
//! loopback TCP sockets for WSAPoll), VT console support, and process scanning.
//! Modeled on bedside's src/win/*.rs.
const std = @import("std");
const builtin = @import("builtin");
const w = std.os.windows;

pub const HANDLE = w.HANDLE;
pub const INVALID_HANDLE_VALUE = w.INVALID_HANDLE_VALUE;
pub const BOOL = i32;
pub const DWORD = u32;
pub const WORD = u16;
pub const SOCKET = usize;
pub const INVALID_SOCKET: SOCKET = ~@as(SOCKET, 0);
pub const HKEY = *anyopaque;

// ------------------------------------------------------------------ structs

pub const FILETIME = extern struct {
    lo: u32 = 0,
    hi: u32 = 0,
    pub fn toU64(ft: FILETIME) u64 {
        return (@as(u64, ft.hi) << 32) | ft.lo;
    }
};

pub const MEMORYSTATUSEX = extern struct {
    dwLength: u32 = @sizeOf(MEMORYSTATUSEX),
    dwMemoryLoad: u32 = 0,
    ullTotalPhys: u64 = 0,
    ullAvailPhys: u64 = 0,
    ullTotalPageFile: u64 = 0,
    ullAvailPageFile: u64 = 0,
    ullTotalVirtual: u64 = 0,
    ullAvailVirtual: u64 = 0,
    ullAvailExtendedVirtual: u64 = 0,
};

pub const PERFORMANCE_INFORMATION = extern struct {
    cb: u32 = @sizeOf(PERFORMANCE_INFORMATION),
    CommitTotal: usize = 0,
    CommitLimit: usize = 0,
    CommitPeak: usize = 0,
    PhysicalTotal: usize = 0,
    PhysicalAvailable: usize = 0,
    SystemCache: usize = 0,
    KernelTotal: usize = 0,
    KernelPaged: usize = 0,
    KernelNonpaged: usize = 0,
    PageSize: usize = 0,
    HandleCount: u32 = 0,
    ProcessCount: u32 = 0,
    ThreadCount: u32 = 0,
};

pub const PROCESS_MEMORY_COUNTERS_EX = extern struct {
    cb: u32 = @sizeOf(PROCESS_MEMORY_COUNTERS_EX),
    PageFaultCount: u32 = 0,
    PeakWorkingSetSize: usize = 0,
    WorkingSetSize: usize = 0,
    QuotaPeakPagedPoolUsage: usize = 0,
    QuotaPagedPoolUsage: usize = 0,
    QuotaPeakNonPagedPoolUsage: usize = 0,
    QuotaNonPagedPoolUsage: usize = 0,
    PagefileUsage: usize = 0,
    PeakPagefileUsage: usize = 0,
    PrivateUsage: usize = 0,
};

pub const SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION = extern struct {
    IdleTime: i64 = 0,
    KernelTime: i64 = 0,
    UserTime: i64 = 0,
    DpcTime: i64 = 0,
    InterruptTime: i64 = 0,
    InterruptCount: u32 = 0,
};

pub const UNICODE_STRING = extern struct {
    Length: u16 = 0,
    MaximumLength: u16 = 0,
    Buffer: ?[*]u16 = null,
};

pub const SYSTEM_PROCESS_INFORMATION = extern struct {
    NextEntryOffset: u32,
    NumberOfThreads: u32,
    WorkingSetPrivateSize: i64,
    HardFaultCount: u32,
    NumberOfThreadsHighWatermark: u32,
    CycleTime: u64,
    CreateTime: i64,
    UserTime: i64,
    KernelTime: i64,
    ImageName: UNICODE_STRING,
    BasePriority: i32,
    UniqueProcessId: usize,
    InheritedFromUniqueProcessId: usize,
    HandleCount: u32,
    SessionId: u32,
    UniqueProcessKey: usize,
    PeakVirtualSize: usize,
    VirtualSize: usize,
    PageFaultCount: u32,
    PeakWorkingSetSize: usize,
    WorkingSetSize: usize,
    QuotaPeakPagedPoolUsage: usize,
    QuotaPagedPoolUsage: usize,
    QuotaPeakNonPagedPoolUsage: usize,
    QuotaNonPagedPoolUsage: usize,
    PagefileUsage: usize,
    PeakPagefileUsage: usize,
    PrivatePageCount: usize,
    ReadOperationCount: i64,
    WriteOperationCount: i64,
    OtherOperationCount: i64,
    ReadTransferCount: i64,
    WriteTransferCount: i64,
    OtherTransferCount: i64,
};

pub const SYSTEM_THREAD_INFORMATION = extern struct {
    KernelTime: i64,
    UserTime: i64,
    CreateTime: i64,
    WaitTime: u32,
    StartAddress: ?*anyopaque,
    UniqueProcess: usize,
    UniqueThread: usize,
    Priority: i32,
    BasePriority: i32,
    ContextSwitches: u32,
    ThreadState: u32,
    WaitReason: u32,
};

pub const PROCESSOR_POWER_INFORMATION = extern struct {
    Number: u32 = 0,
    MaxMhz: u32 = 0,
    CurrentMhz: u32 = 0,
    MhzLimit: u32 = 0,
    MaxIdleState: u32 = 0,
    CurrentIdleState: u32 = 0,
};

pub const SYSTEM_POWER_STATUS = extern struct {
    ACLineStatus: u8 = 0,
    BatteryFlag: u8 = 0,
    BatteryLifePercent: u8 = 0,
    SystemStatusFlag: u8 = 0,
    BatteryLifeTime: u32 = 0,
    BatteryFullLifeTime: u32 = 0,
};

pub const GUID = extern struct {
    d1: u32 = 0,
    d2: u16 = 0,
    d3: u16 = 0,
    d4: [8]u8 = @splat(0),
};

pub const MIB_IF_ROW2 = extern struct {
    InterfaceLuid: u64,
    InterfaceIndex: u32,
    InterfaceGuid: GUID,
    Alias: [257]u16,
    Description: [257]u16,
    PhysicalAddressLength: u32,
    PhysicalAddress: [32]u8,
    PermanentPhysicalAddress: [32]u8,
    Mtu: u32,
    Type: u32,
    TunnelType: u32,
    MediaType: u32,
    PhysicalMediumType: u32,
    AccessType: u32,
    DirectionType: u32,
    InterfaceAndOperStatusFlags: u8,
    OperStatus: u32,
    AdminStatus: u32,
    MediaConnectState: u32,
    NetworkGuid: GUID,
    ConnectionType: u32,
    TransmitLinkSpeed: u64,
    ReceiveLinkSpeed: u64,
    InOctets: u64,
    InUcastPkts: u64,
    InNUcastPkts: u64,
    InDiscards: u64,
    InErrors: u64,
    InUnknownProtos: u64,
    InUcastOctets: u64,
    InMulticastOctets: u64,
    InBroadcastOctets: u64,
    OutOctets: u64,
    OutUcastPkts: u64,
    OutNUcastPkts: u64,
    OutDiscards: u64,
    OutErrors: u64,
    OutUcastOctets: u64,
    OutMulticastOctets: u64,
    OutBroadcastOctets: u64,
    OutQLen: u64,
};

pub const MIB_IF_TABLE2 = extern struct {
    NumEntries: u32,
    Table: [1]MIB_IF_ROW2,
};

pub const MIB_IPADDRROW = extern struct {
    dwAddr: u32,
    dwIndex: u32,
    dwMask: u32,
    dwBCastAddr: u32,
    dwReasmSize: u32,
    unused1: u16,
    wType: u16,
};

pub const DISK_PERFORMANCE = extern struct {
    BytesRead: i64 = 0,
    BytesWritten: i64 = 0,
    ReadTime: i64 = 0,
    WriteTime: i64 = 0,
    IdleTime: i64 = 0,
    ReadCount: u32 = 0,
    WriteCount: u32 = 0,
    QueueDepth: u32 = 0,
    SplitCount: u32 = 0,
    QueryTime: i64 = 0,
    StorageDeviceNumber: u32 = 0,
    StorageManagerName: [8]u16 = @splat(0),
};

comptime {
    if (builtin.os.tag == .windows and @sizeOf(usize) == 8) {
        if (@sizeOf(SYSTEM_PROCESS_INFORMATION) != 256) @compileError("SYSTEM_PROCESS_INFORMATION size mismatch");
        if (@sizeOf(SYSTEM_THREAD_INFORMATION) != 80) @compileError("SYSTEM_THREAD_INFORMATION size mismatch");
        if (@sizeOf(MIB_IF_ROW2) != 1352) @compileError("MIB_IF_ROW2 size mismatch");
        if (@sizeOf(DISK_PERFORMANCE) != 88) @compileError("DISK_PERFORMANCE size mismatch");
    }
}

pub const COORD = extern struct { X: i16 = 0, Y: i16 = 0 };
pub const SMALL_RECT = extern struct { Left: i16 = 0, Top: i16 = 0, Right: i16 = 0, Bottom: i16 = 0 };
pub const CONSOLE_SCREEN_BUFFER_INFO = extern struct {
    dwSize: COORD = .{},
    dwCursorPosition: COORD = .{},
    wAttributes: u16 = 0,
    srWindow: SMALL_RECT = .{},
    dwMaximumWindowSize: COORD = .{},
};

pub const INPUT_RECORD = extern struct {
    EventType: u16 = 0,
    bKeyDown: i32 = 0,
    wRepeatCount: u16 = 0,
    wVirtualKeyCode: u16 = 0,
    wVirtualScanCode: u16 = 0,
    UnicodeChar: u16 = 0,
    dwControlKeyState: u32 = 0,
};

pub const OVERLAPPED = extern struct {
    Internal: usize = 0,
    InternalHigh: usize = 0,
    Offset: u32 = 0,
    OffsetHigh: u32 = 0,
    hEvent: ?HANDLE = null,
};

pub const SECURITY_ATTRIBUTES = extern struct {
    nLength: u32 = @sizeOf(SECURITY_ATTRIBUTES),
    lpSecurityDescriptor: ?*anyopaque = null,
    bInheritHandle: BOOL = 0,
};

pub const WIN32_FIND_DATAW = extern struct {
    dwFileAttributes: u32,
    ftCreationTime: FILETIME,
    ftLastAccessTime: FILETIME,
    ftLastWriteTime: FILETIME,
    nFileSizeHigh: u32,
    nFileSizeLow: u32,
    dwReserved0: u32,
    dwReserved1: u32,
    cFileName: [260]u16,
    cAlternateFileName: [14]u16,
};

pub const WIN32_FILE_ATTRIBUTE_DATA = extern struct {
    dwFileAttributes: u32 = 0,
    ftCreationTime: FILETIME = .{},
    ftLastAccessTime: FILETIME = .{},
    ftLastWriteTime: FILETIME = .{},
    nFileSizeHigh: u32 = 0,
    nFileSizeLow: u32 = 0,
};

pub const WSAPOLLFD = extern struct {
    fd: isize,
    events: i16,
    revents: i16,
};

pub const sockaddr = extern struct {
    sa_family: u16,
    sa_data: [14]u8,
};

pub const sockaddr_in = extern struct {
    sin_family: u16 = AF_INET,
    sin_port: u16 = 0,
    sin_addr: [4]u8 = .{ 0, 0, 0, 0 },
    sin_zero: [8]u8 = @splat(0),
};

pub const ADDRINFOA = extern struct {
    ai_flags: c_int = 0,
    ai_family: c_int = 0,
    ai_socktype: c_int = 0,
    ai_protocol: c_int = 0,
    ai_addrlen: usize = 0,
    ai_canonname: ?[*:0]u8 = null,
    ai_addr: ?*sockaddr = null,
    ai_next: ?*ADDRINFOA = null,
};

// ------------------------------------------------------------------ constants

pub const SystemProcessInformation: u32 = 5;
pub const SystemProcessorPerformanceInformation: u32 = 8;
pub const SystemPageFileInformation: u32 = 18;
pub const ProcessorInformation: u32 = 11;
pub const STATUS_INFO_LENGTH_MISMATCH: i32 = @bitCast(@as(u32, 0xC000_0004));

pub const IOCTL_DISK_PERFORMANCE: u32 = 0x0007_0020;

pub const STD_INPUT_HANDLE: u32 = @bitCast(@as(i32, -10));
pub const STD_OUTPUT_HANDLE: u32 = @bitCast(@as(i32, -11));
pub const STD_ERROR_HANDLE: u32 = @bitCast(@as(i32, -12));
pub const ENABLE_PROCESSED_INPUT: u32 = 0x1;
pub const ENABLE_WINDOW_INPUT: u32 = 0x8;
pub const ENABLE_EXTENDED_FLAGS: u32 = 0x80;
pub const ENABLE_VIRTUAL_TERMINAL_INPUT: u32 = 0x200;
pub const ENABLE_PROCESSED_OUTPUT: u32 = 0x1;
pub const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x4;
pub const DISABLE_NEWLINE_AUTO_RETURN: u32 = 0x8;
pub const CP_UTF8: u32 = 65001;
pub const KEY_EVENT: u16 = 1;
pub const WINDOW_BUFFER_SIZE_EVENT: u16 = 4;

pub const GENERIC_READ: u32 = 0x8000_0000;
pub const GENERIC_WRITE: u32 = 0x4000_0000;
pub const FILE_APPEND_DATA: u32 = 0x0004;
pub const FILE_SHARE_READ: u32 = 1;
pub const FILE_SHARE_WRITE: u32 = 2;
pub const FILE_SHARE_DELETE: u32 = 4;
pub const CREATE_ALWAYS: u32 = 2;
pub const OPEN_EXISTING: u32 = 3;
pub const OPEN_ALWAYS: u32 = 4;
pub const FILE_ATTRIBUTE_NORMAL: u32 = 0x80;
pub const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
pub const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
pub const MOVEFILE_REPLACE_EXISTING: u32 = 0x1;
pub const MOVEFILE_WRITE_THROUGH: u32 = 0x8;
pub const LOCKFILE_FAIL_IMMEDIATELY: u32 = 0x1;
pub const LOCKFILE_EXCLUSIVE_LOCK: u32 = 0x2;
pub const FILE_BEGIN: u32 = 0;
pub const FILE_END: u32 = 2;
pub const GetFileExInfoStandard: u32 = 0;
pub const INVALID_FILE_ATTRIBUTES: u32 = 0xFFFF_FFFF;

pub const DRIVE_FIXED: u32 = 3;
pub const HKEY_LOCAL_MACHINE: HKEY = @ptrFromInt(0x8000_0002);
pub const RRF_RT_REG_SZ: u32 = 0x2;
pub const ComputerNameDnsHostname: u32 = 1;

pub const PIPE_ACCESS_DUPLEX: u32 = 3;
pub const PIPE_TYPE_BYTE: u32 = 0;
pub const PIPE_REJECT_REMOTE_CLIENTS: u32 = 8;
pub const PIPE_UNLIMITED_INSTANCES: u32 = 255;
pub const SECURITY_SQOS_PRESENT: u32 = 0x0010_0000;
pub const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;
pub const ERROR_FILE_NOT_FOUND: u32 = 2;
pub const ERROR_PATH_NOT_FOUND: u32 = 3;
pub const ERROR_ACCESS_DENIED: u32 = 5;
pub const ERROR_ALREADY_EXISTS: u32 = 183;
pub const ERROR_PIPE_BUSY: u32 = 231;
pub const ERROR_PIPE_CONNECTED: u32 = 535;
pub const ERROR_IO_PENDING: u32 = 997;
pub const INFINITE: u32 = 0xFFFF_FFFF;
pub const WAIT_OBJECT_0: u32 = 0;
pub const TOKEN_QUERY: u32 = 0x0008;
pub const TokenUser: u32 = 1;
pub const SDDL_REVISION_1: u32 = 1;
pub const SE_KERNEL_OBJECT: u32 = 6;
pub const OWNER_SECURITY_INFORMATION: u32 = 1;

pub const AF_INET: u16 = 2;
pub const AF_INET6: u16 = 23;
pub const SOCK_STREAM: c_int = 1;
pub const IPPROTO_TCP: c_int = 6;
pub const SOL_SOCKET: c_int = 0xffff;
pub const SO_REUSEADDR: c_int = 0x0004;
pub const SO_ERROR: c_int = 0x1007;
pub const SO_RCVTIMEO: c_int = 0x1006;
pub const SO_SNDTIMEO: c_int = 0x1005;
pub const TCP_NODELAY: c_int = 0x0001;
pub const AI_PASSIVE: c_int = 0x01;
pub const AI_NUMERICHOST: c_int = 0x04;
pub const FIONBIO: c_int = @bitCast(@as(u32, 0x8004_667E));
pub const SD_SEND: c_int = 1;
pub const SD_BOTH: c_int = 2;
pub const WSAEWOULDBLOCK: c_int = 10035;
pub const WSAEINPROGRESS: c_int = 10036;
pub const WSAEINTR: c_int = 10004;

pub const POLLIN: i16 = 0x0100 | 0x0200; // POLLRDNORM | POLLRDBAND
pub const POLLOUT: i16 = 0x0010;
pub const POLLERR: i16 = 0x0001;
pub const POLLHUP: i16 = 0x0002;
pub const POLLNVAL: i16 = 0x0004;

pub const CtrlHandler = *const fn (u32) callconv(.winapi) BOOL;

// ------------------------------------------------------------------ externs

pub extern "kernel32" fn GetLastError() callconv(.winapi) u32;
pub extern "kernel32" fn CloseHandle(h: HANDLE) callconv(.winapi) BOOL;
pub extern "kernel32" fn LocalFree(p: ?*anyopaque) callconv(.winapi) ?*anyopaque;
pub extern "kernel32" fn Sleep(ms: u32) callconv(.winapi) void;
pub extern "kernel32" fn GetTickCount64() callconv(.winapi) u64;
pub extern "kernel32" fn QueryPerformanceCounter(c: *i64) callconv(.winapi) BOOL;
pub extern "kernel32" fn QueryPerformanceFrequency(f: *i64) callconv(.winapi) BOOL;
pub extern "kernel32" fn GetSystemTimeAsFileTime(ft: *FILETIME) callconv(.winapi) void;
pub extern "kernel32" fn GetCurrentProcess() callconv(.winapi) HANDLE;
pub extern "kernel32" fn GetCurrentProcessId() callconv(.winapi) u32;
pub extern "kernel32" fn GetCurrentThread() callconv(.winapi) HANDLE;
pub extern "kernel32" fn GetProcessTimes(h: HANDLE, c: *FILETIME, e: *FILETIME, k: *FILETIME, u: *FILETIME) callconv(.winapi) BOOL;
pub extern "kernel32" fn GetThreadTimes(h: HANDLE, c: *FILETIME, e: *FILETIME, k: *FILETIME, u: *FILETIME) callconv(.winapi) BOOL;
pub extern "kernel32" fn GlobalMemoryStatusEx(m: *MEMORYSTATUSEX) callconv(.winapi) BOOL;
pub extern "kernel32" fn K32GetPerformanceInfo(p: *PERFORMANCE_INFORMATION, cb: u32) callconv(.winapi) BOOL;
pub extern "kernel32" fn K32GetProcessMemoryInfo(h: HANDLE, p: *PROCESS_MEMORY_COUNTERS_EX, cb: u32) callconv(.winapi) BOOL;
pub extern "kernel32" fn GetActiveProcessorCount(group: u16) callconv(.winapi) u32;
pub extern "kernel32" fn GetComputerNameExW(kind: u32, buf: [*]u16, n: *u32) callconv(.winapi) BOOL;
pub extern "kernel32" fn GetSystemPowerStatus(s: *SYSTEM_POWER_STATUS) callconv(.winapi) BOOL;
pub extern "kernel32" fn GetLogicalDriveStringsW(n: u32, buf: [*]u16) callconv(.winapi) u32;
pub extern "kernel32" fn GetDriveTypeW(root: [*:0]const u16) callconv(.winapi) u32;
pub extern "kernel32" fn GetDiskFreeSpaceExW(root: [*:0]const u16, avail: *u64, total: *u64, free: *u64) callconv(.winapi) BOOL;
pub extern "kernel32" fn CreateFileW(name: [*:0]const u16, access: u32, share: u32, sa: ?*anyopaque, disp: u32, flags: u32, tmpl: ?HANDLE) callconv(.winapi) HANDLE;
pub extern "kernel32" fn ReadFile(h: HANDLE, buf: [*]u8, n: u32, read: ?*u32, ov: ?*OVERLAPPED) callconv(.winapi) BOOL;
pub extern "kernel32" fn WriteFile(h: HANDLE, buf: [*]const u8, n: u32, written: ?*u32, ov: ?*OVERLAPPED) callconv(.winapi) BOOL;
pub extern "kernel32" fn FlushFileBuffers(h: HANDLE) callconv(.winapi) BOOL;
pub extern "kernel32" fn GetFileSizeEx(h: HANDLE, sz: *i64) callconv(.winapi) BOOL;
pub extern "kernel32" fn SetFilePointerEx(h: HANDLE, dist: i64, new_pos: ?*i64, method: u32) callconv(.winapi) BOOL;
pub extern "kernel32" fn LockFileEx(h: HANDLE, flags: u32, reserved: u32, lo: u32, hi: u32, ov: *OVERLAPPED) callconv(.winapi) BOOL;
pub extern "kernel32" fn CreateDirectoryW(path: [*:0]const u16, sa: ?*anyopaque) callconv(.winapi) BOOL;
pub extern "kernel32" fn DeleteFileW(path: [*:0]const u16) callconv(.winapi) BOOL;
pub extern "kernel32" fn MoveFileExW(src: [*:0]const u16, dst: [*:0]const u16, flags: u32) callconv(.winapi) BOOL;
pub extern "kernel32" fn GetFileAttributesW(path: [*:0]const u16) callconv(.winapi) u32;
pub extern "kernel32" fn GetFileAttributesExW(path: [*:0]const u16, level: u32, info: *WIN32_FILE_ATTRIBUTE_DATA) callconv(.winapi) BOOL;
pub extern "kernel32" fn FindFirstFileW(pattern: [*:0]const u16, data: *WIN32_FIND_DATAW) callconv(.winapi) HANDLE;
pub extern "kernel32" fn FindNextFileW(h: HANDLE, data: *WIN32_FIND_DATAW) callconv(.winapi) BOOL;
pub extern "kernel32" fn FindClose(h: HANDLE) callconv(.winapi) BOOL;
pub extern "kernel32" fn DeviceIoControl(h: HANDLE, code: u32, inb: ?*anyopaque, in_n: u32, outb: ?*anyopaque, out_n: u32, ret: *u32, ov: ?*anyopaque) callconv(.winapi) BOOL;
pub extern "kernel32" fn GetStdHandle(which: u32) callconv(.winapi) HANDLE;
pub extern "kernel32" fn GetConsoleMode(h: HANDLE, mode: *u32) callconv(.winapi) BOOL;
pub extern "kernel32" fn SetConsoleMode(h: HANDLE, mode: u32) callconv(.winapi) BOOL;
pub extern "kernel32" fn GetConsoleScreenBufferInfo(h: HANDLE, info: *CONSOLE_SCREEN_BUFFER_INFO) callconv(.winapi) BOOL;
pub extern "kernel32" fn ReadConsoleInputW(h: HANDLE, buf: [*]INPUT_RECORD, n: u32, read: *u32) callconv(.winapi) BOOL;
pub extern "kernel32" fn GetConsoleOutputCP() callconv(.winapi) u32;
pub extern "kernel32" fn SetConsoleOutputCP(cp: u32) callconv(.winapi) BOOL;
pub extern "kernel32" fn SetConsoleCtrlHandler(h: ?CtrlHandler, add: BOOL) callconv(.winapi) BOOL;
pub extern "kernel32" fn CreatePipe(rd: *HANDLE, wr: *HANDLE, sa: ?*SECURITY_ATTRIBUTES, sz: u32) callconv(.winapi) BOOL;
pub extern "kernel32" fn CreateNamedPipeW(name: [*:0]const u16, open_mode: u32, pipe_mode: u32, max: u32, out_n: u32, in_n: u32, timeout: u32, sa: ?*SECURITY_ATTRIBUTES) callconv(.winapi) HANDLE;
pub extern "kernel32" fn ConnectNamedPipe(h: HANDLE, ov: ?*OVERLAPPED) callconv(.winapi) BOOL;
pub extern "kernel32" fn WaitNamedPipeW(name: [*:0]const u16, ms: u32) callconv(.winapi) BOOL;
pub extern "kernel32" fn GetOverlappedResult(h: HANDLE, ov: *OVERLAPPED, n: *u32, wait: BOOL) callconv(.winapi) BOOL;
pub extern "kernel32" fn CreateEventW(sa: ?*anyopaque, manual: BOOL, initial: BOOL, name: ?[*:0]const u16) callconv(.winapi) ?HANDLE;
pub extern "kernel32" fn SetEvent(h: HANDLE) callconv(.winapi) BOOL;
pub extern "kernel32" fn WaitForSingleObject(h: HANDLE, ms: u32) callconv(.winapi) u32;
pub extern "kernel32" fn WaitForMultipleObjects(n: u32, hs: [*]const HANDLE, all: BOOL, ms: u32) callconv(.winapi) u32;
pub extern "kernel32" fn CancelIoEx(h: HANDLE, ov: ?*OVERLAPPED) callconv(.winapi) BOOL;
pub extern "kernel32" fn OpenProcess(access: u32, inherit: BOOL, pid: u32) callconv(.winapi) ?HANDLE;

pub extern "advapi32" fn RegGetValueW(key: HKEY, sub: [*:0]const u16, value: [*:0]const u16, flags: u32, ty: ?*u32, data: ?*anyopaque, n: *u32) callconv(.winapi) i32;
pub extern "advapi32" fn OpenProcessToken(h: HANDLE, access: u32, token: *HANDLE) callconv(.winapi) BOOL;
pub extern "advapi32" fn GetTokenInformation(t: HANDLE, class: u32, buf: ?*anyopaque, n: u32, ret: *u32) callconv(.winapi) BOOL;
pub extern "advapi32" fn ConvertSidToStringSidW(sid: *anyopaque, out: *?[*:0]u16) callconv(.winapi) BOOL;
pub extern "advapi32" fn ConvertStringSecurityDescriptorToSecurityDescriptorW(s: [*:0]const u16, rev: u32, sd: *?*anyopaque, len: ?*u32) callconv(.winapi) BOOL;
pub extern "advapi32" fn GetSecurityInfo(h: HANDLE, kind: u32, info: u32, owner: *?*anyopaque, group: ?*?*anyopaque, dacl: ?*?*anyopaque, sacl: ?*?*anyopaque, sd: *?*anyopaque) callconv(.winapi) u32;
pub extern "advapi32" fn LookupAccountSidW(sys: ?[*:0]const u16, sid: *anyopaque, name: [*]u16, name_n: *u32, dom: [*]u16, dom_n: *u32, use_: *u32) callconv(.winapi) BOOL;

pub extern "ntdll" fn NtQuerySystemInformation(class: u32, buf: *anyopaque, n: u32, ret: *u32) callconv(.winapi) i32;

pub extern "powrprof" fn CallNtPowerInformation(level: u32, inb: ?*anyopaque, in_n: u32, outb: *anyopaque, out_n: u32) callconv(.winapi) i32;

pub extern "iphlpapi" fn GetIfEntry2(row: *MIB_IF_ROW2) callconv(.winapi) u32;
pub extern "iphlpapi" fn GetIfTable2(t: *?*MIB_IF_TABLE2) callconv(.winapi) u32;
pub extern "iphlpapi" fn FreeMibTable(p: *anyopaque) callconv(.winapi) void;
pub extern "iphlpapi" fn GetIpAddrTable(t: ?[*]u8, n: *u32, order: BOOL) callconv(.winapi) u32;

pub extern "ws2_32" fn WSAStartup(ver: u16, data: [*]u8) callconv(.winapi) c_int;
pub extern "ws2_32" fn WSAGetLastError() callconv(.winapi) c_int;
pub extern "ws2_32" fn socket(af: c_int, ty: c_int, proto: c_int) callconv(.winapi) SOCKET;
pub extern "ws2_32" fn bind(s: SOCKET, addr: *const anyopaque, len: c_int) callconv(.winapi) c_int;
pub extern "ws2_32" fn listen(s: SOCKET, backlog: c_int) callconv(.winapi) c_int;
pub extern "ws2_32" fn accept(s: SOCKET, addr: ?*anyopaque, len: ?*c_int) callconv(.winapi) SOCKET;
pub extern "ws2_32" fn connect(s: SOCKET, addr: *const anyopaque, len: c_int) callconv(.winapi) c_int;
pub extern "ws2_32" fn recv(s: SOCKET, buf: [*]u8, len: c_int, flags: c_int) callconv(.winapi) c_int;
pub extern "ws2_32" fn send(s: SOCKET, buf: [*]const u8, len: c_int, flags: c_int) callconv(.winapi) c_int;
pub extern "ws2_32" fn shutdown(s: SOCKET, how: c_int) callconv(.winapi) c_int;
pub extern "ws2_32" fn closesocket(s: SOCKET) callconv(.winapi) c_int;
pub extern "ws2_32" fn ioctlsocket(s: SOCKET, cmd: c_int, arg: *u32) callconv(.winapi) c_int;
pub extern "ws2_32" fn getsockname(s: SOCKET, addr: *anyopaque, len: *c_int) callconv(.winapi) c_int;
pub extern "ws2_32" fn setsockopt(s: SOCKET, level: c_int, optname: c_int, optval: *const anyopaque, optlen: c_int) callconv(.winapi) c_int;
pub extern "ws2_32" fn getsockopt(s: SOCKET, level: c_int, optname: c_int, optval: *anyopaque, optlen: *c_int) callconv(.winapi) c_int;
pub extern "ws2_32" fn WSAPoll(fds: [*]WSAPOLLFD, n: u32, timeout: c_int) callconv(.winapi) c_int;
pub extern "ws2_32" fn getaddrinfo(node: ?[*:0]const u8, service: ?[*:0]const u8, hints: ?*const ADDRINFOA, res: *?*ADDRINFOA) callconv(.winapi) c_int;
pub extern "ws2_32" fn freeaddrinfo(res: *ADDRINFOA) callconv(.winapi) void;

// ------------------------------------------------------------------ UTF-16 helpers

pub fn toWide(buf: []u16, s: []const u8) error{NameTooLong}![:0]const u16 {
    const n = std.unicode.utf8ToUtf16Le(buf[0 .. buf.len - 1], s) catch return error.NameTooLong;
    buf[n] = 0;
    return buf[0..n :0];
}

pub fn fromWide(buf: []u8, ws: []const u16) []const u8 {
    var end: usize = 0;
    while (end < ws.len and ws[end] != 0) : (end += 1) {}
    const n = std.unicode.utf16LeToUtf8(buf, ws[0..end]) catch blk: {
        // lossy fallback for unpaired surrogates
        var k: usize = 0;
        for (ws[0..end]) |u| {
            if (u < 128 and k < buf.len) {
                buf[k] = @intCast(u);
                k += 1;
            }
        }
        break :blk k;
    };
    return buf[0..n];
}

// ------------------------------------------------------------------ Winsock2

var wsa_inited = std.atomic.Value(bool).init(false);

pub fn wsaInit() void {
    if (wsa_inited.load(.acquire)) return;
    var data: [512]u8 = undefined;
    _ = WSAStartup(0x0202, &data);
    wsa_inited.store(true, .release);
}

pub fn setNonblock(s: SOCKET, nb: bool) void {
    var v: u32 = @intFromBool(nb);
    _ = ioctlsocket(s, FIONBIO, &v);
}

pub fn setNodelay(s: SOCKET) void {
    var one: c_int = 1;
    _ = setsockopt(s, IPPROTO_TCP, TCP_NODELAY, &one, @sizeOf(c_int));
}

/// Connected loopback TCP socket pair (Windows has no socketpair).
pub fn tcpPair() ![2]SOCKET {
    wsaInit();
    const l = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
    if (l == INVALID_SOCKET) return error.Sys;
    defer _ = closesocket(l);
    var la: sockaddr_in = .{ .sin_family = AF_INET, .sin_port = 0, .sin_addr = .{ 127, 0, 0, 1 } };
    if (bind(l, &la, @sizeOf(sockaddr_in)) != 0) return error.Sys;
    if (listen(l, 1) != 0) return error.Sys;
    var alen: c_int = @sizeOf(sockaddr_in);
    if (getsockname(l, &la, &alen) != 0) return error.Sys;

    const a = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
    if (a == INVALID_SOCKET) return error.Sys;
    errdefer _ = closesocket(a);
    if (connect(a, &la, @sizeOf(sockaddr_in)) != 0) return error.Sys;
    var me: sockaddr_in = undefined;
    var mlen: c_int = @sizeOf(sockaddr_in);
    if (getsockname(a, &me, &mlen) != 0) return error.Sys;

    while (true) {
        var peer: sockaddr_in = undefined;
        var plen: c_int = @sizeOf(sockaddr_in);
        const b = accept(l, &peer, &plen);
        if (b == INVALID_SOCKET) return error.Sys;
        if (peer.sin_port == me.sin_port and std.mem.eql(u8, &peer.sin_addr, &me.sin_addr)) {
            setNodelay(a);
            setNodelay(b);
            return .{ a, b };
        }
        _ = closesocket(b);
    }
}

pub fn poll(fds: []WSAPOLLFD, timeout_ms: c_int) c_int {
    wsaInit();
    var any = false;
    for (fds) |p| {
        if (p.fd >= 0) {
            any = true;
            break;
        }
    }
    if (!any) {
        if (timeout_ms > 0) Sleep(@intCast(timeout_ms));
        return 0;
    }
    return WSAPoll(fds.ptr, @intCast(fds.len), timeout_ms);
}

// ------------------------------------------------------------------ SID / Registry

pub fn mySid(buf: []u8) ?[]const u8 {
    var tok: HANDLE = undefined;
    if (OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &tok) == 0) return null;
    defer _ = CloseHandle(tok);
    var tbuf: [64]u64 = undefined;
    var ret: u32 = 0;
    if (GetTokenInformation(tok, TokenUser, &tbuf, @sizeOf(@TypeOf(tbuf)), &ret) == 0) return null;
    const sid: *anyopaque = @ptrFromInt(tbuf[0]);
    return sidString(sid, buf);
}

pub fn sidString(sid: *anyopaque, buf: []u8) ?[]const u8 {
    var ws: ?[*:0]u16 = null;
    if (ConvertSidToStringSidW(sid, &ws) == 0 or ws == null) return null;
    defer _ = LocalFree(@ptrCast(ws.?));
    const slice = std.mem.span(ws.?);
    const out = fromWide(buf, slice);
    return if (out.len > 0) out else null;
}

pub fn regString(subkey: []const u8, value: []const u8, out: []u8) ?[]const u8 {
    var kb: [256]u16 = undefined;
    var vb: [128]u16 = undefined;
    const kw = toWide(&kb, subkey) catch return null;
    const vw = toWide(&vb, value) catch return null;
    var wbuf: [512]u16 = undefined;
    var n: u32 = @sizeOf(@TypeOf(wbuf));
    if (RegGetValueW(HKEY_LOCAL_MACHINE, kw.ptr, vw.ptr, RRF_RT_REG_SZ, null, &wbuf, &n) != 0) return null;
    const s = fromWide(out, wbuf[0 .. n / 2]);
    return std.mem.trim(u8, s, " \t\r\n\x00");
}

// ------------------------------------------------------------------ Named Pipes (IPC)

const pipe_prefix = "\\\\.\\pipe\\";
const pipe_buf_sz: u32 = 64 << 10;

/// Format a local socket address as a Windows named pipe name.
/// `\\.\pipe\NAME` is kept as-is; any other path becomes `\\.\pipe\vitals-zig-...`.
pub fn pipeName(buf: []u8, addr: []const u8) error{NameTooLong}![]const u8 {
    if (addr.len >= pipe_prefix.len and std.ascii.eqlIgnoreCase(addr[0..pipe_prefix.len], pipe_prefix)) {
        if (addr.len > buf.len) return error.NameTooLong;
        @memcpy(buf[0..addr.len], addr);
        return buf[0..addr.len];
    }
    const base = "\\\\.\\pipe\\vitals-zig-";
    if (base.len >= buf.len) return error.NameTooLong;
    @memcpy(buf[0..base.len], base);
    var n: usize = base.len;
    const lim = @min(addr.len, 200);
    for (addr[0..lim]) |ch| {
        if (n >= buf.len) break;
        buf[n] = if (ch == '\\' or ch == '/' or ch == ':') '-' else ch;
        n += 1;
    }
    return buf[0..n];
}

pub fn isLocalAddr(addr: []const u8) bool {
    if (addr.len >= pipe_prefix.len and std.ascii.eqlIgnoreCase(addr[0..pipe_prefix.len], pipe_prefix)) return true;
    if (addr.len >= 2 and std.ascii.isAlphabetic(addr[0]) and addr[1] == ':') return true;
    if (addr.len > 0 and (addr[0] == '/' or addr[0] == '\\' or addr[0] == '.')) return true;
    return false;
}

fn pipeIo(pipe: HANDLE, ev: HANDLE, stop: HANDLE, is_read: bool, buf: [*]u8, len: usize) ?usize {
    var ov: OVERLAPPED = .{ .hEvent = ev };
    const n_u32: u32 = @intCast(@min(len, std.math.maxInt(u32)));
    const ok = if (is_read) ReadFile(pipe, buf, n_u32, null, &ov) else WriteFile(pipe, buf, n_u32, null, &ov);
    if (ok == 0) {
        if (GetLastError() != ERROR_IO_PENDING) return null;
        const hs = [2]HANDLE{ ev, stop };
        if (WaitForMultipleObjects(2, &hs, 0, INFINITE) != WAIT_OBJECT_0) {
            _ = CancelIoEx(pipe, &ov);
        }
    }
    var got: u32 = 0;
    if (GetOverlappedResult(pipe, &ov, &got, 1) == 0) return null;
    return @intCast(got);
}

const BridgeState = struct {
    pipe: HANDLE,
    sock: SOCKET,
    stop: HANDLE,
    refs: std.atomic.Value(u32),

    fn release(st: *BridgeState) void {
        if (st.refs.fetchSub(1, .acq_rel) == 1) {
            _ = CloseHandle(st.pipe);
            _ = CloseHandle(st.stop);
            _ = closesocket(st.sock);
            std.heap.c_allocator.destroy(st);
        }
    }
};

fn bridgeIn(st: *BridgeState) void {
    defer st.release();
    const ev = CreateEventW(null, 1, 0, null) orelse {
        _ = SetEvent(st.stop);
        _ = shutdown(st.sock, SD_SEND);
        return;
    };
    defer _ = CloseHandle(ev);
    var buf: [32768]u8 = undefined;
    while (pipeIo(st.pipe, ev, st.stop, true, &buf, buf.len)) |n| {
        if (n == 0) break;
        var off: usize = 0;
        while (off < n) {
            const k = send(st.sock, buf[off..].ptr, @intCast(n - off), 0);
            if (k <= 0) {
                _ = shutdown(st.sock, SD_SEND);
                _ = SetEvent(st.stop);
                return;
            }
            off += @intCast(k);
        }
    }
    _ = shutdown(st.sock, SD_SEND);
    _ = SetEvent(st.stop);
}

fn bridgeOut(st: *BridgeState) void {
    defer st.release();
    const ev = CreateEventW(null, 1, 0, null) orelse {
        _ = SetEvent(st.stop);
        _ = shutdown(st.sock, SD_BOTH);
        return;
    };
    defer _ = CloseHandle(ev);
    var tv_ms: u32 = 2000;
    _ = setsockopt(st.sock, SOL_SOCKET, SO_RCVTIMEO, &tv_ms, @sizeOf(u32));
    var buf: [32768]u8 = undefined;
    outer: while (true) {
        const k = recv(st.sock, &buf, @intCast(buf.len), 0);
        if (k == 0) break;
        if (k < 0) {
            const e = WSAGetLastError();
            if (e == 10060 or e == WSAEWOULDBLOCK or e == WSAEINTR) { // WSAETIMEDOUT
                if (WaitForSingleObject(st.stop, 0) == WAIT_OBJECT_0) break;
                continue;
            }
            break;
        }
        var off: usize = 0;
        const n: usize = @intCast(k);
        while (off < n) {
            const w_n = pipeIo(st.pipe, ev, st.stop, false, buf[off..].ptr, n - off) orelse break :outer;
            if (w_n == 0) break :outer;
            off += w_n;
        }
    }
    _ = SetEvent(st.stop);
    _ = shutdown(st.sock, SD_BOTH);
}

fn startBridge(pipe: HANDLE, sock: SOCKET) !void {
    const stop = CreateEventW(null, 1, 0, null) orelse {
        _ = CloseHandle(pipe);
        _ = closesocket(sock);
        return error.Sys;
    };
    const st = std.heap.c_allocator.create(BridgeState) catch {
        _ = CloseHandle(pipe);
        _ = CloseHandle(stop);
        _ = closesocket(sock);
        return error.OutOfMemory;
    };
    st.* = .{ .pipe = pipe, .sock = sock, .stop = stop, .refs = std.atomic.Value(u32).init(2) };
    const t1 = std.Thread.spawn(.{ .stack_size = 128 << 10 }, bridgeIn, .{st}) catch {
        st.refs.store(1, .release);
        st.release();
        return error.Sys;
    };
    t1.detach();
    const t2 = std.Thread.spawn(.{ .stack_size = 128 << 10 }, bridgeOut, .{st}) catch {
        _ = SetEvent(stop);
        st.release();
        return error.Sys;
    };
    t2.detach();
}

/// Connect to a Windows named pipe and return a bridged loopback SOCKET.
pub fn connectPipe(addr: []const u8) !SOCKET {
    var nbuf: [320]u8 = undefined;
    const name = try pipeName(&nbuf, addr);
    var wbuf: [320]u16 = undefined;
    const wname = try toWide(&wbuf, name);
    var tries: usize = 0;
    const h: HANDLE = while (true) {
        const fh = CreateFileW(
            wname.ptr,
            GENERIC_READ | GENERIC_WRITE,
            0,
            null,
            OPEN_EXISTING,
            FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
            null,
        );
        if (fh != INVALID_HANDLE_VALUE) break fh;
        const e = GetLastError();
        if (e == ERROR_PIPE_BUSY and tries < 5) {
            tries += 1;
            _ = WaitNamedPipeW(wname.ptr, 1000);
            continue;
        }
        return error.Connect;
    };
    const pair = tcpPair() catch {
        _ = CloseHandle(h);
        return error.Connect;
    };
    startBridge(h, pair[1]) catch {
        _ = closesocket(pair[0]);
        return error.Connect;
    };
    return pair[0];
}

fn makeOwnerSd() ?*anyopaque {
    var sbuf: [128]u8 = undefined;
    const sid = mySid(&sbuf) orelse return null;
    var sddl_buf: [256]u8 = undefined;
    const sddl = std.fmt.bufPrint(&sddl_buf, "D:P(A;;GA;;;SY)(A;;GA;;;{s})", .{sid}) catch return null;
    var ws: [256]u16 = undefined;
    const w_sddl = toWide(&ws, sddl) catch return null;
    var sd: ?*anyopaque = null;
    if (ConvertStringSecurityDescriptorToSecurityDescriptorW(w_sddl.ptr, SDDL_REVISION_1, &sd, null) == 0) return null;
    return sd;
}

fn createPipeInstance(wname: [*:0]const u16, sd: ?*anyopaque, first: bool) error{ AlreadyRunning, Sys }!HANDLE {
    var sa = SECURITY_ATTRIBUTES{
        .nLength = @sizeOf(SECURITY_ATTRIBUTES),
        .lpSecurityDescriptor = sd,
        .bInheritHandle = 0,
    };
    const open_mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED | (if (first) FILE_FLAG_FIRST_PIPE_INSTANCE else 0);
    const h = CreateNamedPipeW(
        wname,
        open_mode,
        PIPE_TYPE_BYTE | PIPE_REJECT_REMOTE_CLIENTS,
        PIPE_UNLIMITED_INSTANCES,
        pipe_buf_sz,
        pipe_buf_sz,
        0,
        if (sd != null) &sa else null,
    );
    if (h == INVALID_HANDLE_VALUE) {
        if (first and GetLastError() == ERROR_ACCESS_DENIED) return error.AlreadyRunning;
        return error.Sys;
    }
    return h;
}

/// Named-pipe listener bridged to a loopback TCP listening socket so the
/// daemon's WSAPoll + accept loop works unchanged!
/// Wait: even simpler than an mpsc queue — the pipe accept thread connects to
/// a local ephemeral loopback TCP listener, and bridges the pipe to that
/// connected socket! Then the daemon's own `accept(lfd)` returns the bridged
/// client socket directly!
pub const PipeServer = struct {
    stop: HANDLE,
    listen_sock: SOCKET,
    port: u16,
    name_len: usize,
    name_buf: [320]u16,
    sd: ?*anyopaque,

    pub fn start(addr: []const u8) !struct { server: *PipeServer, lfd: SOCKET } {
        wsaInit();
        var nbuf: [320]u8 = undefined;
        const name = try pipeName(&nbuf, addr);
        var wbuf: [320]u16 = undefined;
        const wname = try toWide(&wbuf, name);
        const sd = makeOwnerSd();
        const first = createPipeInstance(wname.ptr, sd, true) catch |e| {
            if (sd) |p| _ = LocalFree(p);
            return e;
        };

        const lfd = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
        if (lfd == INVALID_SOCKET) {
            _ = CloseHandle(first);
            if (sd) |p| _ = LocalFree(p);
            return error.Socket;
        }
        var la: sockaddr_in = .{ .sin_family = AF_INET, .sin_port = 0, .sin_addr = .{ 127, 0, 0, 1 } };
        var alen: c_int = @sizeOf(sockaddr_in);
        if (bind(lfd, &la, @sizeOf(sockaddr_in)) != 0 or listen(lfd, 16) != 0 or getsockname(lfd, &la, &alen) != 0) {
            _ = closesocket(lfd);
            _ = CloseHandle(first);
            if (sd) |p| _ = LocalFree(p);
            return error.Bind;
        }
        const stop = CreateEventW(null, 1, 0, null) orelse {
            _ = closesocket(lfd);
            _ = CloseHandle(first);
            if (sd) |p| _ = LocalFree(p);
            return error.Sys;
        };

        const ps = std.heap.c_allocator.create(PipeServer) catch {
            _ = CloseHandle(stop);
            _ = closesocket(lfd);
            _ = CloseHandle(first);
            if (sd) |p| _ = LocalFree(p);
            return error.OutOfMemory;
        };
        ps.* = .{
            .stop = stop,
            .listen_sock = lfd,
            .port = la.sin_port,
            .name_len = wname.len,
            .name_buf = undefined,
            .sd = sd,
        };
        @memcpy(ps.name_buf[0 .. wname.len + 1], wbuf[0 .. wname.len + 1]);

        const ctx = std.heap.c_allocator.create(ServeCtx) catch {
            _ = CloseHandle(first);
            ps.shutdownAndFree();
            return error.OutOfMemory;
        };
        ctx.* = .{ .ps = ps, .first = first };
        const th = std.Thread.spawn(.{ .stack_size = 128 << 10 }, serveLoop, .{ctx}) catch {
            std.heap.c_allocator.destroy(ctx);
            _ = CloseHandle(first);
            ps.shutdownAndFree();
            return error.Sys;
        };
        th.detach();
        return .{ .server = ps, .lfd = lfd };
    }

    pub fn stopAndDetach(ps: *PipeServer) void {
        _ = SetEvent(ps.stop);
    }

    fn shutdownAndFree(ps: *PipeServer) void {
        _ = CloseHandle(ps.stop);
        if (ps.sd) |p| _ = LocalFree(p);
        std.heap.c_allocator.destroy(ps);
    }
};

const ServeCtx = struct {
    ps: *PipeServer,
    first: HANDLE,
};

fn serveLoop(ctx: *ServeCtx) void {
    const ps = ctx.ps;
    var cur = ctx.first;
    std.heap.c_allocator.destroy(ctx);
    defer {
        _ = CloseHandle(cur);
        ps.shutdownAndFree();
    }
    const ev = CreateEventW(null, 1, 0, null) orelse return;
    defer _ = CloseHandle(ev);
    const wname: [*:0]const u16 = @ptrCast(&ps.name_buf);

    while (true) {
        var ov: OVERLAPPED = .{ .hEvent = ev };
        var connected = false;
        if (ConnectNamedPipe(cur, &ov) != 0) {
            connected = true;
        } else {
            const e = GetLastError();
            if (e == ERROR_PIPE_CONNECTED) {
                connected = true;
            } else if (e == ERROR_IO_PENDING) {
                const hs = [2]HANDLE{ ev, ps.stop };
                var n: u32 = 0;
                if (WaitForMultipleObjects(2, &hs, 0, INFINITE) != WAIT_OBJECT_0) {
                    _ = CancelIoEx(cur, &ov);
                    _ = GetOverlappedResult(cur, &ov, &n, 1);
                    return;
                }
                connected = GetOverlappedResult(cur, &ov, &n, 1) != 0;
            }
        }
        // create the next pipe instance immediately
        const next = while (true) {
            if (createPipeInstance(wname, ps.sd, false)) |h| break h else |_| {}
            if (WaitForSingleObject(ps.stop, 500) == WAIT_OBJECT_0) return;
        };
        const client = cur;
        cur = next;
        if (!connected) {
            _ = CloseHandle(client);
            continue;
        }
        // connect to our own loopback listener so daemon.accept() receives it
        const s = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
        if (s == INVALID_SOCKET) {
            _ = CloseHandle(client);
            continue;
        }
        var la: sockaddr_in = .{ .sin_family = AF_INET, .sin_port = ps.port, .sin_addr = .{ 127, 0, 0, 1 } };
        if (connect(s, &la, @sizeOf(sockaddr_in)) != 0) {
            _ = closesocket(s);
            _ = CloseHandle(client);
            continue;
        }
        setNodelay(s);
        startBridge(client, s) catch {};
    }
}

// ------------------------------------------------------------------ Console

var saved_in_mode = std.atomic.Value(u32).init(std.math.maxInt(u32));
var saved_out_mode = std.atomic.Value(u32).init(std.math.maxInt(u32));
var saved_cp = std.atomic.Value(u32).init(0);

pub fn isConsole(h: HANDLE) bool {
    var m: u32 = 0;
    return GetConsoleMode(h, &m) != 0;
}

pub fn enableVtOutput() void {
    const ho = GetStdHandle(STD_OUTPUT_HANDLE);
    var m: u32 = 0;
    if (GetConsoleMode(ho, &m) != 0) {
        _ = SetConsoleMode(ho, m | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING);
    }
    _ = SetConsoleOutputCP(CP_UTF8);
}

pub fn consoleEnter() void {
    const hi = GetStdHandle(STD_INPUT_HANDLE);
    const ho = GetStdHandle(STD_OUTPUT_HANDLE);
    var mi: u32 = 0;
    if (GetConsoleMode(hi, &mi) != 0) {
        _ = saved_in_mode.cmpxchgStrong(std.math.maxInt(u32), mi, .seq_cst, .seq_cst);
        const raw = ENABLE_VIRTUAL_TERMINAL_INPUT | ENABLE_WINDOW_INPUT | ENABLE_PROCESSED_INPUT | ENABLE_EXTENDED_FLAGS;
        _ = SetConsoleMode(hi, raw);
    }
    var mo: u32 = 0;
    if (GetConsoleMode(ho, &mo) != 0) {
        _ = saved_out_mode.cmpxchgStrong(std.math.maxInt(u32), mo, .seq_cst, .seq_cst);
        _ = SetConsoleMode(ho, mo | ENABLE_PROCESSED_OUTPUT | ENABLE_VIRTUAL_TERMINAL_PROCESSING | DISABLE_NEWLINE_AUTO_RETURN);
        const cp = GetConsoleOutputCP();
        if (cp != CP_UTF8) {
            saved_cp.store(cp, .seq_cst);
            _ = SetConsoleOutputCP(CP_UTF8);
        }
    }
}

pub fn consoleLeave() void {
    const mi = saved_in_mode.swap(std.math.maxInt(u32), .seq_cst);
    if (mi != std.math.maxInt(u32)) _ = SetConsoleMode(GetStdHandle(STD_INPUT_HANDLE), mi);
    const mo = saved_out_mode.swap(std.math.maxInt(u32), .seq_cst);
    if (mo != std.math.maxInt(u32)) _ = SetConsoleMode(GetStdHandle(STD_OUTPUT_HANDLE), mo);
    const cp = saved_cp.swap(0, .seq_cst);
    if (cp != 0) _ = SetConsoleOutputCP(cp);
}

pub fn consoleSize() ?[2]usize {
    var info: CONSOLE_SCREEN_BUFFER_INFO = .{};
    if (GetConsoleScreenBufferInfo(GetStdHandle(STD_OUTPUT_HANDLE), &info) == 0) return null;
    const ww = @as(i32, info.srWindow.Right) - @as(i32, info.srWindow.Left) + 1;
    const hh = @as(i32, info.srWindow.Bottom) - @as(i32, info.srWindow.Top) + 1;
    if (ww > 0 and hh > 0) return .{ @intCast(ww), @intCast(hh) };
    return null;
}

const ReaderCtx = struct {
    keys_wr: SOCKET,
    wake_wr: SOCKET,
};

pub fn spawnConsoleReader(keys_wr: SOCKET, wake_wr: SOCKET) void {
    const ctx = std.heap.c_allocator.create(ReaderCtx) catch return;
    ctx.* = .{ .keys_wr = keys_wr, .wake_wr = wake_wr };
    const th = std.Thread.spawn(.{ .stack_size = 128 << 10 }, consoleReaderLoop, .{ctx}) catch {
        std.heap.c_allocator.destroy(ctx);
        return;
    };
    th.detach();
}

fn consoleReaderLoop(ctx: *ReaderCtx) void {
    const keys_wr = ctx.keys_wr;
    const wake_wr = ctx.wake_wr;
    std.heap.c_allocator.destroy(ctx);
    defer _ = closesocket(keys_wr);
    const hi = GetStdHandle(STD_INPUT_HANDLE);
    if (!isConsole(hi)) {
        var buf: [256]u8 = undefined;
        while (true) {
            var n: u32 = 0;
            if (ReadFile(hi, &buf, buf.len, &n, null) == 0 or n == 0) return;
            var off: usize = 0;
            while (off < n) {
                const k = send(keys_wr, buf[off..].ptr, @intCast(n - off), 0);
                if (k <= 0) return;
                off += @intCast(k);
            }
        }
    }
    var recs: [64]INPUT_RECORD = undefined;
    var out: [512]u8 = undefined;
    var high: u16 = 0;
    while (true) {
        var n: u32 = 0;
        if (ReadConsoleInputW(hi, &recs, recs.len, &n) == 0) return;
        var olen: usize = 0;
        var resized = false;
        for (recs[0..n]) |r| {
            if (r.EventType == KEY_EVENT and r.bKeyDown != 0 and r.UnicodeChar != 0) {
                const ch = r.UnicodeChar;
                var cp: u21 = 0;
                if (ch >= 0xD800 and ch < 0xDC00) {
                    high = ch;
                    continue;
                } else if (ch >= 0xDC00 and ch < 0xE000 and high != 0) {
                    cp = 0x10000 + ((@as(u21, high - 0xD800) << 10) | @as(u21, ch - 0xDC00));
                    high = 0;
                } else {
                    cp = ch;
                    high = 0;
                }
                var enc: [4]u8 = undefined;
                const elen = std.unicode.utf8Encode(cp, &enc) catch continue;
                const reps = @max(r.wRepeatCount, 1);
                for (0..reps) |_| {
                    if (olen + elen <= out.len) {
                        @memcpy(out[olen..][0..elen], enc[0..elen]);
                        olen += elen;
                    }
                }
            } else if (r.EventType == WINDOW_BUFFER_SIZE_EVENT) {
                resized = true;
            }
        }
        if (olen > 0) {
            var off: usize = 0;
            while (off < olen) {
                const k = send(keys_wr, out[off..].ptr, @intCast(olen - off), 0);
                if (k <= 0) return;
                off += @intCast(k);
            }
        }
        if (resized and wake_wr != INVALID_SOCKET) {
            var b = [1]u8{'r'};
            _ = send(wake_wr, &b, 1, 0);
        }
    }
}

// ------------------------------------------------------------------ Process scan

pub const WinProc = struct {
    pid: u32,
    ppid: u32,
    name: []const u8,
    start: u64,
    cpu_ns: u64,
    mem: u64,
    rd: u64,
    wr: u64,
    threads: u32,
    state: u8,
    runnable: u32,
};

pub fn scanProcs(gpa: std.mem.Allocator, buf: *std.ArrayList(u64), ctx: anytype, comptime cb: fn (@TypeOf(ctx), WinProc) void) bool {
    if (buf.items.len == 0) {
        buf.resize(gpa, 64 * 1024) catch return false;
    }
    var ok = false;
    for (0..5) |_| {
        var ret: u32 = 0;
        const st = NtQuerySystemInformation(SystemProcessInformation, @ptrCast(buf.items.ptr), @intCast(buf.items.len * 8), &ret);
        if (st == STATUS_INFO_LENGTH_MISMATCH) {
            const want = (@max(@as(usize, ret), buf.items.len * 8) * 5 / 4 + 7) / 8;
            buf.resize(gpa, want) catch return false;
            continue;
        }
        ok = (st == 0);
        break;
    }
    if (!ok) return false;

    const base: [*]const u8 = @ptrCast(buf.items.ptr);
    const total = buf.items.len * 8;
    var off: usize = 0;
    var name_buf: [260]u8 = undefined;
    while (off + @sizeOf(SYSTEM_PROCESS_INFORMATION) <= total) {
        const e: *const SYSTEM_PROCESS_INFORMATION = @ptrCast(@alignCast(base + off));
        const pid: u32 = @truncate(e.UniqueProcessId);
        if (pid != 0) {
            const name = if (e.ImageName.Buffer) |b| fromWide(&name_buf, b[0 .. e.ImageName.Length / 2]) else "";
            var state: u8 = 'S';
            var runnable: u32 = 0;
            const nt: usize = e.NumberOfThreads;
            const tsz = @sizeOf(SYSTEM_THREAD_INFORMATION);
            const t0 = off + @sizeOf(SYSTEM_PROCESS_INFORMATION);
            if (nt > 0 and t0 + nt * tsz <= total) {
                var suspended: usize = 0;
                for (0..nt) |k| {
                    const th: *const SYSTEM_THREAD_INFORMATION = @ptrCast(@alignCast(base + t0 + k * tsz));
                    if (th.ThreadState == 1 or th.ThreadState == 2 or th.ThreadState == 7) {
                        state = 'R';
                        runnable += 1;
                    } else if (th.ThreadState == 5 and th.WaitReason == 5) {
                        suspended += 1;
                    }
                }
                if (state != 'R' and suspended == nt) state = 'T';
            }
            const user_t: u64 = @intCast(@max(e.UserTime, 0));
            const kern_t: u64 = @intCast(@max(e.KernelTime, 0));
            cb(ctx, .{
                .pid = pid,
                .ppid = @truncate(e.InheritedFromUniqueProcessId),
                .name = name,
                .start = @intCast(@max(e.CreateTime, 0)),
                .cpu_ns = (user_t + kern_t) * 100,
                .mem = @intCast(@max(e.WorkingSetPrivateSize, 0)),
                .rd = @intCast(@max(e.ReadTransferCount, 0)),
                .wr = @intCast(@max(e.WriteTransferCount, 0)),
                .threads = e.NumberOfThreads,
                .state = state,
                .runnable = runnable,
            });
        }
        if (e.NextEntryOffset == 0) break;
        off += e.NextEntryOffset;
    }
    return true;
}

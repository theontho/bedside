//! Hand-declared Win32 and Native API functions and structures (the crate
//! links no Windows bindings crate, as it links no CoreFoundation crate on
//! macOS). Only what bedside calls; layouts are the x86_64/aarch64 ones.
#![allow(non_snake_case, non_camel_case_types, non_upper_case_globals, clippy::upper_case_acronyms, dead_code)]

use std::ffi::c_void;

pub type BOOL = i32;
pub type HANDLE = *mut c_void;
pub type HMODULE = *mut c_void;
pub type FARPROC = *mut c_void;
pub type SOCKET = usize;
pub type HKEY = *mut c_void;
pub const INVALID_HANDLE_VALUE: HANDLE = -1isize as HANDLE;
pub const INVALID_SOCKET: SOCKET = !0;
pub const LOAD_LIBRARY_SEARCH_DLL_LOAD_DIR: u32 = 0x0000_0100;
pub const LOAD_LIBRARY_SEARCH_SYSTEM32: u32 = 0x0000_0800;

#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct FILETIME {
    pub lo: u32,
    pub hi: u32,
}

impl FILETIME {
    pub fn u64(self) -> u64 {
        (self.hi as u64) << 32 | self.lo as u64
    }
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct MEMORYSTATUSEX {
    pub dwLength: u32,
    pub dwMemoryLoad: u32,
    pub ullTotalPhys: u64,
    pub ullAvailPhys: u64,
    pub ullTotalPageFile: u64,
    pub ullAvailPageFile: u64,
    pub ullTotalVirtual: u64,
    pub ullAvailVirtual: u64,
    pub ullAvailExtendedVirtual: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct PERFORMANCE_INFORMATION {
    pub cb: u32,
    pub CommitTotal: usize,
    pub CommitLimit: usize,
    pub CommitPeak: usize,
    pub PhysicalTotal: usize,
    pub PhysicalAvailable: usize,
    pub SystemCache: usize,
    pub KernelTotal: usize,
    pub KernelPaged: usize,
    pub KernelNonpaged: usize,
    pub PageSize: usize,
    pub HandleCount: u32,
    pub ProcessCount: u32,
    pub ThreadCount: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct PROCESS_MEMORY_COUNTERS_EX {
    pub cb: u32,
    pub PageFaultCount: u32,
    pub PeakWorkingSetSize: usize,
    pub WorkingSetSize: usize,
    pub QuotaPeakPagedPoolUsage: usize,
    pub QuotaPagedPoolUsage: usize,
    pub QuotaPeakNonPagedPoolUsage: usize,
    pub QuotaNonPagedPoolUsage: usize,
    pub PagefileUsage: usize,
    pub PeakPagefileUsage: usize,
    pub PrivateUsage: usize,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct IO_COUNTERS {
    pub ReadOperationCount: u64,
    pub WriteOperationCount: u64,
    pub OtherOperationCount: u64,
    pub ReadTransferCount: u64,
    pub WriteTransferCount: u64,
    pub OtherTransferCount: u64,
}

/// NtQuerySystemInformation(SystemProcessorPerformanceInformation): one per
/// logical processor, 100 ns units; KernelTime includes IdleTime.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug)]
pub struct SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION {
    pub IdleTime: i64,
    pub KernelTime: i64,
    pub UserTime: i64,
    pub DpcTime: i64,
    pub InterruptTime: i64,
    pub InterruptCount: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct UNICODE_STRING {
    pub Length: u16,
    pub MaximumLength: u16,
    pub Buffer: *mut u16,
}

/// NtQuerySystemInformation(SystemProcessInformation): a chain of these,
/// each followed by NumberOfThreads SYSTEM_THREAD_INFORMATION.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct SYSTEM_PROCESS_INFORMATION {
    pub NextEntryOffset: u32,
    pub NumberOfThreads: u32,
    pub WorkingSetPrivateSize: i64,
    pub HardFaultCount: u32,
    pub NumberOfThreadsHighWatermark: u32,
    pub CycleTime: u64,
    pub CreateTime: i64,
    pub UserTime: i64,
    pub KernelTime: i64,
    pub ImageName: UNICODE_STRING,
    pub BasePriority: i32,
    pub UniqueProcessId: usize,
    pub InheritedFromUniqueProcessId: usize,
    pub HandleCount: u32,
    pub SessionId: u32,
    pub UniqueProcessKey: usize,
    pub PeakVirtualSize: usize,
    pub VirtualSize: usize,
    pub PageFaultCount: u32,
    pub PeakWorkingSetSize: usize,
    pub WorkingSetSize: usize,
    pub QuotaPeakPagedPoolUsage: usize,
    pub QuotaPagedPoolUsage: usize,
    pub QuotaPeakNonPagedPoolUsage: usize,
    pub QuotaNonPagedPoolUsage: usize,
    pub PagefileUsage: usize,
    pub PeakPagefileUsage: usize,
    pub PrivatePageCount: usize,
    pub ReadOperationCount: i64,
    pub WriteOperationCount: i64,
    pub OtherOperationCount: i64,
    pub ReadTransferCount: i64,
    pub WriteTransferCount: i64,
    pub OtherTransferCount: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct SYSTEM_THREAD_INFORMATION {
    pub KernelTime: i64,
    pub UserTime: i64,
    pub CreateTime: i64,
    pub WaitTime: u32,
    pub StartAddress: *mut c_void,
    pub UniqueProcess: usize,
    pub UniqueThread: usize,
    pub Priority: i32,
    pub BasePriority: i32,
    pub ContextSwitches: u32,
    pub ThreadState: u32,
    pub WaitReason: u32,
}

#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(std::mem::size_of::<SYSTEM_PROCESS_INFORMATION>() == 256);
    assert!(std::mem::size_of::<SYSTEM_THREAD_INFORMATION>() == 80);
    assert!(std::mem::size_of::<MIB_IF_ROW2>() == 1352);
    assert!(std::mem::offset_of!(MIB_IF_ROW2, InterfaceLuid) == 0);
    assert!(std::mem::offset_of!(MIB_IF_ROW2, InterfaceIndex) == 8);
    assert!(std::mem::offset_of!(MIB_IF_ROW2, Alias) == 28);
    assert!(std::mem::offset_of!(MIB_IF_ROW2, Description) == 542);
    assert!(std::mem::offset_of!(MIB_IF_ROW2, PhysicalAddressLength) == 1056);
    assert!(std::mem::offset_of!(MIB_IF_ROW2, PhysicalAddress) == 1060);
    assert!(std::mem::offset_of!(MIB_IF_ROW2, Type) == 1128);
    assert!(std::mem::offset_of!(MIB_IF_ROW2, InterfaceAndOperStatusFlags) == 1152);
    assert!(std::mem::offset_of!(MIB_IF_ROW2, InOctets) == 1208);
    assert!(std::mem::offset_of!(MIB_IF_ROW2, OutOctets) == 1280);
    assert!(std::mem::size_of::<DISK_PERFORMANCE>() == 88);
    assert!(std::mem::size_of::<MIB_TCPSTATS_LH>() == 60);
    assert!(std::mem::offset_of!(MIB_TCPSTATS_LH, dwActiveOpens) == 16);
    assert!(std::mem::offset_of!(MIB_TCPSTATS_LH, dwPassiveOpens) == 20);
    assert!(std::mem::offset_of!(MIB_TCPSTATS_LH, dwCurrEstab) == 32);
    assert!(std::mem::offset_of!(MIB_TCPSTATS_LH, dwRetransSegs) == 44);
    assert!(std::mem::size_of::<SERVICE_STATUS>() == 28);
    assert!(std::mem::size_of::<PROCESS_BASIC_INFORMATION>() == 48);
    assert!(std::mem::offset_of!(PROCESS_BASIC_INFORMATION, PebBaseAddress) == 8);
    assert!(std::mem::size_of::<PROCESS_HANDLE_TABLE_ENTRY_INFO>() == 40);
    assert!(std::mem::size_of::<IO_STATUS_BLOCK>() == 16);
    assert!(std::mem::size_of::<FILE_FS_DEVICE_INFORMATION>() == 8);
    assert!(std::mem::size_of::<SERVICE_STATUS_PROCESS>() == 36);
    assert!(std::mem::size_of::<ENUM_SERVICE_STATUS_PROCESSW>() == 56);
    assert!(std::mem::size_of::<SYSTEMTIME>() == 16);
    assert!(std::mem::size_of::<DYNAMIC_TIME_ZONE_INFORMATION>() == 432);
};

pub const SystemPerformanceInformation: u32 = 2;
pub const SystemProcessInformation: u32 = 5;
pub const SystemProcessorPerformanceInformation: u32 = 8;
pub const ProcessHandleInformation: u32 = 51;
pub const ProcessCommandLineInformation: u32 = 60;
pub const STATUS_INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;

pub const PROCESS_DUP_HANDLE: u32 = 0x0040;
pub const THREAD_QUERY_LIMITED_INFORMATION: u32 = 0x0800;
pub const DUPLICATE_SAME_ACCESS: u32 = 0x0002;
pub const FileFsDeviceInformation: u32 = 4;
pub const FILE_DEVICE_DISK: u32 = 0x0000_0007;
pub const FILE_DEVICE_DISK_FILE_SYSTEM: u32 = 0x0000_0008;
pub const FILE_DEVICE_NAMED_PIPE: u32 = 0x0000_0011;
pub const FILE_DEVICE_NETWORK: u32 = 0x0000_0012;
pub const FILE_DEVICE_NETWORK_FILE_SYSTEM: u32 = 0x0000_0014;
pub const FILE_DEVICE_CONSOLE: u32 = 0x0000_0050;

pub const ProcessPowerThrottling: u32 = 4;
pub const PROCESS_POWER_THROTTLING_CURRENT_VERSION: u32 = 1;
pub const PROCESS_POWER_THROTTLING_EXECUTION_SPEED: u32 = 0x1;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct PROCESS_POWER_THROTTLING_STATE {
    pub Version: u32,
    pub ControlMask: u32,
    pub StateMask: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PROCESS_HANDLE_TABLE_ENTRY_INFO {
    pub HandleValue: HANDLE,
    pub HandleCount: usize,
    pub PointerCount: usize,
    pub GrantedAccess: u32,
    pub ObjectTypeIndex: u32,
    pub HandleAttributes: u32,
    pub Reserved: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PROCESS_HANDLE_SNAPSHOT_INFORMATION {
    pub NumberOfHandles: usize,
    pub Reserved: usize,
    pub Handles: [PROCESS_HANDLE_TABLE_ENTRY_INFO; 1],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct IO_STATUS_BLOCK {
    pub status_or_ptr: usize,
    pub information: usize,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct FILE_FS_DEVICE_INFORMATION {
    pub DeviceType: u32,
    pub Characteristics: u32,
}

/// KWAIT_REASON values indicating a thread is waiting on memory/paging I/O.
pub const WAIT_FREE_PAGE: u32 = 1;
pub const WAIT_PAGE_IN: u32 = 2;
pub const WAIT_SUSPENDED: u32 = 5;
pub const WAIT_WR_FREE_PAGE: u32 = 8;
pub const WAIT_WR_PAGE_IN: u32 = 9;
pub const WAIT_WR_PAGE_OUT: u32 = 19;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SYSTEMTIME {
    pub wYear: u16,
    pub wMonth: u16,
    pub wDayOfWeek: u16,
    pub wDay: u16,
    pub wHour: u16,
    pub wMinute: u16,
    pub wSecond: u16,
    pub wMilliseconds: u16,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct DYNAMIC_TIME_ZONE_INFORMATION {
    pub Bias: i32,
    pub StandardName: [u16; 32],
    pub StandardDate: SYSTEMTIME,
    pub StandardBias: i32,
    pub DaylightName: [u16; 32],
    pub DaylightDate: SYSTEMTIME,
    pub DaylightBias: i32,
    pub TimeZoneKeyName: [u16; 128],
    pub DynamicDaylightTimeDisabled: u8,
}

pub const TIME_ZONE_ID_INVALID: u32 = u32::MAX;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct PROCESSOR_POWER_INFORMATION {
    pub Number: u32,
    pub MaxMhz: u32,
    pub CurrentMhz: u32,
    pub MhzLimit: u32,
    pub MaxIdleState: u32,
    pub CurrentIdleState: u32,
}
pub const ProcessorInformation: u32 = 11;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SYSTEM_POWER_STATUS {
    pub ACLineStatus: u8,
    pub BatteryFlag: u8,
    pub BatteryLifePercent: u8,
    pub SystemStatusFlag: u8,
    pub BatteryLifeTime: u32,
    pub BatteryFullLifeTime: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct GUID {
    pub d1: u32,
    pub d2: u16,
    pub d3: u16,
    pub d4: [u8; 8],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct MIB_IF_ROW2 {
    pub InterfaceLuid: u64,
    pub InterfaceIndex: u32,
    pub InterfaceGuid: GUID,
    pub Alias: [u16; 257],
    pub Description: [u16; 257],
    pub PhysicalAddressLength: u32,
    pub PhysicalAddress: [u8; 32],
    pub PermanentPhysicalAddress: [u8; 32],
    pub Mtu: u32,
    pub Type: u32,
    pub TunnelType: u32,
    pub MediaType: u32,
    pub PhysicalMediumType: u32,
    pub AccessType: u32,
    pub DirectionType: u32,
    /// bit 0 HardwareInterface, 1 FilterInterface, 2 ConnectorPresent, ...
    pub InterfaceAndOperStatusFlags: u8,
    pub OperStatus: u32,
    pub AdminStatus: u32,
    pub MediaConnectState: u32,
    pub NetworkGuid: GUID,
    pub ConnectionType: u32,
    pub TransmitLinkSpeed: u64,
    pub ReceiveLinkSpeed: u64,
    pub InOctets: u64,
    pub InUcastPkts: u64,
    pub InNUcastPkts: u64,
    pub InDiscards: u64,
    pub InErrors: u64,
    pub InUnknownProtos: u64,
    pub InUcastOctets: u64,
    pub InMulticastOctets: u64,
    pub InBroadcastOctets: u64,
    pub OutOctets: u64,
    pub OutUcastPkts: u64,
    pub OutNUcastPkts: u64,
    pub OutDiscards: u64,
    pub OutErrors: u64,
    pub OutUcastOctets: u64,
    pub OutMulticastOctets: u64,
    pub OutBroadcastOctets: u64,
    pub OutQLen: u64,
}

#[repr(C)]
pub struct MIB_IF_TABLE2 {
    pub NumEntries: u32,
    pub Table: [MIB_IF_ROW2; 1],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct MIB_IPADDRROW {
    pub dwAddr: u32,
    pub dwIndex: u32,
    pub dwMask: u32,
    pub dwBCastAddr: u32,
    pub dwReasmSize: u32,
    pub unused1: u16,
    pub wType: u16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct DISK_PERFORMANCE {
    pub BytesRead: i64,
    pub BytesWritten: i64,
    pub ReadTime: i64,
    pub WriteTime: i64,
    pub IdleTime: i64,
    pub ReadCount: u32,
    pub WriteCount: u32,
    pub QueueDepth: u32,
    pub SplitCount: u32,
    pub QueryTime: i64,
    pub StorageDeviceNumber: u32,
    pub StorageManagerName: [u16; 8],
}
pub const IOCTL_DISK_PERFORMANCE: u32 = 0x0007_0020;
/// `CTL_CODE(IOCTL_VOLUME_BASE = 'V' = 0x56, 0, METHOD_BUFFERED = 0, FILE_ANY_ACCESS = 0)`.
pub const IOCTL_VOLUME_GET_VOLUME_DISK_EXTENTS: u32 = 0x0056_0000;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct MIB_TCPSTATS_LH {
    pub dwRtoAlgorithm: u32,
    pub dwRtoMin: u32,
    pub dwRtoMax: u32,
    pub dwMaxConn: u32,
    pub dwActiveOpens: u32,
    pub dwPassiveOpens: u32,
    pub dwAttemptFails: u32,
    pub dwEstabResets: u32,
    pub dwCurrEstab: u32,
    pub dwInSegs: u32,
    pub dwOutSegs: u32,
    pub dwRetransSegs: u32,
    pub dwInErrs: u32,
    pub dwOutRsts: u32,
    pub dwNumConns: u32,
}

// console
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct COORD {
    pub X: i16,
    pub Y: i16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SMALL_RECT {
    pub Left: i16,
    pub Top: i16,
    pub Right: i16,
    pub Bottom: i16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct CONSOLE_SCREEN_BUFFER_INFO {
    pub dwSize: COORD,
    pub dwCursorPosition: COORD,
    pub wAttributes: u16,
    pub srWindow: SMALL_RECT,
    pub dwMaximumWindowSize: COORD,
}

/// INPUT_RECORD with the KEY_EVENT_RECORD arm of the union spelled out (the
/// other arms are read through it as raw words).
#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct INPUT_RECORD {
    pub EventType: u16,
    pub bKeyDown: i32,
    pub wRepeatCount: u16,
    pub wVirtualKeyCode: u16,
    pub wVirtualScanCode: u16,
    pub UnicodeChar: u16,
    pub dwControlKeyState: u32,
}
pub const KEY_EVENT: u16 = 1;
pub const WINDOW_BUFFER_SIZE_EVENT: u16 = 4;

pub const STD_INPUT_HANDLE: u32 = -10i32 as u32;
pub const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
pub const STD_ERROR_HANDLE: u32 = -12i32 as u32;
pub const ENABLE_PROCESSED_INPUT: u32 = 0x1;
pub const ENABLE_LINE_INPUT: u32 = 0x2;
pub const ENABLE_ECHO_INPUT: u32 = 0x4;
pub const ENABLE_WINDOW_INPUT: u32 = 0x8;
pub const ENABLE_MOUSE_INPUT: u32 = 0x10;
pub const ENABLE_QUICK_EDIT_MODE: u32 = 0x40;
pub const ENABLE_EXTENDED_FLAGS: u32 = 0x80;
pub const ENABLE_VIRTUAL_TERMINAL_INPUT: u32 = 0x200;
pub const ENABLE_PROCESSED_OUTPUT: u32 = 0x1;
pub const ENABLE_VIRTUAL_TERMINAL_PROCESSING: u32 = 0x4;
pub const DISABLE_NEWLINE_AUTO_RETURN: u32 = 0x8;
pub const CP_UTF8: u32 = 65001;

// processes
pub const PROCESS_TERMINATE: u32 = 0x0001;
pub const PROCESS_SET_INFORMATION: u32 = 0x0200;
pub const PROCESS_QUERY_INFORMATION: u32 = 0x0400;
pub const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
pub const SYNCHRONIZE: u32 = 0x0010_0000;
pub const WAIT_OBJECT_0: u32 = 0;
pub const WAIT_TIMEOUT: u32 = 0x102;
pub const STILL_ACTIVE: u32 = 259;

// files
pub const GENERIC_READ: u32 = 0x8000_0000;
pub const FILE_SHARE_READ: u32 = 1;
pub const FILE_SHARE_WRITE: u32 = 2;
pub const FILE_SHARE_DELETE: u32 = 4;
pub const OPEN_EXISTING: u32 = 3;
pub const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;

/// GetFileInformationByHandle's answer (FILETIMEs as two DWORDs each).
#[repr(C)]
#[derive(Default)]
pub struct BY_HANDLE_FILE_INFORMATION {
    pub dwFileAttributes: u32,
    pub ftCreationTime: [u32; 2],
    pub ftLastAccessTime: [u32; 2],
    pub ftLastWriteTime: [u32; 2],
    pub dwVolumeSerialNumber: u32,
    pub nFileSizeHigh: u32,
    pub nFileSizeLow: u32,
    pub nNumberOfLinks: u32,
    pub nFileIndexHigh: u32,
    pub nFileIndexLow: u32,
}
pub const DRIVE_FIXED: u32 = 3;
pub const DRIVE_REMOVABLE: u32 = 2;

// registry
pub const HKEY_LOCAL_MACHINE: HKEY = 0x8000_0002_usize as HKEY;
pub const RRF_RT_REG_SZ: u32 = 0x2;
pub const RRF_RT_REG_DWORD: u32 = 0x10;
pub const KEY_READ: u32 = 0x0002_0019;
pub const REG_BINARY: u32 = 3;

// computer name
pub const ComputerNameDnsHostname: u32 = 1;

// sockets
pub const AF_INET: i32 = 2;
pub const AF_INET6: i32 = 23;
pub const SOCK_STREAM: i32 = 1;
pub const SOCK_DGRAM: i32 = 2;
pub const SOL_SOCKET: i32 = 0xffff;
pub const SO_REUSEADDR: i32 = 4;
pub const IPPROTO_IP: i32 = 0;
pub const IP_MULTICAST_IF: i32 = 9;
pub const FIONBIO: i32 = 0x8004_667E_u32 as i32;
pub const WSA_FLAG_OVERLAPPED: u32 = 0x01;
pub const WSA_FLAG_NO_HANDLE_INHERIT: u32 = 0x80;
pub const WSAEWOULDBLOCK: i32 = 10035;
pub const WSAEINPROGRESS: i32 = 10036;
pub const SOMAXCONN: i32 = 0x7fff_ffff;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct sockaddr_in {
    pub sin_family: u16,
    pub sin_port: u16,
    pub sin_addr: [u8; 4],
    pub sin_zero: [u8; 8],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct sockaddr_in6 {
    pub sin6_family: u16,
    pub sin6_port: u16,
    pub sin6_flowinfo: u32,
    pub sin6_addr: [u8; 16],
    pub sin6_scope_id: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct WSAPOLLFD {
    pub fd: isize,
    pub events: i16,
    pub revents: i16,
}

pub type CtrlHandler = unsafe extern "system" fn(u32) -> BOOL;

#[link(name = "kernel32")]
unsafe extern "system" {
    pub fn GetLastError() -> u32;
    pub fn CloseHandle(h: HANDLE) -> BOOL;
    pub fn QueryPerformanceCounter(c: *mut i64) -> BOOL;
    pub fn QueryPerformanceFrequency(f: *mut i64) -> BOOL;
    pub fn GetTickCount64() -> u64;
    pub fn QueryUnbiasedInterruptTime(t: *mut u64) -> BOOL;
    pub fn GetCurrentThread() -> HANDLE;
    pub fn QueryThreadCycleTime(h: HANDLE, cycles: *mut u64) -> BOOL;
    pub fn QueryProcessCycleTime(h: HANDLE, cycles: *mut u64) -> BOOL;
    pub fn GetCurrentProcess() -> HANDLE;
    pub fn LocalFree(p: *mut c_void) -> *mut c_void;
    pub fn GetThreadTimes(h: HANDLE, c: *mut FILETIME, e: *mut FILETIME, k: *mut FILETIME, u: *mut FILETIME) -> BOOL;
    pub fn GetProcessTimes(h: HANDLE, c: *mut FILETIME, e: *mut FILETIME, k: *mut FILETIME, u: *mut FILETIME) -> BOOL;
    pub fn GetSystemTimes(idle: *mut FILETIME, kernel: *mut FILETIME, user: *mut FILETIME) -> BOOL;
    pub fn GetSystemTimeAsFileTime(t: *mut FILETIME);
    pub fn GlobalMemoryStatusEx(m: *mut MEMORYSTATUSEX) -> BOOL;
    pub fn K32GetPerformanceInfo(p: *mut PERFORMANCE_INFORMATION, cb: u32) -> BOOL;
    pub fn K32GetProcessMemoryInfo(h: HANDLE, p: *mut PROCESS_MEMORY_COUNTERS_EX, cb: u32) -> BOOL;
    pub fn GetProcessIoCounters(h: HANDLE, io: *mut IO_COUNTERS) -> BOOL;
    pub fn GetActiveProcessorCount(group: u16) -> u32;
    pub fn GetActiveProcessorGroupCount() -> u16;
    pub fn GetSystemCpuSetInformation(info: *mut c_void, buf_len: u32, ret_len: *mut u32, proc: HANDLE, flags: u32) -> BOOL;
    pub fn GetComputerNameExW(kind: u32, buf: *mut u16, n: *mut u32) -> BOOL;
    pub fn OpenProcess(access: u32, inherit: BOOL, pid: u32) -> HANDLE;
    pub fn OpenThread(access: u32, inherit: BOOL, tid: u32) -> HANDLE;
    pub fn DuplicateHandle(src_proc: HANDLE, src: HANDLE, dst_proc: HANDLE, dst: *mut HANDLE, access: u32, inherit: BOOL, opts: u32) -> BOOL;
    pub fn GetFinalPathNameByHandleW(h: HANDLE, buf: *mut u16, len: u32, flags: u32) -> u32;
    pub fn TerminateProcess(h: HANDLE, code: u32) -> BOOL;
    pub fn GetExitCodeProcess(h: HANDLE, code: *mut u32) -> BOOL;
    pub fn GetPriorityClass(h: HANDLE) -> u32;
    pub fn SetPriorityClass(h: HANDLE, class: u32) -> BOOL;
    pub fn QueryFullProcessImageNameW(h: HANDLE, flags: u32, buf: *mut u16, n: *mut u32) -> BOOL;
    pub fn WaitForSingleObject(h: HANDLE, ms: u32) -> u32;
    pub fn GetSystemPowerStatus(s: *mut SYSTEM_POWER_STATUS) -> BOOL;
    pub fn GetCurrentThreadId() -> u32;
    pub fn FindFirstVolumeW(name: *mut u16, len: u32) -> HANDLE;
    pub fn FindNextVolumeW(find: HANDLE, name: *mut u16, len: u32) -> BOOL;
    pub fn FindVolumeClose(find: HANDLE) -> BOOL;
    pub fn GetVolumeNameForVolumeMountPointW(mount: *const u16, name: *mut u16, len: u32) -> BOOL;
    pub fn GetVolumePathNamesForVolumeNameW(volume: *const u16, names: *mut u16, len: u32, needed: *mut u32) -> BOOL;
    pub fn GetLogicalDriveStringsW(n: u32, buf: *mut u16) -> u32;
    pub fn GetDriveTypeW(root: *const u16) -> u32;
    pub fn GetDiskFreeSpaceExW(root: *const u16, avail: *mut u64, total: *mut u64, free: *mut u64) -> BOOL;
    pub fn GetVolumeInformationW(
        root: *const u16,
        name: *mut u16,
        name_n: u32,
        serial: *mut u32,
        max_comp: *mut u32,
        flags: *mut u32,
        fs: *mut u16,
        fs_n: u32,
    ) -> BOOL;
    pub fn GetFileInformationByHandle(h: HANDLE, info: *mut BY_HANDLE_FILE_INFORMATION) -> BOOL;
    pub fn CreateFileW(name: *const u16, access: u32, share: u32, sa: *mut c_void, disp: u32, flags: u32, tmpl: HANDLE) -> HANDLE;
    pub fn DeviceIoControl(h: HANDLE, code: u32, inb: *mut c_void, in_n: u32, outb: *mut c_void, out_n: u32, ret: *mut u32, ov: *mut c_void) -> BOOL;
    pub fn GetStdHandle(which: u32) -> HANDLE;
    pub fn SetStdHandle(which: u32, h: HANDLE) -> BOOL;
    pub fn GetConsoleProcessList(list: *mut u32, n: u32) -> u32;
    pub fn FreeConsole() -> BOOL;
    pub fn GetConsoleMode(h: HANDLE, mode: *mut u32) -> BOOL;
    pub fn SetConsoleMode(h: HANDLE, mode: u32) -> BOOL;
    pub fn GetConsoleScreenBufferInfo(h: HANDLE, info: *mut CONSOLE_SCREEN_BUFFER_INFO) -> BOOL;
    pub fn ReadConsoleInputW(h: HANDLE, buf: *mut INPUT_RECORD, n: u32, read: *mut u32) -> BOOL;
    pub fn GetConsoleOutputCP() -> u32;
    pub fn SetConsoleOutputCP(cp: u32) -> BOOL;
    pub fn GetConsoleTitleW(buf: *mut u16, n: u32) -> u32;
    pub fn SetConsoleTitleW(title: *const u16) -> BOOL;
    pub fn GetConsoleCP() -> u32;
    pub fn SetConsoleCP(cp: u32) -> BOOL;
    pub fn SetConsoleCtrlHandler(h: Option<CtrlHandler>, add: BOOL) -> BOOL;
    pub fn GetFileType(h: HANDLE) -> u32;
    pub fn ReadFile(h: HANDLE, buf: *mut u8, n: u32, read: *mut u32, ov: *mut c_void) -> BOOL;
    pub fn WriteFile(h: HANDLE, buf: *const u8, n: u32, written: *mut u32, ov: *mut c_void) -> BOOL;
    pub fn FileTimeToLocalFileTime(ft: *const FILETIME, local: *mut FILETIME) -> BOOL;
    pub fn GetDynamicTimeZoneInformation(info: *mut DYNAMIC_TIME_ZONE_INFORMATION) -> u32;
}

#[link(name = "advapi32")]
unsafe extern "system" {
    pub fn RegGetValueW(key: HKEY, sub: *const u16, value: *const u16, flags: u32, ty: *mut u32, data: *mut c_void, n: *mut u32) -> i32;
    pub fn RegOpenKeyExW(key: HKEY, sub: *const u16, opts: u32, sam: u32, out: *mut HKEY) -> i32;
    pub fn RegEnumKeyExW(
        key: HKEY,
        idx: u32,
        name: *mut u16,
        name_len: *mut u32,
        reserved: *mut u32,
        class: *mut u16,
        class_len: *mut u32,
        last_write: *mut c_void,
    ) -> i32;
    pub fn RegEnumValueW(key: HKEY, idx: u32, name: *mut u16, name_len: *mut u32, reserved: *mut u32, ty: *mut u32, data: *mut u8, data_len: *mut u32) -> i32;
    pub fn RegCloseKey(key: HKEY) -> i32;
}

#[link(name = "ntdll")]
unsafe extern "system" {
    pub fn NtQuerySystemInformation(class: u32, buf: *mut c_void, n: u32, ret: *mut u32) -> i32;
    pub fn NtQueryInformationProcess(h: HANDLE, class: u32, buf: *mut c_void, n: u32, ret: *mut u32) -> i32;
    pub fn NtQueryVolumeInformationFile(h: HANDLE, iosb: *mut IO_STATUS_BLOCK, fs_info: *mut c_void, len: u32, class: u32) -> i32;
}

#[link(name = "powrprof")]
unsafe extern "system" {
    pub fn CallNtPowerInformation(level: u32, inb: *mut c_void, in_n: u32, outb: *mut c_void, out_n: u32) -> i32;
    pub fn PowerGetActiveScheme(user_key: HANDLE, active_policy: *mut *mut GUID) -> u32;
    pub fn PowerReadFriendlyName(root_key: HANDLE, scheme: *const GUID, subgroup: *const GUID, setting: *const GUID, buf: *mut u8, buf_size: *mut u32) -> u32;
}

#[link(name = "iphlpapi")]
unsafe extern "system" {
    pub fn GetIfEntry2(row: *mut MIB_IF_ROW2) -> u32;
    pub fn GetIfTable2(t: *mut *mut MIB_IF_TABLE2) -> u32;
    pub fn FreeMibTable(p: *mut c_void);
    pub fn GetIpAddrTable(t: *mut u8, n: *mut u32, order: BOOL) -> u32;
    pub fn GetExtendedTcpTable(t: *mut c_void, n: *mut u32, order: BOOL, af: u32, class: u32, reserved: u32) -> u32;
    pub fn GetExtendedUdpTable(t: *mut c_void, n: *mut u32, order: BOOL, af: u32, class: u32, reserved: u32) -> u32;
    pub fn GetTcpStatisticsEx(stats: *mut MIB_TCPSTATS_LH, family: u32) -> u32;
}
/// TCP_TABLE_CLASS: listening sockets with their owning pid
pub const TCP_TABLE_OWNER_PID_LISTENER: u32 = 3;
/// UDP_TABLE_CLASS: every UDP socket with its owning pid
pub const UDP_TABLE_OWNER_PID: u32 = 1;
pub const ERROR_FILE_NOT_FOUND: u32 = 2;
pub const ERROR_INSUFFICIENT_BUFFER: u32 = 122;

#[link(name = "ws2_32")]
unsafe extern "system" {
    pub fn WSAStartup(ver: u16, data: *mut u8) -> i32;
    pub fn WSAGetLastError() -> i32;
    pub fn WSASocketW(af: i32, ty: i32, proto: i32, info: *mut c_void, g: u32, flags: u32) -> SOCKET;
    pub fn bind(s: SOCKET, addr: *const c_void, len: i32) -> i32;
    pub fn listen(s: SOCKET, backlog: i32) -> i32;
    pub fn accept(s: SOCKET, addr: *mut c_void, len: *mut i32) -> SOCKET;
    pub fn connect(s: SOCKET, addr: *const c_void, len: i32) -> i32;
    pub fn closesocket(s: SOCKET) -> i32;
    pub fn ioctlsocket(s: SOCKET, cmd: i32, arg: *mut u32) -> i32;
    pub fn setsockopt(s: SOCKET, level: i32, name: i32, val: *const c_void, len: i32) -> i32;
    pub fn WSAPoll(fds: *mut WSAPOLLFD, n: u32, timeout: i32) -> i32;
}

pub const TOKEN_QUERY: u32 = 0x0008;
pub const TokenUser: u32 = 1;
pub const IDLE_PRIORITY_CLASS: u32 = 0x40;
pub const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x4000;
pub const NORMAL_PRIORITY_CLASS: u32 = 0x20;
pub const ABOVE_NORMAL_PRIORITY_CLASS: u32 = 0x8000;
pub const HIGH_PRIORITY_CLASS: u32 = 0x80;
pub const REALTIME_PRIORITY_CLASS: u32 = 0x100;
pub const PROCESS_SUSPEND_RESUME: u32 = 0x0800;

#[link(name = "advapi32")]
unsafe extern "system" {
    pub fn OpenProcessToken(h: HANDLE, access: u32, token: *mut HANDLE) -> BOOL;
    pub fn GetTokenInformation(t: HANDLE, class: u32, buf: *mut c_void, n: u32, ret: *mut u32) -> BOOL;
    pub fn ConvertSidToStringSidW(sid: *mut c_void, out: *mut *mut u16) -> BOOL;
    pub fn GetLengthSid(sid: *mut c_void) -> u32;
    pub fn LookupAccountSidW(sys: *const u16, sid: *mut c_void, name: *mut u16, name_n: *mut u32, dom: *mut u16, dom_n: *mut u32, use_: *mut u32) -> BOOL;
    pub fn GetUserNameW(buf: *mut u16, n: *mut u32) -> BOOL;
    /// an error code (0: done); `sd` is LocalAlloc'd, `owner` points into it
    pub fn GetNamedSecurityInfoW(
        name: *const u16,
        kind: u32,
        info: u32,
        owner: *mut *mut c_void,
        group: *mut *mut c_void,
        dacl: *mut *mut c_void,
        sacl: *mut *mut c_void,
        sd: *mut *mut c_void,
    ) -> u32;
}

/// SE_OBJECT_TYPE: a file or directory
pub const SE_FILE_OBJECT: u32 = 1;
pub const OWNER_SECURITY_INFORMATION: u32 = 1;
pub const EVENT_MODIFY_STATE: u32 = 2;
pub const INFINITE: u32 = u32::MAX;
pub const ERROR_ALREADY_EXISTS: u32 = 183;

#[link(name = "kernel32")]
unsafe extern "system" {
    pub fn CreateEventW(attrs: *mut c_void, manual: BOOL, initial: BOOL, name: *const u16) -> HANDLE;
    pub fn OpenEventW(access: u32, inherit: BOOL, name: *const u16) -> HANDLE;
    pub fn SetEvent(h: HANDLE) -> BOOL;
}

#[link(name = "ntdll")]
unsafe extern "system" {
    pub fn NtSuspendProcess(h: HANDLE) -> i32;
    pub fn NtResumeProcess(h: HANDLE) -> i32;
}

pub const PROCESS_VM_READ: u32 = 0x0010;
pub const ProcessBasicInformation: u32 = 0;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct PROCESS_BASIC_INFORMATION {
    pub ExitStatus: i32,
    pub PebBaseAddress: usize,
    pub AffinityMask: usize,
    pub BasePriority: i32,
    pub UniqueProcessId: usize,
    pub InheritedFromUniqueProcessId: usize,
}

#[link(name = "kernel32")]
unsafe extern "system" {
    pub fn ReadProcessMemory(h: HANDLE, addr: *const c_void, buf: *mut c_void, n: usize, read: *mut usize) -> BOOL;
    pub fn GetModuleHandleW(name: *const u16) -> HMODULE;
    pub fn LoadLibraryExW(name: *const u16, file: HANDLE, flags: u32) -> HMODULE;
    pub fn FreeLibrary(module: HMODULE) -> BOOL;
    pub fn GetProcAddress(module: HMODULE, name: *const std::ffi::c_char) -> FARPROC;
}

/// CRT binary translation mode (`_O_BINARY`), for `_setmode` on stdin/stdout.
pub const _O_BINARY: i32 = 0x8000;
/// Win32 pipe EOF errors returned by `ReadFile` when the peer closes a pipe.
pub const ERROR_BROKEN_PIPE: i32 = 109;
pub const ERROR_PIPE_NOT_CONNECTED: i32 = 233;

unsafe extern "C" {
    pub fn _setmode(fd: i32, mode: i32) -> i32;
}

// Windows Service Control Manager (advapi32)
pub type SERVICE_STATUS_HANDLE = *mut c_void;
pub type LPSERVICE_MAIN_FUNCTIONW = unsafe extern "system" fn(u32, *mut *mut u16);
pub type LPHANDLER_FUNCTION_EX = unsafe extern "system" fn(u32, u32, *mut c_void, *mut c_void) -> u32;

#[repr(C)]
pub struct SERVICE_TABLE_ENTRYW {
    pub lpServiceName: *mut u16,
    pub lpServiceProc: Option<LPSERVICE_MAIN_FUNCTIONW>,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SERVICE_STATUS {
    pub dwServiceType: u32,
    pub dwCurrentState: u32,
    pub dwControlsAccepted: u32,
    pub dwWin32ExitCode: u32,
    pub dwServiceSpecificExitCode: u32,
    pub dwCheckPoint: u32,
    pub dwWaitHint: u32,
}

pub const SERVICE_WIN32_OWN_PROCESS: u32 = 0x0000_0010;
pub const SERVICE_WIN32: u32 = 0x0000_0030;
pub const SERVICE_ACTIVE: u32 = 0x0000_0001;
pub const SC_MANAGER_ENUMERATE_SERVICE: u32 = 0x0004;
pub const SC_ENUM_PROCESS_INFO: u32 = 0;
pub const ERROR_MORE_DATA: u32 = 234;
pub const SERVICE_STOPPED: u32 = 1;
pub const SERVICE_START_PENDING: u32 = 2;
pub const SERVICE_STOP_PENDING: u32 = 3;
pub const SERVICE_RUNNING: u32 = 4;
pub const SERVICE_ACCEPT_STOP: u32 = 0x0000_0001;
pub const SERVICE_ACCEPT_SHUTDOWN: u32 = 0x0000_0004;
pub const SERVICE_CONTROL_STOP: u32 = 1;
pub const SERVICE_CONTROL_INTERROGATE: u32 = 4;
pub const SERVICE_CONTROL_SHUTDOWN: u32 = 5;
pub const ERROR_CALL_NOT_IMPLEMENTED: u32 = 120;
pub const ERROR_FAILED_SERVICE_CONTROLLER_CONNECT: u32 = 1063;
pub const ERROR_SERVICE_SPECIFIC_ERROR: u32 = 1066;

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub struct SERVICE_STATUS_PROCESS {
    pub dwServiceType: u32,
    pub dwCurrentState: u32,
    pub dwControlsAccepted: u32,
    pub dwWin32ExitCode: u32,
    pub dwServiceSpecificExitCode: u32,
    pub dwCheckPoint: u32,
    pub dwWaitHint: u32,
    pub dwProcessId: u32,
    pub dwServiceFlags: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ENUM_SERVICE_STATUS_PROCESSW {
    pub lpServiceName: *mut u16,
    pub lpDisplayName: *mut u16,
    pub ServiceStatusProcess: SERVICE_STATUS_PROCESS,
}

#[link(name = "advapi32")]
unsafe extern "system" {
    pub fn StartServiceCtrlDispatcherW(lpServiceStartTable: *const SERVICE_TABLE_ENTRYW) -> BOOL;
    pub fn RegisterServiceCtrlHandlerExW(lpServiceName: *const u16, lpHandlerProc: LPHANDLER_FUNCTION_EX, lpContext: *mut c_void) -> SERVICE_STATUS_HANDLE;
    pub fn SetServiceStatus(hServiceStatus: SERVICE_STATUS_HANDLE, lpServiceStatus: *const SERVICE_STATUS) -> BOOL;
    pub fn OpenSCManagerW(machine: *const u16, database: *const u16, access: u32) -> HANDLE;
    pub fn EnumServicesStatusExW(
        scm: HANDLE,
        info_level: u32,
        service_type: u32,
        service_state: u32,
        services: *mut u8,
        buf_size: u32,
        bytes_needed: *mut u32,
        services_returned: *mut u32,
        resume_handle: *mut u32,
        group_name: *const u16,
    ) -> BOOL;
    pub fn CloseServiceHandle(h: HANDLE) -> BOOL;
}

## Hand-declared Win32 and Native API bindings for vitals-nim on native Windows.
## Uses dynlib imports (kernel32, advapi32, ntdll, powrprof, iphlpapi, ws2_32)
## so no extra linker flags or MSVC headers are required.

when defined(windows):
  import std/[strutils, os]

  type
    WINBOOL* = int32
    HANDLE* = pointer
    HKEY* = pointer
    WinSocket* = uint
    DWORD* = uint32
    WORD* = uint16

  const
    INVALID_HANDLE_VALUE* = cast[HANDLE](-1)
    INVALID_SOCKET* = high(WinSocket)

    GENERIC_READ* = 0x8000_0000'u32
    GENERIC_WRITE* = 0x4000_0000'u32
    FILE_SHARE_READ* = 1'u32
    FILE_SHARE_WRITE* = 2'u32
    FILE_SHARE_DELETE* = 4'u32
    CREATE_NEW* = 1'u32
    CREATE_ALWAYS* = 2'u32
    OPEN_EXISTING* = 3'u32
    OPEN_ALWAYS* = 4'u32
    TRUNCATE_EXISTING* = 5'u32
    FILE_ATTRIBUTE_NORMAL* = 0x80'u32
    FILE_ATTRIBUTE_DIRECTORY* = 0x10'u32
    INVALID_FILE_ATTRIBUTES* = 0xFFFF_FFFF'u32
    FILE_FLAG_OVERLAPPED* = 0x4000_0000'u32
    FILE_FLAG_FIRST_PIPE_INSTANCE* = 0x0008_0000'u32
    FILE_FLAG_BACKUP_SEMANTICS* = 0x0200_0000'u32
    MOVEFILE_REPLACE_EXISTING* = 1'u32
    MOVEFILE_WRITE_THROUGH* = 8'u32
    LOCKFILE_FAIL_IMMEDIATELY* = 1'u32
    LOCKFILE_EXCLUSIVE_LOCK* = 2'u32

    STD_INPUT_HANDLE* = cast[DWORD](-10'i32)
    STD_OUTPUT_HANDLE* = cast[DWORD](-11'i32)
    STD_ERROR_HANDLE* = cast[DWORD](-12'i32)
    ENABLE_PROCESSED_INPUT* = 0x1'u32
    ENABLE_LINE_INPUT* = 0x2'u32
    ENABLE_ECHO_INPUT* = 0x4'u32
    ENABLE_WINDOW_INPUT* = 0x8'u32
    ENABLE_MOUSE_INPUT* = 0x10'u32
    ENABLE_QUICK_EDIT_MODE* = 0x40'u32
    ENABLE_EXTENDED_FLAGS* = 0x80'u32
    ENABLE_VIRTUAL_TERMINAL_INPUT* = 0x200'u32
    ENABLE_PROCESSED_OUTPUT* = 0x1'u32
    ENABLE_VIRTUAL_TERMINAL_PROCESSING* = 0x4'u32
    DISABLE_NEWLINE_AUTO_RETURN* = 0x8'u32
    CP_UTF8* = 65001'u32
    KEY_EVENT* = 1'u16
    WINDOW_BUFFER_SIZE_EVENT* = 4'u16

    ERROR_FILE_NOT_FOUND* = 2'u32
    ERROR_PATH_NOT_FOUND* = 3'u32
    ERROR_ACCESS_DENIED* = 5'u32
    ERROR_BROKEN_PIPE* = 109'u32
    ERROR_ALREADY_EXISTS* = 183'u32
    ERROR_PIPE_BUSY* = 231'u32
    ERROR_NO_DATA* = 232'u32
    ERROR_PIPE_CONNECTED* = 535'u32
    ERROR_OPERATION_ABORTED* = 995'u32
    ERROR_IO_PENDING* = 997'u32

    WAIT_OBJECT_0* = 0'u32
    WAIT_TIMEOUT* = 0x102'u32
    INFINITE* = 0xFFFF_FFFF'u32

    PIPE_ACCESS_DUPLEX* = 3'u32
    PIPE_TYPE_BYTE* = 0'u32
    PIPE_REJECT_REMOTE_CLIENTS* = 8'u32
    PIPE_UNLIMITED_INSTANCES* = 255'u32
    SECURITY_SQOS_PRESENT* = 0x0010_0000'u32
    SECURITY_IDENTIFICATION* = 0x0001_0000'u32
    SE_KERNEL_OBJECT* = 6'u32
    OWNER_SECURITY_INFORMATION* = 1'u32
    SDDL_REVISION_1* = 1'u32

    DRIVE_REMOVABLE* = 2'u32
    DRIVE_FIXED* = 3'u32

    HKEY_LOCAL_MACHINE* = cast[HKEY](0x8000_0002'u64)
    RRF_RT_REG_SZ* = 0x2'u32
    ComputerNameDnsHostname* = 1'u32

    SysInfoProcess* = 5'u32
    SysInfoProcessorPerformance* = 8'u32
    SysInfoPageFile* = 18'u32
    STATUS_INFO_LENGTH_MISMATCH* = cast[int32](0xC000_0004'u32)
    ProcessorInformation* = 11'u32
    IOCTL_DISK_PERFORMANCE* = 0x0007_0020'u32

    PROCESS_QUERY_LIMITED_INFORMATION* = 0x1000'u32
    TOKEN_QUERY* = 0x0008'u32
    TokenUser* = 1'u32

    AF_UNSPEC* = 0'i32
    AF_INET* = 2'i32
    AF_INET6* = 23'i32
    SOCK_STREAM* = 1'i32
    IPPROTO_TCP* = 6'i32
    SOL_SOCKET* = 0xFFFF'i32
    SO_REUSEADDR* = 0x0004'i32
    SO_ERROR* = 0x1007'i32
    SO_RCVTIMEO* = 0x1006'i32
    SO_SNDTIMEO* = 0x1005'i32
    TCP_NODELAY* = 1'i32
    FIONBIO* = cast[int32](0x8004_667E'u32)
    SD_RECEIVE* = 0'i32
    SD_SEND* = 1'i32
    SD_BOTH* = 2'i32
    AI_PASSIVE* = 1'i32
    AI_NUMERICHOST* = 4'i32
    POLLIN* = 0x0100'i16
    POLLOUT* = 0x0010'i16
    POLLERR* = 0x0001'i16
    POLLHUP* = 0x0002'i16
    POLLNVAL* = 0x0004'i16
    WSAEWOULDBLOCK* = 10035'i32
    WSAEINPROGRESS* = 10036'i32
    WSAEINTR* = 10004'i32

  type
    FILETIME* = object
      dwLowDateTime*: DWORD
      dwHighDateTime*: DWORD

    WIN32_FILE_ATTRIBUTE_DATA* = object
      dwFileAttributes*: DWORD
      ftCreationTime*: FILETIME
      ftLastAccessTime*: FILETIME
      ftLastWriteTime*: FILETIME
      nFileSizeHigh*: DWORD
      nFileSizeLow*: DWORD

    WIN32_FIND_DATAW* = object
      dwFileAttributes*: DWORD
      ftCreationTime*: FILETIME
      ftLastAccessTime*: FILETIME
      ftLastWriteTime*: FILETIME
      nFileSizeHigh*: DWORD
      nFileSizeLow*: DWORD
      dwReserved0*: DWORD
      dwReserved1*: DWORD
      cFileName*: array[260, uint16]
      cAlternateFileName*: array[14, uint16]

    OVERLAPPED* = object
      Internal*: uint
      InternalHigh*: uint
      Offset*: DWORD
      OffsetHigh*: DWORD
      hEvent*: HANDLE

    SECURITY_ATTRIBUTES* = object
      nLength*: DWORD
      lpSecurityDescriptor*: pointer
      bInheritHandle*: WINBOOL

    CRITICAL_SECTION* = object
      DebugInfo*: pointer
      LockCount*: int32
      RecursionCount*: int32
      OwningThread*: HANDLE
      LockSemaphore*: HANDLE
      SpinCount*: uint

    MEMORYSTATUSEX* = object
      dwLength*: DWORD
      dwMemoryLoad*: DWORD
      ullTotalPhys*: uint64
      ullAvailPhys*: uint64
      ullTotalPageFile*: uint64
      ullAvailPageFile*: uint64
      ullTotalVirtual*: uint64
      ullAvailVirtual*: uint64
      ullAvailExtendedVirtual*: uint64

    PERFORMANCE_INFORMATION* = object
      cb*: DWORD
      CommitTotal*: uint
      CommitLimit*: uint
      CommitPeak*: uint
      PhysicalTotal*: uint
      PhysicalAvailable*: uint
      SystemCache*: uint
      KernelTotal*: uint
      KernelPaged*: uint
      KernelNonpaged*: uint
      PageSize*: uint
      HandleCount*: DWORD
      ProcessCount*: DWORD
      ThreadCount*: DWORD

    PROCESS_MEMORY_COUNTERS_EX* = object
      cb*: DWORD
      PageFaultCount*: DWORD
      PeakWorkingSetSize*: uint
      WorkingSetSize*: uint
      QuotaPeakPagedPoolUsage*: uint
      QuotaPagedPoolUsage*: uint
      QuotaPeakNonPagedPoolUsage*: uint
      QuotaNonPagedPoolUsage*: uint
      PagefileUsage*: uint
      PeakPagefileUsage*: uint
      PrivateUsage*: uint

    SYSTEM_PROCESSOR_PERFORMANCE_INFORMATION* = object
      IdleTime*: int64
      KernelTime*: int64
      UserTime*: int64
      DpcTime*: int64
      InterruptTime*: int64
      InterruptCount*: uint32

    UNICODE_STRING* = object
      Length*: uint16
      MaximumLength*: uint16
      Buffer*: ptr uint16

    SYSTEM_PROCESS_INFORMATION* = object
      NextEntryOffset*: uint32
      NumberOfThreads*: uint32
      WorkingSetPrivateSize*: int64
      HardFaultCount*: uint32
      NumberOfThreadsHighWatermark*: uint32
      CycleTime*: uint64
      CreateTime*: int64
      UserTime*: int64
      KernelTime*: int64
      ImageName*: UNICODE_STRING
      BasePriority*: int32
      UniqueProcessId*: uint
      InheritedFromUniqueProcessId*: uint
      HandleCount*: uint32
      SessionId*: uint32
      UniqueProcessKey*: uint
      PeakVirtualSize*: uint
      VirtualSize*: uint
      PageFaultCount*: uint32
      PeakWorkingSetSize*: uint
      WorkingSetSize*: uint
      QuotaPeakPagedPoolUsage*: uint
      QuotaPagedPoolUsage*: uint
      QuotaPeakNonPagedPoolUsage*: uint
      QuotaNonPagedPoolUsage*: uint
      PagefileUsage*: uint
      PeakPagefileUsage*: uint
      PrivatePageCount*: uint
      ReadOperationCount*: int64
      WriteOperationCount*: int64
      OtherOperationCount*: int64
      ReadTransferCount*: int64
      WriteTransferCount*: int64
      OtherTransferCount*: int64

    SYSTEM_THREAD_INFORMATION* = object
      KernelTime*: int64
      UserTime*: int64
      CreateTime*: int64
      WaitTime*: uint32
      StartAddress*: pointer
      UniqueProcess*: uint
      UniqueThread*: uint
      Priority*: int32
      BasePriority*: int32
      ContextSwitches*: uint32
      ThreadState*: uint32
      WaitReason*: uint32

    PROCESSOR_POWER_INFORMATION* = object
      Number*: uint32
      MaxMhz*: uint32
      CurrentMhz*: uint32
      MhzLimit*: uint32
      MaxIdleState*: uint32
      CurrentIdleState*: uint32

    SYSTEM_POWER_STATUS* = object
      ACLineStatus*: uint8
      BatteryFlag*: uint8
      BatteryLifePercent*: uint8
      SystemStatusFlag*: uint8
      BatteryLifeTime*: uint32
      BatteryFullLifeTime*: uint32

    GUID* = object
      d1*: uint32
      d2*: uint16
      d3*: uint16
      d4*: array[8, uint8]

    MIB_IF_ROW2* = object
      InterfaceLuid*: uint64
      InterfaceIndex*: uint32
      InterfaceGuid*: GUID
      Alias*: array[257, uint16]
      Description*: array[257, uint16]
      PhysicalAddressLength*: uint32
      PhysicalAddress*: array[32, uint8]
      PermanentPhysicalAddress*: array[32, uint8]
      Mtu*: uint32
      Type*: uint32
      TunnelType*: uint32
      MediaType*: uint32
      PhysicalMediumType*: uint32
      AccessType*: uint32
      DirectionType*: uint32
      InterfaceAndOperStatusFlags*: uint8
      OperStatus*: uint32
      AdminStatus*: uint32
      MediaConnectState*: uint32
      NetworkGuid*: GUID
      ConnectionType*: uint32
      TransmitLinkSpeed*: uint64
      ReceiveLinkSpeed*: uint64
      InOctets*: uint64
      InUcastPkts*: uint64
      InNUcastPkts*: uint64
      InDiscards*: uint64
      InErrors*: uint64
      InUnknownProtos*: uint64
      InUcastOctets*: uint64
      InMulticastOctets*: uint64
      InBroadcastOctets*: uint64
      OutOctets*: uint64
      OutUcastPkts*: uint64
      OutNUcastPkts*: uint64
      OutDiscards*: uint64
      OutErrors*: uint64
      OutUcastOctets*: uint64
      OutMulticastOctets*: uint64
      OutBroadcastOctets*: uint64
      OutQLen*: uint64

    MIB_IF_TABLE2* = object
      NumEntries*: uint32
      Table*: array[1, MIB_IF_ROW2]

    MIB_IPADDRROW* = object
      dwAddr*: uint32
      dwIndex*: uint32
      dwMask*: uint32
      dwBCastAddr*: uint32
      dwReasmSize*: uint32
      unused1*: uint16
      wType*: uint16

    DISK_PERFORMANCE* = object
      BytesRead*: int64
      BytesWritten*: int64
      ReadTime*: int64
      WriteTime*: int64
      IdleTime*: int64
      ReadCount*: uint32
      WriteCount*: uint32
      QueueDepth*: uint32
      SplitCount*: uint32
      QueryTime*: int64
      StorageDeviceNumber*: uint32
      StorageManagerName*: array[8, uint16]

    COORD* = object
      X*: int16
      Y*: int16

    SMALL_RECT* = object
      Left*: int16
      Top*: int16
      Right*: int16
      Bottom*: int16

    CONSOLE_SCREEN_BUFFER_INFO* = object
      dwSize*: COORD
      dwCursorPosition*: COORD
      wAttributes*: uint16
      srWindow*: SMALL_RECT
      dwMaximumWindowSize*: COORD

    INPUT_RECORD* = object
      EventType*: uint16
      bKeyDown*: int32
      wRepeatCount*: uint16
      wVirtualKeyCode*: uint16
      wVirtualScanCode*: uint16
      UnicodeChar*: uint16
      dwControlKeyState*: uint32

    WinSockAddr* = object
      sa_family*: uint16
      sa_data*: array[14, char]

    WinSockAddrIn* = object
      sin_family*: uint16
      sin_port*: uint16
      sin_addr*: array[4, uint8]
      sin_zero*: array[8, uint8]

    WinSockAddrStorage* = object
      ss_family*: uint16
      pad*: array[126, uint8]

    WinAddrInfo* = object
      ai_flags*: int32
      ai_family*: int32
      ai_socktype*: int32
      ai_protocol*: int32
      ai_addrlen*: uint
      ai_canonname*: cstring
      ai_addr*: ptr WinSockAddr
      ai_next*: ptr WinAddrInfo

    WSAPOLLFD* = object
      fd*: WinSocket
      events*: int16
      revents*: int16

    CtrlHandler* = proc (ctrlType: DWORD): WINBOOL {.stdcall.}
    ThreadStart* = proc (param: pointer): DWORD {.stdcall.}

  when sizeof(pointer) == 8:
    static:
      doAssert sizeof(SYSTEM_PROCESS_INFORMATION) == 256
      doAssert sizeof(SYSTEM_THREAD_INFORMATION) == 80
      doAssert sizeof(MIB_IF_ROW2) == 1352
      doAssert sizeof(DISK_PERFORMANCE) == 88

  # ---------------------------------------------------------------- kernel32
  proc GetLastError*(): DWORD {.stdcall, dynlib: "kernel32", importc.}
  proc CloseHandle*(h: HANDLE): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc QueryPerformanceCounter*(c: ptr int64): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc QueryPerformanceFrequency*(f: ptr int64): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc GetTickCount64*(): uint64 {.stdcall, dynlib: "kernel32", importc.}
  proc Sleep*(ms: DWORD) {.stdcall, dynlib: "kernel32", importc.}
  proc GetCurrentProcess*(): HANDLE {.stdcall, dynlib: "kernel32", importc.}
  proc GetCurrentProcessId*(): DWORD {.stdcall, dynlib: "kernel32", importc.}
  proc LocalFree*(p: pointer): pointer {.stdcall, dynlib: "kernel32", importc.}
  proc GetProcessTimes*(h: HANDLE, c, e, k, u: ptr FILETIME): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc GetSystemTimeAsFileTime*(t: ptr FILETIME) {.stdcall, dynlib: "kernel32", importc.}
  proc GlobalMemoryStatusEx*(m: ptr MEMORYSTATUSEX): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc K32GetPerformanceInfo*(p: ptr PERFORMANCE_INFORMATION, cb: DWORD): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc K32GetProcessMemoryInfo*(h: HANDLE, p: ptr PROCESS_MEMORY_COUNTERS_EX, cb: DWORD): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc GetActiveProcessorCount*(group: uint16): DWORD {.stdcall, dynlib: "kernel32", importc.}
  proc GetComputerNameExW*(kind: DWORD, buf: ptr uint16, n: ptr DWORD): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc OpenProcess*(access: DWORD, inherit: WINBOOL, pid: DWORD): HANDLE {.stdcall, dynlib: "kernel32", importc.}
  proc GetSystemPowerStatus*(s: ptr SYSTEM_POWER_STATUS): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc GetLogicalDriveStringsW*(n: DWORD, buf: ptr uint16): DWORD {.stdcall, dynlib: "kernel32", importc.}
  proc GetDriveTypeW*(root: ptr uint16): DWORD {.stdcall, dynlib: "kernel32", importc.}
  proc GetDiskFreeSpaceExW*(root: ptr uint16, avail, total, free: ptr uint64): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc CreateFileW*(name: ptr uint16, access, share: DWORD, sa: pointer, disp, flags: DWORD, tmpl: HANDLE): HANDLE {.stdcall, dynlib: "kernel32", importc.}
  proc ReadFile*(h: HANDLE, buf: pointer, n: DWORD, read: ptr DWORD, ov: pointer): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc WriteFile*(h: HANDLE, buf: pointer, n: DWORD, written: ptr DWORD, ov: pointer): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc FlushFileBuffers*(h: HANDLE): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc MoveFileExW*(src, dst: ptr uint16, flags: DWORD): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc DeleteFileW*(path: ptr uint16): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc CreateDirectoryW*(path: ptr uint16, sa: pointer): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc RemoveDirectoryW*(path: ptr uint16): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc GetFileAttributesW*(path: ptr uint16): DWORD {.stdcall, dynlib: "kernel32", importc.}
  proc GetFileAttributesExW*(path: ptr uint16, level: DWORD, info: pointer): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc FindFirstFileW*(pattern: ptr uint16, data: ptr WIN32_FIND_DATAW): HANDLE {.stdcall, dynlib: "kernel32", importc.}
  proc FindNextFileW*(h: HANDLE, data: ptr WIN32_FIND_DATAW): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc FindClose*(h: HANDLE): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc LockFileEx*(h: HANDLE, flags, reserved, low, high: DWORD, ov: ptr OVERLAPPED): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc DeviceIoControl*(h: HANDLE, code: DWORD, inb: pointer, inN: DWORD, outb: pointer, outN: DWORD, ret: ptr DWORD, ov: pointer): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc GetStdHandle*(which: DWORD): HANDLE {.stdcall, dynlib: "kernel32", importc.}
  proc GetConsoleMode*(h: HANDLE, mode: ptr DWORD): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc SetConsoleMode*(h: HANDLE, mode: DWORD): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc GetConsoleScreenBufferInfo*(h: HANDLE, info: ptr CONSOLE_SCREEN_BUFFER_INFO): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc ReadConsoleInputW*(h: HANDLE, buf: ptr INPUT_RECORD, n: DWORD, read: ptr DWORD): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc GetConsoleOutputCP*(): DWORD {.stdcall, dynlib: "kernel32", importc.}
  proc SetConsoleOutputCP*(cp: DWORD): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc SetConsoleCtrlHandler*(h: CtrlHandler, add: WINBOOL): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc CreateNamedPipeW*(name: ptr uint16, openMode, pipeMode, maxInst, outN, inN, timeout: DWORD, sa: ptr SECURITY_ATTRIBUTES): HANDLE {.stdcall, dynlib: "kernel32", importc.}
  proc ConnectNamedPipe*(h: HANDLE, ov: ptr OVERLAPPED): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc WaitNamedPipeW*(name: ptr uint16, ms: DWORD): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc GetOverlappedResult*(h: HANDLE, ov: ptr OVERLAPPED, n: ptr DWORD, wait: WINBOOL): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc CreateEventW*(sa: pointer, manual, initial: WINBOOL, name: ptr uint16): HANDLE {.stdcall, dynlib: "kernel32", importc.}
  proc SetEvent*(h: HANDLE): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc WaitForSingleObject*(h: HANDLE, ms: DWORD): DWORD {.stdcall, dynlib: "kernel32", importc.}
  proc WaitForMultipleObjects*(n: DWORD, hs: ptr HANDLE, all: WINBOOL, ms: DWORD): DWORD {.stdcall, dynlib: "kernel32", importc.}
  proc CancelIoEx*(h: HANDLE, ov: ptr OVERLAPPED): WINBOOL {.stdcall, dynlib: "kernel32", importc.}
  proc CreateThread*(sa: pointer, stackSize: uint, start: ThreadStart, param: pointer, flags: DWORD, tid: ptr DWORD): HANDLE {.stdcall, dynlib: "kernel32", importc.}
  proc InitializeCriticalSection*(cs: ptr CRITICAL_SECTION) {.stdcall, dynlib: "kernel32", importc.}
  proc EnterCriticalSection*(cs: ptr CRITICAL_SECTION) {.stdcall, dynlib: "kernel32", importc.}
  proc LeaveCriticalSection*(cs: ptr CRITICAL_SECTION) {.stdcall, dynlib: "kernel32", importc.}
  proc DeleteCriticalSection*(cs: ptr CRITICAL_SECTION) {.stdcall, dynlib: "kernel32", importc.}

  # ---------------------------------------------------------------- advapi32 / ntdll / powrprof / iphlpapi
  proc RegGetValueW*(key: HKEY, sub, value: ptr uint16, flags: DWORD, ty: ptr DWORD, data: pointer, n: ptr DWORD): int32 {.stdcall, dynlib: "advapi32", importc.}
  proc OpenProcessToken*(h: HANDLE, access: DWORD, token: ptr HANDLE): WINBOOL {.stdcall, dynlib: "advapi32", importc.}
  proc GetTokenInformation*(t: HANDLE, class: DWORD, buf: pointer, n: DWORD, ret: ptr DWORD): WINBOOL {.stdcall, dynlib: "advapi32", importc.}
  proc ConvertSidToStringSidW*(sid: pointer, outp: ptr ptr uint16): WINBOOL {.stdcall, dynlib: "advapi32", importc.}
  proc GetLengthSid*(sid: pointer): DWORD {.stdcall, dynlib: "advapi32", importc.}
  proc LookupAccountSidW*(sys: ptr uint16, sid: pointer, name: ptr uint16, nameN: ptr DWORD, dom: ptr uint16, domN: ptr DWORD, useKind: ptr DWORD): WINBOOL {.stdcall, dynlib: "advapi32", importc.}
  proc GetUserNameW*(buf: ptr uint16, n: ptr DWORD): WINBOOL {.stdcall, dynlib: "advapi32", importc.}
  proc ConvertStringSecurityDescriptorToSecurityDescriptorW*(s: ptr uint16, rev: DWORD, sd: ptr pointer, len: ptr DWORD): WINBOOL {.stdcall, dynlib: "advapi32", importc.}
  proc GetSecurityInfo*(h: HANDLE, kind, info: DWORD, owner, group, dacl, sacl, sd: ptr pointer): DWORD {.stdcall, dynlib: "advapi32", importc.}

  proc NtQuerySystemInformation*(class: DWORD, buf: pointer, n: DWORD, ret: ptr DWORD): int32 {.stdcall, dynlib: "ntdll", importc.}
  proc CallNtPowerInformation*(level: DWORD, inb: pointer, inN: DWORD, outb: pointer, outN: DWORD): int32 {.stdcall, dynlib: "powrprof", importc.}

  proc GetIfEntry2*(row: ptr MIB_IF_ROW2): DWORD {.stdcall, dynlib: "iphlpapi", importc.}
  proc GetIfTable2*(t: ptr ptr MIB_IF_TABLE2): DWORD {.stdcall, dynlib: "iphlpapi", importc.}
  proc FreeMibTable*(p: pointer) {.stdcall, dynlib: "iphlpapi", importc.}
  proc GetIpAddrTable*(t: pointer, n: ptr DWORD, order: WINBOOL): DWORD {.stdcall, dynlib: "iphlpapi", importc.}

  # ---------------------------------------------------------------- ws2_32
  proc WSAStartup*(ver: uint16, data: pointer): int32 {.stdcall, dynlib: "ws2_32", importc.}
  proc WSAGetLastError*(): int32 {.stdcall, dynlib: "ws2_32", importc.}
  proc wsaSocket*(af, ty, proto: int32): WinSocket {.stdcall, dynlib: "ws2_32", importc: "socket".}
  proc wsaBind*(s: WinSocket, address: ptr WinSockAddr, namelen: int32): int32 {.stdcall, dynlib: "ws2_32", importc: "bind".}
  proc wsaListen*(s: WinSocket, backlog: int32): int32 {.stdcall, dynlib: "ws2_32", importc: "listen".}
  proc wsaAccept*(s: WinSocket, address: ptr WinSockAddr, addrlen: ptr int32): WinSocket {.stdcall, dynlib: "ws2_32", importc: "accept".}
  proc wsaConnect*(s: WinSocket, address: ptr WinSockAddr, namelen: int32): int32 {.stdcall, dynlib: "ws2_32", importc: "connect".}
  proc wsaClose*(s: WinSocket): int32 {.stdcall, dynlib: "ws2_32", importc: "closesocket".}
  proc wsaIoctl*(s: WinSocket, cmd: int32, arg: ptr DWORD): int32 {.stdcall, dynlib: "ws2_32", importc: "ioctlsocket".}
  proc wsaSetsockopt*(s: WinSocket, level, optname: int32, optval: pointer, optlen: int32): int32 {.stdcall, dynlib: "ws2_32", importc: "setsockopt".}
  proc wsaGetsockopt*(s: WinSocket, level, optname: int32, optval: pointer, optlen: ptr int32): int32 {.stdcall, dynlib: "ws2_32", importc: "getsockopt".}
  proc wsaGetsockname*(s: WinSocket, address: ptr WinSockAddr, namelen: ptr int32): int32 {.stdcall, dynlib: "ws2_32", importc: "getsockname".}
  proc wsaSend*(s: WinSocket, buf: pointer, len, flags: int32): int32 {.stdcall, dynlib: "ws2_32", importc: "send".}
  proc wsaRecv*(s: WinSocket, buf: pointer, len, flags: int32): int32 {.stdcall, dynlib: "ws2_32", importc: "recv".}
  proc wsaShutdown*(s: WinSocket, how: int32): int32 {.stdcall, dynlib: "ws2_32", importc: "shutdown".}
  proc WSAPoll*(fds: ptr WSAPOLLFD, nfds: DWORD, timeout: int32): int32 {.stdcall, dynlib: "ws2_32", importc.}
  proc wsaGetAddrInfo*(node, service: cstring, hints: ptr WinAddrInfo, res: ptr ptr WinAddrInfo): int32 {.stdcall, dynlib: "ws2_32", importc: "getaddrinfo".}
  proc wsaFreeAddrInfo*(res: ptr WinAddrInfo) {.stdcall, dynlib: "ws2_32", importc: "freeaddrinfo".}

  # ---------------------------------------------------------------- UTF-8 / UTF-16 helpers

  proc toWide*(s: string): seq[uint16] =
    ## Convert UTF-8 string to NUL-terminated UTF-16LE sequence.
    result = newSeqOfCap[uint16](s.len + 1)
    var i = 0
    while i < s.len:
      let b0 = uint32(uint8(s[i]))
      var cp: uint32
      if b0 < 0x80:
        cp = b0
        inc i
      elif (b0 and 0xE0) == 0xC0 and i + 1 < s.len:
        cp = ((b0 and 0x1F) shl 6) or (uint32(uint8(s[i + 1])) and 0x3F)
        i += 2
      elif (b0 and 0xF0) == 0xE0 and i + 2 < s.len:
        cp = ((b0 and 0x0F) shl 12) or ((uint32(uint8(s[i + 1])) and 0x3F) shl 6) or
             (uint32(uint8(s[i + 2])) and 0x3F)
        i += 3
      elif (b0 and 0xF8) == 0xF0 and i + 3 < s.len:
        cp = ((b0 and 0x07) shl 18) or ((uint32(uint8(s[i + 1])) and 0x3F) shl 12) or
             ((uint32(uint8(s[i + 2])) and 0x3F) shl 6) or (uint32(uint8(s[i + 3])) and 0x3F)
        i += 4
      else:
        cp = 0xFFFD'u32
        inc i
      if cp <= 0xFFFF'u32:
        result.add uint16(cp)
      else:
        let u = cp - 0x10000'u32
        result.add uint16(0xD800'u32 + (u shr 10))
        result.add uint16(0xDC00'u32 + (u and 0x3FF'u32))
    result.add 0'u16

  proc utf8AppendCp(dst: var string, cp: uint32) {.inline.} =
    if cp < 0x80'u32:
      dst.add char(cp)
    elif cp < 0x800'u32:
      dst.add char(0xC0'u32 or (cp shr 6))
      dst.add char(0x80'u32 or (cp and 0x3F'u32))
    elif cp < 0x10000'u32:
      dst.add char(0xE0'u32 or (cp shr 12))
      dst.add char(0x80'u32 or ((cp shr 6) and 0x3F'u32))
      dst.add char(0x80'u32 or (cp and 0x3F'u32))
    else:
      dst.add char(0xF0'u32 or (cp shr 18))
      dst.add char(0x80'u32 or ((cp shr 12) and 0x3F'u32))
      dst.add char(0x80'u32 or ((cp shr 6) and 0x3F'u32))
      dst.add char(0x80'u32 or (cp and 0x3F'u32))

  proc fromWide*(p: ptr uint16, maxUnits: int): string =
    if p == nil or maxUnits <= 0: return ""
    let arr = cast[ptr UncheckedArray[uint16]](p)
    var i = 0
    while i < maxUnits and arr[i] != 0'u16:
      let u = uint32(arr[i])
      inc i
      if u >= 0xD800'u32 and u <= 0xDBFF'u32 and i < maxUnits and arr[i] >= 0xDC00'u16 and arr[i] <= 0xDFFF'u16:
        let lo = uint32(arr[i])
        inc i
        utf8AppendCp(result, 0x10000'u32 + ((u - 0xD800'u32) shl 10) + (lo - 0xDC00'u32))
      else:
        utf8AppendCp(result, u)

  proc fromWide*(a: openArray[uint16]): string =
    if a.len == 0: return ""
    fromWide(unsafeAddr a[0], a.len)

  proc fromWideLen*(p: ptr uint16, units: int): string =
    ## Decode exactly `units` UTF-16 code units (may not be NUL-terminated).
    if p == nil or units <= 0: return ""
    let arr = cast[ptr UncheckedArray[uint16]](p)
    var i = 0
    while i < units:
      let u = uint32(arr[i])
      inc i
      if u >= 0xD800'u32 and u <= 0xDBFF'u32 and i < units and arr[i] >= 0xDC00'u16 and arr[i] <= 0xDFFF'u16:
        let lo = uint32(arr[i])
        inc i
        utf8AppendCp(result, 0x10000'u32 + ((u - 0xD800'u32) shl 10) + (lo - 0xDC00'u32))
      else:
        utf8AppendCp(result, u)

  proc regString*(subkey, value: string): string =
    let wsub = toWide(subkey)
    let wval = toWide(value)
    var buf: array[512, uint16]
    var sz = DWORD(sizeof(buf))
    if RegGetValueW(HKEY_LOCAL_MACHINE, unsafeAddr wsub[0], unsafeAddr wval[0], RRF_RT_REG_SZ, nil, addr buf[0], addr sz) != 0:
      return ""
    fromWide(buf)

  proc sidString*(sid: pointer): string =
    if sid == nil: return ""
    var s: ptr uint16 = nil
    if ConvertSidToStringSidW(sid, addr s) == 0 or s == nil: return ""
    result = fromWide(s, 256)
    discard LocalFree(s)

  proc mySid*(): string =
    var tok: HANDLE = nil
    if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, addr tok) == 0: return ""
    defer: discard CloseHandle(tok)
    var buf: array[64, uint64]
    var n: DWORD = 0
    if GetTokenInformation(tok, TokenUser, addr buf[0], DWORD(sizeof(buf)), addr n) == 0: return ""
    sidString(cast[pointer](buf[0]))

  # ---------------------------------------------------------------- Winsock init & tcpPair

  var wsaStarted = false

  proc wsaInit*() =
    if not wsaStarted:
      var data: array[512, byte]
      if WSAStartup(0x0202'u16, addr data[0]) == 0:
        wsaStarted = true

  proc setSockNonblock*(s: WinSocket, nb: bool) =
    var mode: DWORD = if nb: 1'u32 else: 0'u32
    discard wsaIoctl(s, FIONBIO, addr mode)

  proc setNoDelay*(s: WinSocket) =
    var one: int32 = 1
    discard wsaSetsockopt(s, IPPROTO_TCP, TCP_NODELAY, addr one, int32(sizeof(one)))

  proc tcpPair*(): (int, int) =
    ## Create a connected pair of loopback TCP sockets. Returns (-1, -1) on failure.
    wsaInit()
    let srv = wsaSocket(AF_INET, SOCK_STREAM, IPPROTO_TCP)
    if srv == INVALID_SOCKET: return (-1, -1)
    defer: discard wsaClose(srv)
    var sa: WinSockAddrIn
    sa.sin_family = uint16(AF_INET)
    sa.sin_port = 0
    sa.sin_addr = [127'u8, 0, 0, 1]
    if wsaBind(srv, cast[ptr WinSockAddr](addr sa), int32(sizeof(sa))) != 0: return (-1, -1)
    if wsaListen(srv, 1) != 0: return (-1, -1)
    var slen = int32(sizeof(sa))
    if wsaGetsockname(srv, cast[ptr WinSockAddr](addr sa), addr slen) != 0: return (-1, -1)
    let c = wsaSocket(AF_INET, SOCK_STREAM, IPPROTO_TCP)
    if c == INVALID_SOCKET: return (-1, -1)
    setNoDelay(c)
    if wsaConnect(c, cast[ptr WinSockAddr](addr sa), slen) != 0:
      discard wsaClose(c)
      return (-1, -1)
    let a = wsaAccept(srv, nil, nil)
    if a == INVALID_SOCKET:
      discard wsaClose(c)
      return (-1, -1)
    setNoDelay(a)
    (cast[int](a), cast[int](c))

  # ---------------------------------------------------------------- Named Pipe IPC (bridged to loopback TCP)

  import std/atomics

  const
    pipePrefix* = "\\\\.\\pipe\\"
    pipeBufSize = 65536'u32
    bridgeBufSize = 32768

  proc isPipePath*(s: string): bool =
    s.len >= pipePrefix.len and cmpIgnoreCase(s[0 ..< pipePrefix.len], pipePrefix) == 0

  proc pipeName*(address: string): string =
    if isPipePath(address): return address
    result = pipePrefix & "vitals-nim-"
    let n = min(address.len, 200)
    for i in 0 ..< n:
      let c = address[i]
      result.add(if c in {'\\', '/', ':'}: '-' else: c)

  proc defaultPipeName*(): string =
    var who = mySid()
    if who.len == 0: who = getEnv("USERNAME", "user")
    pipePrefix & "vitals-nim-" & who

  proc cMalloc*(n: csize_t): pointer {.importc: "malloc", header: "<stdlib.h>".}
  proc cCalloc*(n, sz: csize_t): pointer {.importc: "calloc", header: "<stdlib.h>".}
  proc cFree*(p: pointer) {.importc: "free", header: "<stdlib.h>".}

  type
    BridgeShared = object
      pipe: HANDLE
      stopEv: HANDLE
      sock: WinSocket
      refs: Atomic[int32]

  proc releaseBridge(sh: ptr BridgeShared) {.gcsafe, raises: [].} =
    if sh.refs.fetchSub(1, moAcquireRelease) == 1:
      discard CloseHandle(sh.pipe)
      discard CloseHandle(sh.stopEv)
      discard wsaClose(sh.sock)
      cFree(sh)

  proc pipeOverlappedIo(pipe, ev, stopEv: HANDLE, isRead: bool, buf: pointer, len: int): int {.gcsafe, raises: [].} =
    var ov: OVERLAPPED
    ov.hEvent = ev
    let ok = if isRead:
      ReadFile(pipe, buf, DWORD(len), nil, addr ov)
    else:
      WriteFile(pipe, buf, DWORD(len), nil, addr ov)
    if ok == 0:
      let e = GetLastError()
      if e != ERROR_IO_PENDING: return -1
      var hs = [ev, stopEv]
      if WaitForMultipleObjects(2, addr hs[0], 0, INFINITE) != WAIT_OBJECT_0:
        discard CancelIoEx(pipe, addr ov)
    var n: DWORD = 0
    if GetOverlappedResult(pipe, addr ov, addr n, 1) == 0: return -1
    int(n)

  proc bridgeInThread(param: pointer): DWORD {.stdcall, gcsafe, raises: [].} =
    ## Copy pipe -> socket.
    let sh = cast[ptr BridgeShared](param)
    let ev = CreateEventW(nil, 1, 0, nil)
    let buf = cMalloc(csize_t(bridgeBufSize))
    if ev != nil and buf != nil:
      while true:
        let n = pipeOverlappedIo(sh.pipe, ev, sh.stopEv, true, buf, bridgeBufSize)
        if n <= 0: break
        var off = 0
        var ok = true
        while off < n:
          let k = wsaSend(sh.sock, cast[pointer](cast[uint](buf) + uint(off)), int32(n - off), 0)
          if k <= 0:
            ok = false
            break
          off += int(k)
        if not ok: break
    if buf != nil: cFree(buf)
    if ev != nil: discard CloseHandle(ev)
    discard wsaShutdown(sh.sock, SD_SEND)
    discard SetEvent(sh.stopEv)
    releaseBridge(sh)
    0

  proc bridgeOutThread(param: pointer): DWORD {.stdcall, gcsafe, raises: [].} =
    ## Copy socket -> pipe.
    let sh = cast[ptr BridgeShared](param)
    let ev = CreateEventW(nil, 1, 0, nil)
    let buf = cMalloc(csize_t(bridgeBufSize))
    if ev != nil and buf != nil:
      var toMs: DWORD = 2000
      discard wsaSetsockopt(sh.sock, SOL_SOCKET, SO_RCVTIMEO, addr toMs, int32(sizeof(toMs)))
      while true:
        let n = wsaRecv(sh.sock, buf, int32(bridgeBufSize), 0)
        if n == 0: break
        if n < 0:
          let err = WSAGetLastError()
          if err == 10060 or err == WSAEWOULDBLOCK or err == WSAEINTR: # WSAETIMEDOUT
            if WaitForSingleObject(sh.stopEv, 0) == WAIT_OBJECT_0: break
            continue
          break
        var off = 0
        var ok = true
        while off < int(n):
          let k = pipeOverlappedIo(sh.pipe, ev, sh.stopEv, false, cast[pointer](cast[uint](buf) + uint(off)), int(n) - off)
          if k <= 0:
            ok = false
            break
          off += k
        if not ok: break
    if buf != nil: cFree(buf)
    if ev != nil: discard CloseHandle(ev)
    discard SetEvent(sh.stopEv)
    discard wsaShutdown(sh.sock, SD_BOTH)
    releaseBridge(sh)
    0

  proc startBridge(pipe: HANDLE, sock: WinSocket): bool {.gcsafe, raises: [].} =
    let stopEv = CreateEventW(nil, 1, 0, nil)
    if stopEv == nil:
      discard CloseHandle(pipe)
      discard wsaClose(sock)
      return false
    let sh = cast[ptr BridgeShared](cCalloc(1, csize_t(sizeof(BridgeShared))))
    sh.pipe = pipe
    sh.stopEv = stopEv
    sh.sock = sock
    sh.refs.store(2, moRelaxed)
    let t1 = CreateThread(nil, 65536, bridgeInThread, sh, 0, nil)
    if t1 == nil:
      sh.refs.store(1, moRelaxed)
      releaseBridge(sh)
      return false
    discard CloseHandle(t1)
    let t2 = CreateThread(nil, 65536, bridgeOutThread, sh, 0, nil)
    if t2 == nil:
      discard SetEvent(stopEv)
      releaseBridge(sh)
      return false
    discard CloseHandle(t2)
    true

  proc checkPipeOwner(h: HANDLE): bool =
    var owner: pointer = nil
    var sd: pointer = nil
    if GetSecurityInfo(h, SE_KERNEL_OBJECT, OWNER_SECURITY_INFORMATION, addr owner, nil, nil, nil, addr sd) != 0:
      return false
    let who = sidString(owner)
    discard LocalFree(sd)
    let me = mySid()
    who.len > 0 and (who == me or who == "S-1-5-32-544" or who == "S-1-5-18")

  proc winPipeConnect*(address: string): int =
    ## Connect to a local named pipe and return a bridged loopback socket fd, or -1.
    let name = pipeName(address)
    let w = toWide(name)
    var h = INVALID_HANDLE_VALUE
    for tries in 0 .. 5:
      h = CreateFileW(unsafeAddr w[0], GENERIC_READ or GENERIC_WRITE, 0, nil, OPEN_EXISTING,
                      FILE_FLAG_OVERLAPPED or SECURITY_SQOS_PRESENT or SECURITY_IDENTIFICATION, nil)
      if h != INVALID_HANDLE_VALUE: break
      let e = GetLastError()
      if e == ERROR_PIPE_BUSY and tries < 5:
        discard WaitNamedPipeW(unsafeAddr w[0], 1000)
        continue
      return -1
    if h == INVALID_HANDLE_VALUE: return -1
    if not checkPipeOwner(h):
      discard CloseHandle(h)
      return -1
    let (a, b) = tcpPair()
    if a < 0:
      discard CloseHandle(h)
      return -1
    if not startBridge(h, cast[WinSocket](b)):
      discard wsaClose(cast[WinSocket](a))
      return -1
    a

  type
    PipeListenerState = object
      cs: CRITICAL_SECTION
      queue: array[128, WinSocket]
      qHead, qTail, qLen: int32
      stopEv: HANDLE
      pokeSock: WinSocket
      firstPipe: HANDLE
      sd: pointer
      wname: array[260, uint16]

    WinPipeListener* = ref object
      notifyFd*: int
      st: ptr PipeListenerState
      thread: HANDLE

  proc createPipeInstance(wname: ptr uint16, sd: pointer, first: bool): HANDLE {.gcsafe, raises: [].} =
    var sa = SECURITY_ATTRIBUTES(nLength: DWORD(sizeof(SECURITY_ATTRIBUTES)), lpSecurityDescriptor: sd, bInheritHandle: 0)
    let openMode = PIPE_ACCESS_DUPLEX or FILE_FLAG_OVERLAPPED or (if first: FILE_FLAG_FIRST_PIPE_INSTANCE else: 0'u32)
    CreateNamedPipeW(wname, openMode, PIPE_TYPE_BYTE or PIPE_REJECT_REMOTE_CLIENTS,
                     PIPE_UNLIMITED_INSTANCES, pipeBufSize, pipeBufSize, 0, addr sa)

  proc tcpPairRaw(): (WinSocket, WinSocket) {.gcsafe, raises: [].} =
    let srv = wsaSocket(AF_INET, SOCK_STREAM, IPPROTO_TCP)
    if srv == INVALID_SOCKET: return (INVALID_SOCKET, INVALID_SOCKET)
    var sa: WinSockAddrIn
    sa.sin_family = uint16(AF_INET)
    sa.sin_port = 0
    sa.sin_addr = [127'u8, 0, 0, 1]
    if wsaBind(srv, cast[ptr WinSockAddr](addr sa), int32(sizeof(sa))) != 0 or wsaListen(srv, 1) != 0:
      discard wsaClose(srv)
      return (INVALID_SOCKET, INVALID_SOCKET)
    var slen = int32(sizeof(sa))
    if wsaGetsockname(srv, cast[ptr WinSockAddr](addr sa), addr slen) != 0:
      discard wsaClose(srv)
      return (INVALID_SOCKET, INVALID_SOCKET)
    let c = wsaSocket(AF_INET, SOCK_STREAM, IPPROTO_TCP)
    if c == INVALID_SOCKET:
      discard wsaClose(srv)
      return (INVALID_SOCKET, INVALID_SOCKET)
    var one: int32 = 1
    discard wsaSetsockopt(c, IPPROTO_TCP, TCP_NODELAY, addr one, int32(sizeof(one)))
    if wsaConnect(c, cast[ptr WinSockAddr](addr sa), slen) != 0:
      discard wsaClose(c)
      discard wsaClose(srv)
      return (INVALID_SOCKET, INVALID_SOCKET)
    let a = wsaAccept(srv, nil, nil)
    discard wsaClose(srv)
    if a == INVALID_SOCKET:
      discard wsaClose(c)
      return (INVALID_SOCKET, INVALID_SOCKET)
    discard wsaSetsockopt(a, IPPROTO_TCP, TCP_NODELAY, addr one, int32(sizeof(one)))
    (a, c)

  proc pipeListenThread(param: pointer): DWORD {.stdcall, gcsafe, raises: [].} =
    let st = cast[ptr PipeListenerState](param)
    let ev = CreateEventW(nil, 1, 0, nil)
    if ev == nil:
      discard CloseHandle(st.firstPipe)
      return 0
    var cur = st.firstPipe
    while true:
      var ov: OVERLAPPED
      ov.hEvent = ev
      var connected = false
      if ConnectNamedPipe(cur, addr ov) != 0:
        connected = true
      else:
        let e = GetLastError()
        if e == ERROR_PIPE_CONNECTED:
          connected = true
        elif e == ERROR_IO_PENDING:
          var hs = [ev, st.stopEv]
          var dummy: DWORD = 0
          if WaitForMultipleObjects(2, addr hs[0], 0, INFINITE) != WAIT_OBJECT_0:
            discard CancelIoEx(cur, addr ov)
            discard GetOverlappedResult(cur, addr ov, addr dummy, 1)
            discard CloseHandle(cur)
            discard CloseHandle(ev)
            return 0
          connected = GetOverlappedResult(cur, addr ov, addr dummy, 1) != 0
      var next = INVALID_HANDLE_VALUE
      while true:
        next = createPipeInstance(addr st.wname[0], st.sd, false)
        if next != INVALID_HANDLE_VALUE: break
        if WaitForSingleObject(st.stopEv, 1000) == WAIT_OBJECT_0:
          discard CloseHandle(cur)
          discard CloseHandle(ev)
          return 0
      let client = cur
      cur = next
      if not connected:
        discard CloseHandle(client)
        continue
      let (a, b) = tcpPairRaw()
      if a == INVALID_SOCKET:
        discard CloseHandle(client)
        continue
      if not startBridge(client, b):
        discard wsaClose(a)
        continue
      var pushed = false
      EnterCriticalSection(addr st.cs)
      if st.qLen < 128:
        st.queue[st.qTail] = a
        st.qTail = (st.qTail + 1) mod 128
        inc st.qLen
        pushed = true
      LeaveCriticalSection(addr st.cs)
      if not pushed:
        discard wsaClose(a)
        continue
      var b1 = 1'u8
      if wsaSend(st.pokeSock, addr b1, 1, 0) <= 0:
        discard CloseHandle(cur)
        discard CloseHandle(ev)
        return 0
    0

  proc winPipeListen*(address: string, alreadyRunning: var bool): WinPipeListener =
    alreadyRunning = false
    wsaInit()
    let sid = mySid()
    if sid.len == 0: return nil
    let sddl = toWide("D:P(A;;GA;;;SY)(A;;GA;;;" & sid & ")")
    var sd: pointer = nil
    if ConvertStringSecurityDescriptorToSecurityDescriptorW(unsafeAddr sddl[0], SDDL_REVISION_1, addr sd, nil) == 0:
      return nil
    let name = pipeName(address)
    let w = toWide(name)
    if w.len > 260:
      discard LocalFree(sd)
      return nil
    let first = createPipeInstance(unsafeAddr w[0], sd, true)
    if first == INVALID_HANDLE_VALUE:
      if GetLastError() == ERROR_ACCESS_DENIED: alreadyRunning = true
      discard LocalFree(sd)
      return nil
    let (notify, poke) = tcpPair()
    if notify < 0:
      discard CloseHandle(first)
      discard LocalFree(sd)
      return nil
    let stopEv = CreateEventW(nil, 1, 0, nil)
    if stopEv == nil:
      discard wsaClose(cast[WinSocket](notify))
      discard wsaClose(cast[WinSocket](poke))
      discard CloseHandle(first)
      discard LocalFree(sd)
      return nil
    let st = cast[ptr PipeListenerState](cCalloc(1, csize_t(sizeof(PipeListenerState))))
    InitializeCriticalSection(addr st.cs)
    st.stopEv = stopEv
    st.pokeSock = cast[WinSocket](poke)
    st.firstPipe = first
    st.sd = sd
    for i in 0 ..< w.len: st.wname[i] = w[i]
    let th = CreateThread(nil, 65536, pipeListenThread, st, 0, nil)
    if th == nil:
      DeleteCriticalSection(addr st.cs)
      cFree(st)
      discard CloseHandle(stopEv)
      discard wsaClose(cast[WinSocket](notify))
      discard wsaClose(cast[WinSocket](poke))
      discard CloseHandle(first)
      discard LocalFree(sd)
      return nil
    WinPipeListener(notifyFd: notify, st: st, thread: th)

  proc winPipeAccept*(l: WinPipeListener): int =
    ## Pop one accepted client socket (non-blocking), or -1 if none.
    if l == nil or l.st == nil: return -1
    var b: uint8
    discard wsaRecv(cast[WinSocket](l.notifyFd), addr b, 1, 0)
    result = -1
    EnterCriticalSection(addr l.st.cs)
    if l.st.qLen > 0:
      result = cast[int](l.st.queue[l.st.qHead])
      l.st.qHead = (l.st.qHead + 1) mod 128
      dec l.st.qLen
    LeaveCriticalSection(addr l.st.cs)

  proc winPipeClose*(l: WinPipeListener) =
    if l == nil or l.st == nil: return
    discard SetEvent(l.st.stopEv)
    if l.notifyFd >= 0:
      discard wsaClose(cast[WinSocket](l.notifyFd))
      l.notifyFd = -1
    if l.thread != nil:
      discard WaitForSingleObject(l.thread, 2000)
      discard CloseHandle(l.thread)
      l.thread = nil
    discard wsaClose(l.st.pokeSock)
    discard CloseHandle(l.st.stopEv)
    EnterCriticalSection(addr l.st.cs)
    while l.st.qLen > 0:
      discard wsaClose(l.st.queue[l.st.qHead])
      l.st.qHead = (l.st.qHead + 1) mod 128
      dec l.st.qLen
    LeaveCriticalSection(addr l.st.cs)
    DeleteCriticalSection(addr l.st.cs)
    if l.st.sd != nil: discard LocalFree(l.st.sd)
    cFree(l.st)
    l.st = nil

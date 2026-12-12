# Native Windows 11 Evaluation & Toolchain Blocker (`vitals-swift`)

Status: **Blocked by unavailable user-level native Windows toolchain** (no WSL2, no admin/UAC).

## Toolchain Verification (Host & `tools/shootout/win-toolchains.json`)

Per `tools/shootout/win-toolchains.json` (produced in `W-DESKTO-1233`):

- `toolchains.swift.installed`: `false`
- `toolchains.swift.install_scope`: `"unavailable_user_level"`
- `toolchains.swift.notes`: *"Swift 6.4.3 for Windows is distributed only as a WiX Burn .exe installer and requires Visual Studio 2022/Build Tools (MSVC VC.Tools + Windows 11 SDK) and Git.Git, which require admin/UAC installation and are not present on this host."*

Direct native Windows 11 host verification (PowerShell with `tools/shootout/win-env.ps1` sourced):

- `swift`: `NOT FOUND`
- `swiftc`: `NOT FOUND`
- `C:\Program Files\Swift`: `False`
- `%LOCALAPPDATA%\Programs\Swift`: `False`
- `C:\Program Files\Microsoft Visual Studio`: `False`
- `C:\Program Files (x86)\Microsoft Visual Studio`: `False`
- `C:\Program Files (x86)\Windows Kits`: `False`
- `cl`, `clang-cl`, `vswhere`, `git`: `NOT FOUND`

## Exact Blocker

Official Swift for Windows (6.x) cannot be installed or used at user level without admin/UAC or WSL2 because:

1. **Installer format**: Official Windows releases are distributed as a WiX Burn `.exe` bundle rather than a standalone portable zip archive.
2. **MSVC & Windows SDK runtime/link dependency**: Even if unpacked, `swiftc` on Windows compiles against the MSVC ABI (`x86_64-unknown-windows-msvc`) and requires Visual Studio Build Tools (`Microsoft.VisualStudio.Component.VC.Tools.x86.x64`) and the Windows 11 SDK (`ucrt`, `um`, `shared` headers and import libraries) for Swift's `WinSDK`/`ucrt` overlays and linking. MinGW-w64 (`x86_64-w64-mingw32`) is not a supported Swift Windows target.
3. Neither Visual Studio Build Tools nor the Windows 11 SDK is installed on this host, and both require administrator/UAC privileges to install.

## Porting Scope Once Unblocked

If a native Windows host has Visual Studio Build Tools + Windows 11 SDK + Swift for Windows installed, porting `testlangs/swift` will require:

1. **`Package.swift`**: Add Windows linker settings (`ws2_32`, `iphlpapi`, `pdh`, `powrprof`, `psapi`, `kernel32`).
2. **`Sources/vitals-swift/LibC.swift`**: Add `#elseif canImport(WinSDK)` importing `WinSDK` and `ucrt` (currently only `Darwin`, `Glibc`, and `Musl`).
3. **`Sources/vitals-swift/Sys.swift`**: Replace POSIX calls (`clock_gettime`, `nanosleep`, `open`/`read`/`write`/`fstat`/`stat`/`opendir`/`readdir`, `fsync`, `getifaddrs`, `localtime_r`, `rusage`) with Win32/UCRT equivalents (`GetSystemTimeAsFileTime`, `QueryPerformanceCounter`, `Sleep`, `CreateFileW`/`FlushFileBuffers`/`MoveFileExW`, `GetAdaptersAddresses`, `localtime_s`, `GetProcessTimes`).
4. **`Sources/vitals-swift/Daemon.swift` & `Proto.swift`**: Replace `poll(2)`, `AF_UNIX`, `flock`, `fcntl`, and POSIX signals with Winsock2 (`WSAStartup`, `WSAPoll`) + Windows Named Pipes (`\\.\pipe\...`) or `AF_UNIX`, `LockFileEx`, and `SetConsoleCtrlHandler`.
5. **`Sources/vitals-swift/Collect/Collect.swift` + `Collect/Windows.swift`**: Add `#elseif os(Windows) typealias Collector = WindowsCollector` implementing CPU/memory/disk/network/power/process collection via Win32 (`GetSystemTimes`, `GlobalMemoryStatusEx`, `GetIfTable2`, `DeviceIoControl`/`IOCTL_DISK_PERFORMANCE`, `GetSystemPowerStatus`, `CreateToolhelp32Snapshot`).
6. **`Sources/vitals-swift/TUI/Term.swift`**: Replace `termios`/`ioctl(TIOCGWINSZ)`/`SIGWINCH` with Win32 Console API (`SetConsoleMode` with `ENABLE_VIRTUAL_TERMINAL_PROCESSING` and `ENABLE_VIRTUAL_TERMINAL_INPUT`, `GetConsoleScreenBufferInfo`).

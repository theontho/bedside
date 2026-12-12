# Native Windows 11 Evaluation & Toolchain/Runtime Blocker (`vitals-objc`)

Status: **Blocked by unavailable user-level Objective-C ARC + Foundation runtime on native Windows** (no WSL2, no admin/UAC).

## Toolchain Verification (Host & `tools/shootout/win-toolchains.json`)

Per `tools/shootout/win-toolchains.json` (produced in `W-DESKTO-1233`):

- `toolchains.objc.installed`: `false`
- `toolchains.objc.install_scope`: `"unavailable_user_level"`
- `toolchains.objc.notes`: *"No standalone user-level native Windows GNUstep/Objective-C (libobjc2 + Foundation) release; GNUstep on Windows requires MSYS2/MSVC builds."*

Direct native Windows 11 host verification (PowerShell with `tools/shootout/win-env.ps1` sourced):

- **Installed compilers on host**:
  - `gcc`: WinLibs MinGW-w64 GCC 16.2.0 (`%LOCALAPPDATA%\bedside-toolchains\mingw64\bin\gcc.exe`)
  - `zig`: Zig 0.17.1 (`%LOCALAPPDATA%\bedside-toolchains\zig\zig.exe`, bundling Clang 22.1.8 via `zig cc`)
- **Missing prerequisites**:
  - `clang`, `clang-cl`, `cl`, `vswhere`, `git`, `sh`, `gnustep-config`: `NOT FOUND` (`bash` resolves only to the WindowsApps WSL stub; WSL2 is prohibited)
  - `C:\Program Files\Microsoft Visual Studio`, `C:\Program Files (x86)\Microsoft Visual Studio`, `C:\Program Files (x86)\Windows Kits`, `C:\msys64`, `C:\GNUstep`: all `False`

## Concrete Compiler & Runtime Probes

1. **WinLibs MinGW-w64 GCC 16.2.0**:
   - `gcc -fsyntax-only -x objective-c probe.m` (bare `@interface`) exits `0`, confirming GCC's legacy ObjC frontend is present.
   - `gcc -fsyntax-only -x objective-c -fobjc-arc probe.m` fails with:
     `gcc.exe: error: unrecognized command-line option '-fobjc-arc'; did you mean '-fobjc-gc'?`
   - `gcc -fsyntax-only -x objective-c` with `#import <Foundation/Foundation.h>` fails with:
     `fatal error: Foundation/Foundation.h: No such file or directory`
   - MinGW-w64 ships neither `libobjc2` nor `gnustep-base`, and GCC has never implemented Objective-C ARC (`-fobjc-arc`), Clang blocks (`-fblocks`), or the `gnustep-2.2` non-fragile ABI.

2. **Zig CC (Clang 22.1.8)**:
   - `zig cc -fsyntax-only -x objective-c -fobjc-arc probe.m` fails with:
     `error: -fobjc-arc is not supported on platforms using the legacy runtime`
   - `zig cc -fsyntax-only -x objective-c -fobjc-runtime=gnustep-2.2 -fobjc-arc probe.m` fails in Zig's driver argument parser (`checking cache failed: file_open FileNotFound ...\.2`).
   - `zig cc -fsyntax-only -x objective-c` with `#import <objc/objc.h>` fails with:
     `fatal error: 'objc/objc.h' file not found`
   - Zig ships no Objective-C runtime (`libobjc2`) and no Foundation (`gnustep-base`).

## Exact Blocker

`testlangs/objc` is written in modern Objective-C with **ARC (`-fobjc-arc`)**, **blocks (`-fblocks`)**, and **Foundation (`#import <Foundation/Foundation.h>`)** across all 50+ `.m`/`.h` files (`NSObject`, `NSString`, `NSMutableString`, `NSData`, `NSMutableData`, `NSArray`, `NSMutableArray`, `NSDictionary`, `@autoreleasepool`, `NS_ASSUME_NONNULL_BEGIN`, etc.).

Building GNUstep (`gnustep/libobjc2` + `gnustep/tools-make` + `gnustep/libs-base`) from source on native Windows requires one of two environments that are unavailable user-level on this host:

1. **GNUstep Windows MSVC toolchain (`clang-cl` + MSVC + Windows SDK)**: Requires Visual Studio Build Tools (`VC.Tools`) and Windows 11 SDK, which are absent and require administrator/UAC installation.
2. **MSYS2 (`clang64` / `ucrt64`)**: `gnustep/tools-make` and `gnustep/libs-base` rely on POSIX `/bin/sh` + Autoconf `./configure` + standalone `clang` + `libffi`/`libiconv`/pthread packages. Neither MSYS2 (`C:\msys64`) nor a native POSIX shell (`sh`) is present on this host (and WSL2 is prohibited).

Because no standalone user-level native Windows `libobjc2` + `gnustep-base` binary release or buildable environment exists on this host, `testlangs/objc` cannot be compiled or run natively on Windows 11 here.

## Porting Scope Once Unblocked

If a native Windows host has GNUstep (`libobjc2` + `gnustep-base` with Clang ARC/blocks) installed via MSYS2 `clang64` or the GNUstep MSVC toolchain, porting `testlangs/objc` will require:

1. **Build system (`Makefile` / Windows build script)**: Add Windows branch targeting `clang`/`clang-cl`, linking `gnustep-base`, `objc`, `ws2_32`, `iphlpapi`, `pdh`, `powrprof`, `psapi`.
2. **`src/VTCommon.h` & `src/VTCommon.m`**: Add `#elif defined(_WIN32)` (`VT_WINDOWS 1`) alongside `VT_LINUX`/`VT_MACOS` (currently `#error "vitals supports Linux and macOS"`), and implement Win32/UCRT file I/O, atomic replace (`MoveFileExW`), `FlushFileBuffers`, monotonic/wall clocks, and `VTExitProcess`.
3. **`src/VTDaemon.m` & `src/VTProto.m`**: Replace `poll(2)`, `AF_UNIX`, `flock`, `fcntl`, and `sigaction` with Winsock2 (`WSAPoll`) + Windows Named Pipes (`\\.\pipe\...`) or `AF_UNIX`, `LockFileEx`, and `SetConsoleCtrlHandler`.
4. **`src/win/VTCollectWin.m` & `src/VTProcs.m`**: Implement `VTCollector` and process scanning via Win32 APIs (`GetSystemTimes`, `GlobalMemoryStatusEx`, `GetIfTable2`, `CreateToolhelp32Snapshot`, `GetSystemPowerStatus`).
5. **`src/VTTerm.m`**: Replace `termios`/`ioctl(TIOCGWINSZ)`/`SIGWINCH` with Win32 Console API VT mode (`ENABLE_VIRTUAL_TERMINAL_PROCESSING` / `ENABLE_VIRTUAL_TERMINAL_INPUT`).

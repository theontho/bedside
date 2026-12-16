# Native Windows 11 Shootout (No WSL2)

> The ports, the harness and the measurement scripts named here (`testlangs/...`, `tools/shootout/...`) now live in
> [bedside-testlangs](https://github.com/theontho/bedside-testlangs); this repository keeps the results.

This report benchmarks root `bedside.exe` (Rust) and all fourteen native Windows
11 language ports in [testlangs/](https://github.com/theontho/bedside-testlangs/blob/main/testlangs/README.md) side-by-side on
Windows 11 x86_64 with **no WSL2** and **no administrator/UAC privileges**:

- **15 runnable implementations**: `bedside` (root Rust), `rust`, `zig`, `c`,
  `cpp`, `go`, `odin`, `nim`, `csharp`, `java`, `kotlin-jvm`, `kotlin-native`,
  `ts` (Bun), `lisp` (SBCL), and `python`.
- **2 blocked implementations**: `swift` and `objc` (unavailable user-level
  toolchains on native Windows without MSVC/Windows SDK or MSYS2; documented in
  [Section 5](#5-port-limitations--toolchain-blockers)).

All raw and summary CSVs are checked into [docs/shootout/](shootout/):

- [idle-win.csv](shootout/idle-win.csv) and [idle-samples-win.csv](shootout/idle-samples-win.csv)
- [latency-win.csv](shootout/latency-win.csv) and [latency-runs-win.csv](shootout/latency-runs-win.csv)
- [parity-win.csv](shootout/parity-win.csv)
- [binaries-win.csv](shootout/binaries-win.csv)
- [builds-win.csv](shootout/builds-win.csv)

The benchmark runner is [tools/shootout/win_shootout.py](https://github.com/theontho/bedside-testlangs/blob/main/tools/shootout/win_shootout.py),
using the user-level toolchain manifest [tools/shootout/win-toolchains.json](https://github.com/theontho/bedside-testlangs/blob/main/tools/shootout/win-toolchains.json)
and PowerShell helper [tools/shootout/win-env.ps1](https://github.com/theontho/bedside-testlangs/blob/main/tools/shootout/win-env.ps1).

---

## Machine & Methodology

| Field | Value |
|---|---|
| **Host** | `DESKTOP-UE81E8K` |
| **CPU** | 13th Gen Intel(R) Core(TM) i7-13700K (16 cores, 24 logical processors) |
| **RAM** | 31.7 GB |
| **OS** | Microsoft Windows 11 Pro 10.0.26300 (Build 26300), x86_64 |
| **WSL2** | **No** (100% native Windows binaries, Win32 APIs, and Windows Python 3.13.14) |
| **Timestamp (UTC)** | `2026-12-12T00:00:03Z` |

**Measurement method:**

- All 15 daemons were launched concurrently in scratch data directories with an
  empty config (`--config empty.toml`) and isolated native Windows IPC
  (`\\.\pipe\bedside-shootout-...` named pipes for 13 targets; native Windows
  `AF_UNIX` socket files for `kotlin-jvm` and `kotlin-native`).
- **Idle daemon sampling**: After a 5.0 s warm-up, all 15 running daemons were
  sampled every 2.0 s for 60.0 s using native Win32 `GetProcessTimes`,
  `K32GetProcessMemoryInfo`, and `CreateToolhelp32Snapshot` via Python `ctypes`
  (zero third-party dependencies). Windows `conhost.exe` console host helper
  processes are excluded from descendant totals so WorkingSet and Private memory
  reflect each daemon's actual footprint. CPU % is expressed as percentage of
  one logical core across the 60 s window, with min–max across three 20 s
  sub-windows. Note that Windows `GetProcessTimes` ticks in 15.625 ms quanta
  (~0.026% CPU resolution over 60 s, ~0.078% per 20 s sub-window).
- **CLI latencies**: 5 sequential runs per command (`status`, `--dump 160x48`,
  `export --since 1h --csv`, `summary --since 1h`, `fsck`) against each target's
  live scratch daemon.
- **Native parity**: 9 checks per target (`--version`, `daemon_ready`, `status`,
  `--dump 160x48`, `--dump 80x24`, `export --since 1h --csv`,
  `summary --since 1h`, `fsck`, and `cross_fsck` running root `bedside.exe fsck`
  against each port's WAL/data directory).
- **Release build times**: Clean release build followed immediately by a no-op
  build using isolated compiler cache directories (`CARGO_TARGET_DIR`,
  `ZIG_LOCAL_CACHE_DIR`, `GOCACHE`, `NIMCACHE`, `BUN_INSTALL_CACHE_DIR`,
  `BUILD_DIR`) or explicit pre-clean commands.

---

## Native Windows Toolchains

All installed toolchains live user-level under `%LOCALAPPDATA%\bedside-toolchains`,
`%USERPROFILE%\.cargo`, `%USERPROFILE%\.bun`, or `%USERPROFILE%\.dotnet`
(no UAC/admin, no Visual Studio/MSVC, no WSL2):

| Language / Tool | Status | Version | Notes |
|---|---|---|---|
| **Rust (`bedside`, `rust`)** | Installed | `rustc 1.100.1`, `cargo 1.100.1` | `x86_64-pc-windows-gnu` + WinLibs MinGW-w64 import libs |
| **Zig (`zig`)** | Installed | `0.17.1` | Official Windows x86_64 zip; also provides `zig cc` / `zig c++` |
| **C / C++ (`c`, `cpp`)** | Installed | `zig cc` / `zig c++` (Clang `22.1.8`) | MinGW-w64 `mingw32-make` drives `testlangs/cpp/Makefile` |
| **MinGW-w64 (`gcc`)** | Installed | WinLibs GCC `16.2.0` (UCRT) | Import libs for Rust/Odin; C backend for Nim |
| **Go (`go`)** | Installed | `go1.27.5 windows/amd64` | Official Windows zip |
| **Odin (`odin`)** | Installed | `dev-2026-12-nightly:709b1cf` | Bundled `lld-link` + MinGW-w64 CRT/import libs |
| **Nim (`nim`)** | Installed | `2.4.2 [Windows: amd64]` | `--mm:orc --cc:gcc -d:release` |
| **C# / .NET (`csharp`)** | Installed | `.NET SDK 10.0.405` | Framework-dependent apphost (`IsAotCompatible=true`) |
| **Java (`java`)** | Installed | Temurin OpenJDK `27.0.1.1` | `javac`/`jar` + JDK 27 AOT cache (`-XX:AOTCache`) |
| **Kotlin (`kotlin-jvm`, `kotlin-native`)** | Installed | Kotlin `2.5.0` / Gradle `9.8.2` | JDK 27 + AOT cache (JVM); `mingwX64` executable (Native) |
| **TypeScript / Bun (`ts`)** | Installed | Bun `1.4.5` | `bun build --compile --minify --target=bun-windows-x64` |
| **Common Lisp (`lisp`)** | Installed | SBCL `2.6.11` | MSI unpacked user-level via `msiexec /a`; standalone image |
| **Python (`python`)** | Installed | Python `3.13.14` | Preinstalled native Windows Python; stdlib + `ctypes` only |
| **Swift (`swift`)** | **Blocked** | — | Requires WiX Burn `.exe` + MSVC VC.Tools + Windows 11 SDK |
| **Objective-C (`objc`)** | **Blocked** | — | Requires ARC + `libobjc2` + `gnustep-base` (MSVC or MSYS2) |

---

## 1. Idle Daemon Resource Usage

All 15 daemons running side-by-side for 60.0 s (interval 2.0 s, 31 samples per
target, 3 sub-windows of 20 s). Data: [shootout/idle-win.csv](shootout/idle-win.csv).

| Target | Status | CPU % (20 s min–max) | WorkingSet MB (mean / max) | Private MB (mean / max) | PIDs |
|---|---|---:|---:|---:|---:|
| **bedside** (root Rust) | ok | 0.156 (0.078–0.234) | 9.32 / 9.37 | 3.43 / 3.45 | 1 |
| **rust** (`vitals-rs`) | ok | 0.156 (0.078–0.234) | 9.02 / 9.09 | 3.40 / 3.47 | 1 |
| **zig** | ok | 0.208 (0.078–0.312) | 9.22 / 9.27 | 3.80 / 3.91 | 1 |
| **c** | ok | 0.156 (0.078–0.234) | 8.49 / 8.51 | 3.25 / 3.27 | 1 |
| **cpp** | ok | 0.182 (0.078–0.312) | 8.64 / 8.65 | 3.34 / 3.38 | 1 |
| **go** | ok | 0.052 (0.000–0.078) | 13.65 / 13.95 | 50.06 / 50.59 | 1 |
| **odin** | ok | 0.156 (0.000–0.312) | 9.06 / 9.11 | 7.38 / 7.44 | 1 |
| **nim** | ok | 0.130 (0.078–0.156) | 8.88 / 8.89 | 3.52 / 3.54 | 1 |
| **csharp** | ok | 0.469 (0.156–0.782) | 31.64 / 33.60 | 10.25 / 11.89 | 1 |
| **java** | ok | 0.339 (0.234–0.547) | 63.68 / 71.86 | 48.32 / 54.62 | 2 |
| **kotlin-jvm** | ok | 0.312 (0.234–0.391) | 64.79 / 70.57 | 48.97 / 53.12 | 2 |
| **kotlin-native** | ok | 0.156 (0.078–0.234) | 16.13 / 17.80 | 10.23 / 12.13 | 1 |
| **ts** (Bun) | ok | 0.703 (0.313–1.016) | 38.06 / 38.83 | 92.63 / 103.77 | 1 |
| **lisp** (SBCL) | ok | 0.182 (0.078–0.312) | 57.52 / 57.82 | 256.17 / 256.51 | 1 |
| **python** | ok | 0.234 (0.078–0.391) | 25.41 / 25.61 | 14.78 / 14.95 | 1 |

**Key observations:**

- **Native AOT systems languages cluster tightly**: `c`, `cpp`, `nim`, `rust`,
  `odin`, `zig`, and root `bedside` all sit at **8.5–9.4 MB WorkingSet** and
  **3.25–3.91 MB Private memory** (Odin 7.38 MB Private) with **0.13–0.21% CPU**.
  At this level, almost all cost is the Win32/NT telemetry syscalls
  (`NtQuerySystemInformation`, `GetIfTable2`, `DeviceIoControl`).
- **Go** achieves the lowest measured CPU (0.052% over 60 s) and modest
  WorkingSet (13.65 MB), while reserving ~50 MB Private commit for its runtime
  heap/arenas.
- **Kotlin/Native (`mingwX64`)** is dramatically lighter than **Kotlin/JVM**:
  16.1 MB WorkingSet / 10.2 MB Private / 0.156% CPU vs 64.8 MB WorkingSet /
  49.0 MB Private / 0.312% CPU.
- **JVM targets (`java`, `kotlin-jvm`)** show `PIDs = 2` because the `.cmd`
  launcher keeps `cmd.exe` (~8.9 MB WS) as parent of `java.exe` (~55 MB WS);
  both sit around 64–65 MB combined WorkingSet and ~0.31–0.34% CPU.
- **Managed/GC & scripting runtimes**: `python` uses 25.4 MB WS / 14.8 MB
  Private / 0.234% CPU; `csharp` (.NET 10) uses 31.6 MB WS / 10.3 MB Private /
  0.469% CPU; `lisp` (SBCL) has low CPU (0.182%) but commits a 256 MB dynamic
  heap (57.5 MB WS); `ts` (Bun/JSC) is the highest-CPU daemon at 0.703% with
  38.1 MB WS and 92.6 MB Private memory.

---

## 2. CLI Latencies

Median wall-clock time across 5 runs per command against each target's live
daemon (375/375 invocations succeeded with `rc=0`).
Data: [shootout/latency-win.csv](shootout/latency-win.csv) and
[shootout/latency-runs-win.csv](shootout/latency-runs-win.csv).

| Target | `status` (ms) | `--dump 160x48` (ms) | `export --csv` (ms) | `summary` (ms) | `fsck` (ms) |
|---|---:|---:|---:|---:|---:|
| **bedside** (root Rust) | 18.8 | 2605 | 21.3 | 21.6 | 15.2 |
| **rust** (`vitals-rs`) | 18.0 | 2608 | 25.3 | 26.0 | 15.1 |
| **zig** | 16.6 | 2619 | 24.1 | 24.6 | 15.5 |
| **c** | 17.2 | 2610 | 27.1 | 27.1 | 16.3 |
| **cpp** | 16.9 | 2625 | 28.2 | 27.6 | 16.3 |
| **go** | 17.2 | 2599 | 40.5 | 42.4 | 18.3 |
| **odin** | 19.0 | 2621 | 27.2 | 27.5 | 15.6 |
| **nim** | 17.7 | 2611 | 25.9 | 26.0 | 15.6 |
| **csharp** | 72.8 | 2810 | 120 | 102 | 62.1 |
| **java** | 181 | 2799 | 216 | 215 | 131 |
| **kotlin-jvm** | 122 | 2794 | 142 | 144 | 82.4 |
| **kotlin-native** | 18.3 | 2591 | 34.2 | 34.2 | 16.2 |
| **ts** (Bun) | 42.3 | 2607 | 107 | 137 | 53.4 |
| **lisp** (SBCL) | 70.3 | 2769 | 81.8 | 60.1 | 38.2 |
| **python** | 91.5 | 2801 | 238 | 235 | 83.4 |

**Key observations:**

- **Short-lived CLI startup (`status`, `fsck`)**: All 9 native compiled
  executables (`bedside`, `rust`, `zig`, `c`, `cpp`, `go`, `odin`, `nim`,
  `kotlin-native`) finish `fsck` in **15–18 ms** and `status` in **16.6–19.0 ms**
  (dominated by Windows `CreateProcess` + DLL loader overhead).
- **`export` and `summary`**: Root `bedside` leads at **21.3 / 21.6 ms**,
  followed closely by `zig`, `rust`, `nim`, `c`, `odin`, and `cpp` (24–28 ms).
- **VM / interpreter startup**: `ts` (Bun, 42–137 ms), `lisp` (SBCL, 38–82 ms),
  `csharp` (.NET 10, 62–120 ms), `python` (83–238 ms), `kotlin-jvm` (82–144 ms
  with JDK 27 AOT cache), and `java` (131–216 ms with JDK 27 AOT cache) reflect
  runtime initialization overhead on each CLI invocation.
- **`--dump 160x48`**: Every implementation spends ~2.6–2.8 s because `--dump`
  intentionally waits for live daemon tick(s) to populate rate-based graphs
  before rendering the 160x48 frame; startup differences add ~150–200 ms on top
  for JVM/CLR/Python.

---

## 3. Binary Sizes & Release Build Times

Binary sizes measured on the release artifact; clean and no-op build times
measured natively on Windows 11 with isolated caches or pre-clean steps.
Data: [shootout/binaries-win.csv](shootout/binaries-win.csv) and
[shootout/builds-win.csv](shootout/builds-win.csv).

Sizes here are in KiB and MiB (1024 and 1024² bytes), as in the CSV's `kb`
and `mb` columns; the website gives the same files in MB of 10⁶ bytes
(root `bedside.exe`: 2.32 MiB, 2.43 MB).

| Target | Release Artifact | Binary Size | Clean Build (s) | No-op Build (s) |
|---|---|---:|---:|---:|
| **bedside** (root Rust) | `target/release/bedside.exe` | 2,376.5 KiB (2.32 MiB) | 57.61 | 0.07 |
| **rust** (`vitals-rs`) | `testlangs/rust/target/release/vitals-rs.exe` | 1,473.0 KiB (1.44 MiB) | 30.87 | 0.06 |
| **zig** | `testlangs/zig/zig-out/bin/vitals-zig.exe` | 1,995.5 KiB (1.95 MiB) | 150.38 | 9.18 |
| **c** | `testlangs/c/build/vitals-c.exe` | 726.5 KiB (0.71 MiB) | 30.22 | 0.82 |
| **cpp** | `testlangs/cpp/build/vitals-cpp.exe` | 1,699.5 KiB (1.66 MiB) | 40.43 | 0.20 |
| **go** | `testlangs/go/build/vitals-go.exe` | 7,052.0 KiB (6.89 MiB) | 14.56 | 0.12 |
| **odin** | `testlangs/odin/build/vitals-odin.exe` | 1,696.5 KiB (1.66 MiB) | 20.58 | 18.74 |
| **nim** | `testlangs/nim/build/vitals-nim.exe` | 1,317.0 KiB (1.29 MiB) | 16.33 | 2.27 |
| **csharp** | `testlangs/csharp/src/bin/Release/net10.0/publish/vitals-cs.exe` | 158.5 KiB (0.15 MiB)* | 4.12 | 0.80 |
| **java** | `testlangs/java/build/vitals-java.jar` | 583.7 KiB (0.57 MiB)* | 8.80 | 7.27 |
| **kotlin-jvm** | `testlangs/kotlin/build/ktjvm/vitals-ktjvm.jar` | 2,866.4 KiB (2.80 MiB)* | 40.57 | 0.91 |
| **kotlin-native** | `testlangs/kotlin/build/bin/mingwX64/releaseExecutable/vitals-kt.exe` | 3,114.0 KiB (3.04 MiB) | 85.58 | 1.11 |
| **ts** (Bun) | `testlangs/ts/dist/vitals-ts.exe` | 113,002.5 KiB (110.35 MiB) | 0.59 | 0.32 |
| **lisp** (SBCL) | `testlangs/lisp/build/vitals-lisp.exe` | 45,444.9 KiB (44.38 MiB) | 9.53 | 1.45 |
| **python** | `testlangs/python/vitals_py/` (interpreted) | — | — | — |

*\*Framework/runtime-dependent artifacts: `vitals-cs.exe` is a .NET 10 apphost
paired with `vitals-cs.dll` and the installed .NET 10 runtime; `vitals-java.jar`
and `vitals-ktjvm.jar` require JDK 27 (and optionally their `.aot` cache).*

**Key observations:**

- **Smallest standalone native executable**: `c` (**726.5 KiB**), followed by
  `nim` (1.29 MiB), `rust` (1.44 MiB), `odin` (1.66 MiB), `cpp` (1.66 MiB), `zig`
  (1.95 MiB), root `bedside` (2.32 MiB), `kotlin-native` (3.04 MiB), and `go`
  (6.89 MiB).
- **Bundled-runtime executables**: `lisp` (44.38 MiB SBCL core image) and `ts`
  (110.35 MiB Bun + JavaScriptCore runtime).
- **Fastest clean builds**: `ts` (**0.59 s**), `csharp` (**4.12 s**), `java`
  (**8.80 s** including AOT cache training), `lisp` (**9.53 s**), `go`
  (**14.56 s**), `nim` (**16.33 s**), and `odin` (**20.58 s**).
- **Fastest no-op builds**: `rust` (**0.06 s**), `bedside` (**0.07 s**), `go`
  (**0.12 s**), `cpp` (**0.20 s**), `ts` (**0.32 s**), `csharp` (**0.80 s**),
  `c` (**0.82 s**), `kotlin-jvm` (**0.91 s**), and `kotlin-native` (**1.11 s**).
  `odin` (18.74 s) and `java` (7.27 s) recompile from scratch on each release
  invocation (`build.ps1` does not cache across runs). `zig` (150.38 s clean)
  compiles the Zig standard library and Windows CRT/bindings into an empty
  global cache on a completely cold build.

---

## 4. Native Windows Parity Results

Every target was verified against 9 native Windows end-to-end checks, including
`cross_fsck` (running root `bedside.exe fsck` directly on each port's scratch
WAL/data directory to confirm on-disk format compatibility).
Data: [shootout/parity-win.csv](shootout/parity-win.csv).

| Target | Score | `version` | `daemon` | `status` | `dump 160x48` | `dump 80x24` | `export` | `summary` | `fsck` | `cross_fsck` |
|---|---:|---|---|---|---|---|---|---|---|---|
| **bedside** | **9/9** | ok | ok | ok | ok | ok | ok | ok | ok | ok |
| **rust** | **9/9** | ok | ok | ok | ok | ok | ok | ok | ok | ok |
| **zig** | **9/9** | ok | ok | ok | ok | ok | ok | ok | ok | ok |
| **c** | **9/9** | ok | ok | ok | ok | ok | ok | ok | ok | ok |
| **cpp** | **9/9** | ok | ok | ok | ok | ok | ok | ok | ok | ok |
| **go** | **9/9** | ok | ok | ok | ok | ok | ok | ok | ok | ok |
| **odin** | **9/9** | ok | ok | ok | ok | ok | ok | ok | ok | ok |
| **nim** | **9/9** | ok | ok | ok | ok | ok | ok | ok | ok | ok |
| **csharp** | **9/9** | ok | ok | ok | ok | ok | ok | ok | ok | ok |
| **java** | **9/9** | ok | ok | ok | ok | ok | ok | ok | ok | ok |
| **kotlin-jvm** | **9/9** | ok | ok | ok | ok | ok | ok | ok | ok | ok |
| **kotlin-native** | **9/9** | ok | ok | ok | ok | ok | ok | ok | ok | ok |
| **ts** | **9/9** | ok | ok | ok | ok | ok | ok | ok | ok | ok |
| **lisp** | **9/9** | ok | ok | ok | ok | ok | ok | ok | ok | ok |
| **python** | **9/9** | ok | ok | ok | ok | ok | ok | ok | ok | ok |

All 15 targets scored **9/9 (135/135 total checks passed)**, and every port
also passed its native Windows unit test suite during Stages 2–3. Note that the
legacy POSIX parity harness (`testlangs/parity/parity.py`) requires POSIX
`pty`/`termios`/`fcntl` and therefore does not run on native Windows; native
Windows parity is verified directly by `tools/shootout/win_shootout.py`.

---

## 5. Port Limitations & Toolchain Blockers

### Blocked Languages (Documented in W-DESKTO-1248)

1. **Swift (`testlangs/swift`) — Blocked (user-level toolchain unavailable)**
   - See [testlangs/swift/docs/WINDOWS.md](https://github.com/theontho/bedside-testlangs/blob/main/testlangs/swift/docs/WINDOWS.md).
   - Swift 6.4.3 for Windows is distributed only as a WiX Burn `.exe` installer
     (no portable zip) and requires Visual Studio 2022/Build Tools (MSVC
     `VC.Tools`) plus the Windows 11 SDK (`ucrt`/`um`/`shared` headers and
     import libraries), which require administrator/UAC installation and are
     absent on this host. MinGW-w64 is not a supported Swift Windows target.
2. **Objective-C (`testlangs/objc`) — Blocked (user-level ARC + Foundation runtime unavailable)**
   - See [testlangs/objc/docs/WINDOWS.md](https://github.com/theontho/bedside-testlangs/blob/main/testlangs/objc/docs/WINDOWS.md).
   - `testlangs/objc` uses modern Objective-C ARC (`-fobjc-arc`), blocks
     (`-fblocks`), and Foundation (`gnustep-base` on `libobjc2`). Host probes
     confirmed WinLibs MinGW-w64 GCC 16.2.0 rejects `-fobjc-arc` and lacks
     `Foundation/Foundation.h`, and `zig cc` (Clang 22.1.8) lacks `libobjc2`
     and `gnustep-base`. Building GNUstep on Windows requires either MSVC +
     `clang-cl` + Windows SDK or MSYS2 (`clang64`), neither of which is
     available user-level without admin/UAC or WSL2.

### Native Windows Port Notes

- **Local IPC transport**: 13 implementations use Windows Named Pipes
  (`\\.\pipe\...`); `kotlin-jvm` and `kotlin-native` use native Windows
  `AF_UNIX` socket files (`--socket <short-path>`).
- **C# NativeAOT vs apphost**: `testlangs/csharp` is configured with
  `IsAotCompatible=true` (zero trim/AOT warnings), so `-p:Aot=true` works when
  MSVC `link.exe` + Windows SDK are installed. On this user-level host without
  MSVC, `dotnet publish -c Release` produces the framework-dependent apphost
  (`vitals-cs.exe`, 158.5 KB).
- **Odin linking without MSVC**: `testlangs/odin/build.ps1` automatically falls
  back to Odin's bundled `lld-link` paired with WinLibs MinGW-w64 import
  libraries and CRT when Visual Studio / Windows SDK is absent.
- **Platform-specific telemetry**: Consistent with root `bedside.exe`
  (`src/collect/windows.rs`), Linux/macOS-only subsystems (Intel RAPL helper,
  Apple SMC/IOReport, POSIX cgroup/process-group job tracker) are stubbed
  cleanly on Windows; CPU (per-core + MHz), memory/swap, disk I/O, network
  interfaces, filesystems, battery/power, and process tables are collected
  natively via Win32/NT APIs (`NtQuerySystemInformation`, `GlobalMemoryStatusEx`,
  `GetIfTable2`, `GetAdaptersAddresses`, `DeviceIoControl`, `GetSystemPowerStatus`,
  `CreateToolhelp32Snapshot`).

---

## Reproducing the Shootout

Run the full native Windows 11 shootout (no WSL2) from the repository root:

```sh
python -X utf8 tools\shootout\win_shootout.py --all --window 60 --interval 2 --warmup 5 --subwindows 3 --latency-runs 5 --out-dir docs\shootout --csv-suffix=-win
```

Run a quick smoke check (skipping release rebuilds):

```sh
python -X utf8 tools\shootout\win_shootout.py --all --skip-build --window 6 --interval 2 --warmup 3 --latency-runs 2 --out-dir target\shootout-win-smoke
```

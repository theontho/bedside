# vitals-swift compared with vitals (Zig), vitals-rs (Rust), vitals-odin and vitals-c

vitals-swift is a port of vitals (Zig) to Swift. It started from 783f5bc and
was brought up to main 8ac1005, including the 8b786d5 hardening merge. The
parity target is now Zig `main` (75c4048): the zig-fixes behaviours, the
process and sensors panels (zig-panels) and mouse, touch and scrolling
(zig-mouse) are ported; see "Catching up with main" below. It
uses only the Swift standard library, libc (`Darwin`, `Glibc`, `Musl`) and
OS frameworks. There are no packages and no Foundation imports. This document
records what the port showed.

## Compatibility checks

| check | result |
|---|---|
| `recode` of every Zig chunk on the Mac (7 raw, 2 1m, 1 15m) and gpu-box | byte-identical |
| `testlangs/c/tests/compare-cli.sh`: 14 commands (fsck, status, export, summary, jobs) on a copy of Zig data, Mac and gpu-box | identical output and exit codes (only live-data races differ) |
| fsck, 3 exports, summary (text and JSON) and status over a 3000-file `fuzz-chunks` corpus | identical output and exit codes |
| `import-host-telemetry` of synthetic archives (raw .htz/.csv, 1m and 15m .htz, CRC32 and CRC64 checks, one corrupt) | the same 22 chunk files, byte for byte; the same per-file messages |
| WAL handoff (`testlangs/c/tests/handoff.sh`), Zig→Swift→Zig→Swift on one data dir, Mac and gpu-box | identical exports, no lost samples |
| Zig `status`, `export`, `summary`, `jobs` and TUI against the Swift daemon (socket and TCP) | work, same output as the Swift client |
| Swift `status`, `export`, `summary`, `jobs` and TUI against the Zig daemon | work, same output as the Zig client |
| hostile `q` frames (i64 extremes, empty, over 200 000 buckets, over 16 MiB) to both daemons | the same `E BadRange` / `E TooLarge` answers |
| `--dump` against Zig: 15 sizes × 6 modes locally; 12 sizes × 5 modes against gpu-box and nas; zoom, ANSI, fleet, privacy, no daemon | identical layout; only graph samples and values taken a tick apart differ |
| series names, scales and info keys from the collectors | identical on the Mac (63), gpu-box (92 with NVML and RAPL) and nas (86 with AMD APU and ZFS) |

The Swift binary prints `vitals:` as its message prefix and accepts the same
options as the Zig binary, so the comparison scripts run unchanged. Its
`--version` and the daemon's `impl=` info line name it `vitals-swift`.

## Safety

Swift traps on integer overflow, on out-of-range array indexes, and on
converting a NaN or out-of-range Double to Int. These are the same classes of
fault that Zig's safe build turns into panics. The difference is that Swift
keeps the checks in release builds; there is no ReleaseFast. A missed case
therefore crashes the release daemon too. As in the C port, the answer was a
small set of deliberate helpers (`sat64`, `satInt`, `sat32`, `satU32`,
`clamp32`, `SANE_TIME`) and the explicit wrapping operators (`&+`, `&-`) where
the format specifies two's-complement wrap: WAL deltas and simple-8b.

Fuzzing found no traps in the finished code:

| run | result |
|---|---|
| unit tests (48 XCTest cases, macOS and Linux) | pass |
| `fuzz-chunks`, 200 000 mutations of real chunks (release) | 0 traps; 172 005 rejected as corrupt |
| `fuzz-wal`, 20 000 WALs with CRC-valid mutated records | 0 traps; all recovered |
| hostile fake daemon (7 scenarios × 14 TUI modes) and 40 s of keys and resizes in a pty | no traps, no spinning |
| `leaks --atExit` on the macOS collector over 100 samples | 0 leaks |

### Zig bugs found by this port

Beyond the lists in `testlangs/c/docs/COMPARISON.md` and the fixes in 8b786d5:

1. **macOS process scan stops at 8192 pids.** `proc_listallpids` is given a
   fixed 8192-entry buffer, so processes beyond it (and agents among them)
   are silently missed on a busy machine. Swift sizes the buffer from
   `proc_listallpids(nil, 0)`.
2. **IOReport `subscribed` dictionary leaked.** The dictionary that
   `IOReportCreateSubscription` returns through its out parameter is never
   released. 8b786d5 fixed the subscription itself, not this dictionary.

Found while porting the panels and fleet changes (Swift copies the
visible behaviour, so dumps stay identical):

3. **Fleet top-process name can overflow its buffer.** `onTop`
   (testlangs/zig/src/fleet.zig) copies `ucut(name, 32)` into a 32-byte array, but
   `ucut` counts code points: a name of 32 multi-byte characters from the
   wire is up to 128 bytes. That panics in safe builds and writes past the
   buffer in ReleaseFast.
4. **Process box header misaligned without the pid column.** Below 35
   columns the rows shift left by the dropped pid column, but the header
   draws the other column titles at x = 0 and then writes "Program" over
   them.
5. **Process scans continue in the classic view.** `pv.want_procs` is
   reset only when the btop view draws, so after `b` to classic the TUI
   keeps sending `p` requests (and the daemon keeps scanning) every
   interval.

The xz decoder in Zig's standard library and the one written here agree on
every test archive. Zig reports a damaged stream header as `WrongChecksum`;
Swift uses the same error names.

## Catching up with main

The second session brought the port from 8ac1005 to Zig main 75c4048:
zig-fixes, the process and sensors panels (daemon and TUI) and mouse,
touch and scrolling.

| check | result |
|---|---|
| `--dump` against `vitals-zig` over fake daemons with fixed process and sensor answers: btop at 30 sizes × 3 privacy levels × 3 hosts (panels with estimated energy, panels without, a daemon without panels), sort keys, `o`, wheel and `--scroll` on tall pages, classic, jobs, fleets of 40 and 300 hosts with scrolling | 1018 of 1018 identical |
| pty check: mouse modes on at start, off before the main screen on `q`, `SIGTERM`, `SIGINT`, `SIGHUP`, `SIGQUIT`, `SIGSEGV` and `^Z`, on again after it; nothing with `--no-mouse` or `mouse = false` | pass (Zig passes the same script) |
| unit tests (48 XCTest cases, macOS and Linux with Swift 6.2.1) | pass |

Friction met:

- **No Foundation means no threads or atomics library.** The fleet's DNS
  lookups run on a raw `pthread`. The lookup and the UI share a
  `pthread_mutex`, and `Unmanaged.passRetained` lets whichever side
  finishes last free the state, where Zig frees by an atomic flag.
- **Signal handlers and `^Z`.** Restoring the terminal from a signal
  handler cannot touch Swift objects, so the terminal state (fds, saved
  termios, whether the mouse is on) and the byte sequences live in
  `UnsafeMutablePointer` storage set up before the handlers. Handlers must
  be top-level functions to convert to `@convention(c)`; a captured
  closure does not.
- **Swift traps are signals Zig does not have.** A failed precondition or
  overflow raises `SIGTRAP` (`SIGILL` on some targets), so the crash
  handler also restores the terminal on `SIGTRAP`.
- **Sort stability.** Zig's process and sensor sorts are stable; Swift's
  `sort` is not documented to be. Both comparisons break ties by input
  order so the rows match Zig exactly.
- **Byte versus character indexing.** Command lines are cut and compared
  by bytes in Zig; `String` indexing is by grapheme, so `argsTail` and the
  name cut work on `utf8` views.
- **`main.swift` globals are not initialised under XCTest**: top-level
  `let`s there run as main's code, so a test calling `splitArgs` read an
  empty set and crashed. They became `static let`s, which are lazy.
- **NSObject names inside tests.** In an `XCTestCase` subclass `bind`
  is NSObject's method, not libc's; tests call it through a free function.

## What Swift made easier

- **Memory safety is free.** Arrays are bounds-checked and values are
  reference-counted, so a decoder bug is a trap, never silent corruption, and
  there is no allocator plumbing. The single `Reader` cursor (as in C and
  Rust) keeps every bound check in one place.
- **CoreFoundation is memory-managed.** CF types from IOKit are managed
  automatically, which removed nearly all the `CFRelease` bookkeeping that
  caused the Zig leaks. Private symbols loaded with `dlsym` need
  `@convention(c)` types returning `Unmanaged<>`, which state whether each
  object comes back owned or borrowed.
- **Tests.** XCTest via SwiftPM works with no setup on both systems. An
  executable target can be tested with `@testable import`.
- **Strings.** Unicode-aware `String` made the TUI's character-based label
  cuts and the UTF-8-safe JSON easy. The byte-level parsers use `[UInt8]` to
  avoid per-line String costs.

## What Swift made harder

- **No Foundation means rewriting basics.** Float formatting (Zig's `{d}`:
  shortest round-trip digits, then half-up rounding), local time, path
  helpers, JSON, and CFString-to-String conversion were all written by hand. On
  Linux this is worth it: a hello world that uses `JSONSerialization` and
  `String(format:)` is 56 MB stripped with `-static-stdlib`, against 6.0 MB
  without Foundation, and 16 KB against 12 KB dynamic. On macOS
  Foundation.framework is part of the OS. vitals-swift still links it there,
  through the IOKit overlay, at no cost.
- **Integer conversions are explicit everywhere.** `Int`, `Int32`,
  `UInt32`, `Int64` and `time_t` never mix implicitly. That is safe but
  verbose, and `Int64(someDouble)` traps on NaN, so every value from the
  network or disk goes through a saturating helper.
- **Glibc and Musl import C differently.** In Glibc, `RUSAGE_SELF` and
  `SOCK_STREAM` are enums, `pthread_t` is an integer and the
  `pthread_create` closure takes a non-optional pointer. Musl and Darwin
  differ on each, so these need `#if canImport(Glibc)` branches. `pipe2` and
  `statfs` are not exported by the Glibc module.
- **Compiler versions disagree on inference.** Code that Xcode's Swift 6.4
  accepted (`[d.get(...) ?? 0, ..., 0]`, an array literal indexed in a
  computed `Int64` property) failed to type-check with Swift 6.2.1 on Linux,
  and needed explicit `[Double]` / `[Int64]` annotations.
- **Name lookup surprises.** A method named `close()` or `get()` in a type
  hides the libc or global function of the same name inside that type, so the
  global needs another name (`closeFd`). `try?` flattens optionals, which
  silently changed two frame-reading loops. `while let x = try? f() where ...`
  is not valid syntax.
- **Signal handlers** cannot safely touch Swift globals, so the quit flag
  and the wake pipe live in raw C memory.
- **Release builds are whole-module.** A one-line edit rebuilds the whole
  release binary (about 28 s, the same as a clean build).

## Tool support

- **Toolchain on the Mac:** Xcode's Swift 6.4 builds and tests with no setup.
  swiftly installs a second toolchain (6.2.1) and the static Linux SDK for
  cross-compiling.
- **Toolchain on Arch:** Arch is not an official target. The Ubuntu 24.04
  tarball works at user level in `~/.local/opt/swift-6.2.1` once two sonames
  (ncurses 6, libxml2 2) are symlinked inside the toolchain. The linker then
  prints harmless "no version information available" warnings.
- **Fully static Linux binaries:** the static Linux SDK cross-compiles a
  static musl binary from the Mac that runs unchanged on Arch. Static
  binaries cannot `dlopen`, so NVML (GPU) series are missing there. The
  installed Linux build is therefore glibc with `--static-swift-stdlib`.
- **Profiling:** `sample` and `leaks` on macOS work on the Swift binary with
  symbols.

## Size and cost

| | Zig | C | Swift |
|---|---|---|---|
| source lines (cloc, code only) | 15,638 (main, with inline tests) | 17,656 src + 2,003 tests | 12,684 src + 403 tests |
| stripped binary, macOS arm64 | 1.05 MB | 330 KB | 889 KB |
| stripped binary, Linux x86_64 | 1.3 MB (unstripped) | 393 KB | 8.5 MB glibc with static Swift runtime; 10.0 MB static musl; 0.7 MB with the Swift runtime as .so files |

Linux runtime dependencies of the installed build: libc, libm, libstdc++ and
libgcc_s. The Swift runtime is linked statically (most of the 8 MB is
libswiftCore and its Unicode tables).

Build times on the Mac (M1 Pro, `-j 4`, machine under heavy load from other
agents):

| | debug | release |
|---|---|---|
| clean build | 11 s | 33 s |
| rebuild after a one-line edit | 2.3 s | 29 s |
| build directory | 91 MB (one configuration) | 175 MB `.build` with both |

Daemon cost over the same 60 s, with both installed daemons side by side. The
Zig daemons were also serving TUI clients:

| host | CPU (Swift / Zig) | RSS (Swift / Zig) |
|---|---|---|
| Mac, M1 Pro | 0.18% / 0.30% | 11.7 MB / 49.8 MB |
| gpu-box, NVIDIA + RAPL + jobs | 0.15% / 0.40% | 18.0 MB / 22.5 MB |
| nas, AMD APU + ZFS | 0.12% / 0.33% | 35.5 MB / 33.1 MB |

After the panels port (the daemon now answers `p`/`n` requests and drops
idle clients), over 120 s with both installed daemons side by side, no
client asking for processes:

| host | before: CPU / RSS (Swift vs Zig) | after: CPU / RSS (Swift vs Zig) |
|---|---|---|
| Mac, M1 Pro | 0.21% / 10.7 MB vs 0.21% / 17.2 MB | 0.17% / 11.8 MB vs 0.16% / 21.8 MB |
| lin-big-omarchy (gpu-box) | 0.28% / 18.7 MB vs 0.29% / 16.5 MB | 0.26% / 20.0 MB vs 0.83% / 18.8 MB |
| lin-omarchy | 0.11% / 10.4 MB vs 0.08% / 8.6 MB | 0.10% / 10.5 MB vs 0.19% / 7.1 MB |

The Zig daemon's Linux figures vary between samples (0.29% then 0.83% on
gpu-box), most likely with the TUI clients it serves; Swift's own cost did
not change.

`bench-sample` per sample: 514–535 µs Swift against 562–719 µs Zig on the
Mac, and 493–558 µs against 514–571 µs on Linux. `bench-jobs` with 4 live
jobs: 2028 µs against 2288 µs.

The TUI at 120x40 over 60 s used 29 ms of CPU and 8.8 MiB in Swift, against
20 ms and 8.0 MiB in Zig. Both drew 31 frames and wrote the same number of
bytes. Without a daemon (local sampling), 20 s cost 163 ms and 11.9 MB in
Swift against 161 ms and 12.7 MB in Zig.

## Effort

The port ran in one session, about 1 h 15 min of wall time from 21:13
(excluding a pause the coordinator ordered to free RAM). A coordinating agent
wrote the storage, protocol, CLI, reports, xz decoder, import and tests, in
about 230 tool calls. Three parallel agents took the rest:

| part | tool calls | wall time |
|---|---|---|
| macOS collector | 20 | 9 min |
| Linux collectors, fs, jobs, plug | 60 | 15 min |
| TUI | 73 | 28 min |

Most of the time went to output parity: Zig float formatting, encoder
tie-breaking and TUI layout. Safety took little: the saturating helpers were
in place from the first commit, and the fuzzers found nothing once the
decoders used them. The most expensive surprise was the second compiler:
code accepted by Swift 6.4 did not build with 6.2.1 on Linux. The other was
that SwiftPM's release builds are whole-module, which makes release
iteration slow.

The catch-up to main (zig-fixes, panels, mouse) ran as one agent without
sub-agents, over two context windows. Most of the time again went to dump
parity: building fake daemons with fixed process and sensor answers so 1018
dumps could be compared byte for byte, and matching Zig's stable sorts and
byte-based cuts. The slowest steps were waiting for shared build and test
capacity on both machines.

# vitals: the eleven-implementation shootout

vitals exists in eleven implementations that share one on-disk format, one
wire protocol, one CLI and one TUI: the Zig original (`src/`) and ports to
Rust, C, C++, Odin, Go, Nim, Swift, Objective-C, Python and TypeScript (Bun).
By December 2026 every port had caught up with Zig `main` (the history is in
[parity/REPORT.md](../parity/REPORT.md)), so they can be compared on the
same work. One language will be kept; this document collects the numbers
that decision needs.

The raw numbers behind every table are in [shootout/](shootout/) and the
scripts that produced them in [tools/shootout/](../tools/shootout/).

**Status of this document:** sections 4 to 6 (build, correctness and
safety, developer experience) are complete. Sections 1 to 3 (idle cost,
daemon + TUI cost, latency) and the overall ranking are being measured and
will be added next.

## Machines

| name | hardware | OS | daemon interval |
|---|---|---|---|
| **Mac (M1 Pro)** | Apple M1 Pro, 10 cores (8 performance + 2 efficiency), 32 GB | macOS 27.2 | 2 s |
| **gpu-box** | AMD Ryzen 5 5600X (6 cores, 12 threads), 64 GB, NVIDIA RTX 3090; RAPL helper installed | Arch-based Linux, kernel 7.2 | 1 s |
| **nas** | AMD Ryzen 3 PRO 5350GE APU (4 cores, 8 threads), 32 GB, ZFS | Arch-based Linux, kernel 7.2 | 1 s |

All three are working machines shared with other people's and agents'
jobs, not benchmark rigs. Every timed window records the load average, the
process count and the busiest other processes, and the runtime comparisons
run all eleven implementations side by side so they see the same
conditions. Heavy jobs went through the machines' job coordinator
(`agent-coord`): builds and parity runs with 4 cores and 4 GB reserved,
timed windows with the whole machine reserved.

Each port is installed as `~/.local/bin/vitals-<impl>` with its own daemon
(a LaunchAgent on the Mac, a systemd user unit with `Nice=5` on Linux), its
own data directory and socket, so each TUI and CLI talks to its own daemon.

## 1. Idle daemon cost

To be added.

## 2. Daemon + TUI cost

To be added.

## 3. Latency

To be added.

## 4. Build, size and dependencies

### Build time

Clean release build and an immediate no-op rebuild, each port built from a
fresh copy of the source with **every compiler cache empty**: a new
`CARGO_TARGET_DIR` and build dir, `GOCACHE`, `--nimcache`, SwiftPM
`--scratch-path`, Zig local and global caches, and a fresh `build/` for the
Makefiles. Downloaded crates were reused (fetching is not building). 4 jobs
each, under a 4-core lease; two to three runs per cell, mean with the range
in brackets. Seconds. Script: `tools/shootout/build-times.sh`; data:
[shootout/builds.csv](shootout/builds.csv).

| port | clean, Mac | no-op, Mac | clean, gpu-box | no-op, gpu-box |
|---|---|---|---|---|
| Zig, empty global cache | 79.4 (73.1-84.6) | 0.2 | 136.0 (128.8-150.1) | 0.1 |
| Zig, std already compiled | 20.3 (20.0-20.6) | 0.2 | 25.6 (25.3-25.9) | 0.0 |
| Rust | 19.3 (19.2-19.4) | 0.1 | 28.4 (28.2-28.5) | 0.1 |
| C | 1.7 (1.6-1.7) | 0.1 | 4.1 (3.5-4.7) | 0.0 |
| C++ | 13.2 (13.0-13.5) | 0.1 | 50.8 (44.1-57.6) | 0.1 |
| Odin | 18.8 | 18.3 (17.8-18.8) | 37.0 (36.9-37.2) | 38.5 (38.2-38.9) |
| Go | 5.3 (5.1-5.5) | 0.1 | n/a | n/a |
| Nim | 5.8 (5.5-6.0) | 2.0 | 17.8 (17.4-18.1) | 2.5 (2.4-2.5) |
| Swift | 40.5 (38.5-42.6) | 1.5 (1.4-1.6) | 62.1 (59.9-64.4) | 0.6 (0.5-0.7) |
| Objective-C | 3.6 (3.5-3.7) | 0.1 | 5.0 (4.6-5.3) | 0.0 |
| TypeScript | 0.2 | 0.1 | n/a | n/a |
| Python (`compileall` only) | 0.3 | 0.2 | 0.4 | 0.2 |

Reading:

- **C and Objective-C build in a few seconds; TypeScript and Python have no
  real build.** Go is next (5 s on the Mac, its standard library included).
  Nim is fast because it generates C and compiles that with the system C
  compiler.
- **Zig's clean build is the slowest when its caches are empty** (80 s on
  the Mac, 136 s on gpu-box), because Zig compiles its standard library,
  `compiler_rt` and the build runner from source, which other toolchains
  ship prebuilt. With those already in the global cache (any second Zig
  project on the machine) the project itself takes 20 to 26 s, about the
  same as Rust's fat-LTO release build.
- **Swift and C++ are the slow compiled ports.** SwiftPM release builds are
  whole-module (a one-line edit costs nearly a full rebuild, swift/docs);
  C++23 headers under GCC 16 make gpu-box's C++ build 4 times the Mac's.
- **No-op rebuilds are instant everywhere except Odin**, which has no
  incremental build: every build compiles the whole program again (18 s on
  the Mac, 38 s on gpu-box), all in one LLVM thread.
- Go and TypeScript have no toolchain on gpu-box: their Linux binaries are
  cross-compiled on the Mac (Go with `zig cc` for the cgo part). gpu-box's
  Odin, C, C++ and Swift times are 1.5 to 4 times the Mac's (a 2020 desktop
  CPU with other jobs running against an M1 Pro).

Toolchains: [shootout/toolchains.csv](shootout/toolchains.csv). Zig 0.17.1,
Rust 1.96.1, Apple clang 21 / GCC 16.2.1 (C, C++), Odin dev-2026-12, Go
1.27.3, Nim 2.4.2, Swift 6.4 (Mac) / 6.2.1 (gpu-box), Objective-C with Apple
Foundation / GNUstep Base 1.31.1 on libobjc2 2.2.1 (built from source on
Linux), CPython 3.15.2 (Mac) / 3.14.8 (Linux), Bun 1.3.13.

### Size and what it needs at run time

The installed artifacts as they are on the hosts, in bytes. "Stripped"
strips the Linux binaries that were installed unstripped (Odin, Go, Swift);
the Mac binaries are already stripped. Data:
[shootout/binaries.csv](shootout/binaries.csv).

| port | Mac | gpu-box (installed / stripped) | needs at run time besides libc and the OS frameworks | third-party dependencies |
|---|---|---|---|---|
| Zig | 1.42 MB | 1.78 MB | nothing | 0 |
| Rust | 1.19 MB | 1.60 MB | libgcc_s (Linux) | 1 (`libc` crate) |
| C | 0.43 MB | 0.52 MB | nothing | 0 |
| C++ | 0.95 MB | 1.49 MB | libc++ / libstdc++ | 0 |
| Odin | 1.54 MB | 2.09 / 1.98 MB | nothing | 0 |
| Go | 4.57 MB | 5.41 / 4.97 MB | nothing (cgo for NVML on Linux) | 0 |
| Nim | 0.95 MB | 1.55 MB | nothing | 0 |
| Swift | 1.58 MB | 17.8 / 8.7 MB | the Swift runtime: part of macOS; linked statically on Linux (plus libstdc++) | 0 |
| Objective-C | 0.59 MB | 0.90 MB | Foundation (macOS); on Linux GNUstep Base + libobjc2 (5.5 MB, built from source and shipped next to the binary), which pull in about 30 more shared libraries (curl and its TLS and HTTP stack, gmp, libffi, ...) | 0 (the GNUstep runtime) |
| Python | 2.1 MB of source and bytecode | 2.1 MB | a Python 3.14+ interpreter (86 MB on the Mac, the system one on Linux) | 0 (standard library only) |
| TypeScript | 0.32 MB bundle + 63 MB `bun` | 102 MB (Bun runtime inside) | Bun 1.3 | 0 at run time; 2 for development (`typescript`, `@types/bun`) |

Reading: **C is the smallest by a wide margin** (430 to 520 KB), then
Objective-C and Nim and C++ under 1 MB on the Mac. Zig, Rust, Odin and Swift
(on the Mac) are 1.2 to 1.6 MB. Go is about 3 times that. Swift on Linux
carries its runtime (8.7 MB stripped), Objective-C on Linux needs a
GNUstep build nobody packages, and Python and TypeScript need an
interpreter or runtime of 60 to 100 MB. Every port kept to its language's
standard library: the only third-party package in any runtime is Rust's
`libc` crate (Rust dropped `lzma-rs` in its last round).

### Lines of code

Non-blank, non-comment lines from `tools/shootout/loc.py` (Rust and Zig
inline `test` blocks count as tests). Data:
[shootout/loc.csv](shootout/loc.csv).

| port | source | tests | total |
|---|---|---|---|
| Swift | 15,901 | 1,383 | 17,284 |
| Python | 16,484 | 1,368 | 17,852 |
| Nim | 15,105 | 3,001 | 18,106 |
| TypeScript | 17,115 | 1,543 | 18,658 |
| Zig | 17,333 | 3,549 | 20,882 |
| Odin | 18,171 | 3,145 | 21,316 |
| C++ | 18,765 | 3,436 | 22,201 |
| Rust | 19,538 | 3,785 | 23,323 |
| Objective-C | 20,997 | 4,188 | 25,185 |
| C | 21,269 | 4,003 | 25,272 |
| Go | 23,432 | 3,896 | 27,328 |

Reading: the spread is narrow for this much feature parity, 15,100 to
23,400 lines of source. Nim, Swift, Python and TypeScript are the most
compact; Go, C and Objective-C the longest (Go's explicit error handling,
C's hand-written containers and cleanup, Objective-C's C core plus class
wrappers). Test volume varies more than source volume (1,400 to 4,200
lines) and says more about how each port was tested than about the
language.

## 5. Correctness and safety

PARITY_PLACEHOLDER

### Safety model, sanitizers and fuzzing

What each language checks in the build that is installed, and what each
port ran on top (from the ports' COMPARISON.md files; counts are the largest
recorded run, not a sum):

| port | checks left on in the installed build | sanitizer / checker runs | fuzzing recorded |
|---|---|---|---|
| Zig | ReleaseSafe: bounds, integer overflow, float-to-int range, null and union tags (panic); no use-after-free detection | none beyond safe mode | chunk decoder 200,000 mutations; random column and WAL decodes in unit tests |
| Rust | bounds, overflow (`overflow-checks = true` in release), ownership and `Send`/`Sync` at compile time; 118 `unsafe` blocks, all at the C boundary | clippy | chunk decoder 200,000 mutations; 3,000-file corpus through `fsck` and `export`; random column (20,000) and WAL (200) decodes |
| C | none (overflow is silent; one bounds-checked reader for all decoding) | ASan + UBSan (`-fno-sanitize-recover`) on every unit test and on daemon/TUI runs; `leaks --atExit` 0 | `fuzz-chunks` 250,000, `fuzz-wal` 20,000; libFuzzer (xz 1.8 M runs, table and name mapping 26 M, process/sensor parsers 18 M, key parser 23 M) |
| C++ | none at run time (RAII, `std::expected`/`optional`; overflow silent) | ASan + UBSan on every unit test and daemon/TUI runs; `leaks` 0 | `fuzz-wal` 20,000, `fuzz-parsers` 1,000,000, `fuzz-chunks` 50,000, `fuzz-xz` 2,000,000 |
| Odin | bounds checks only; integers wrap, float-to-int unspecified, errors not forced | none | `fuzz-chunks` 200,000, `fuzz-wal` 20,000 |
| Go | bounds, nil, GC; integer overflow wraps | race detector on every test run, `go vet` | native fuzzing (codec 2.7 M runs in 60 s), xz 20,000 mutations, `fuzz-chunks`/`fuzz-wal` 3,000 each |
| Nim | `-d:release` keeps bounds, overflow, range and nil checks (Defect) | none needed for the checks; `leaks` 0 | `fuzz-chunks` 200,000, `fuzz-wal` 20,000, xz 303,000, parsers and jobs files |
| Swift | bounds, overflow and NaN-to-int traps in release; ARC | `leaks` 0 | `fuzz-chunks` 200,000, `fuzz-wal` 20,000, hostile daemon frames, 40 s of keys and resizes |
| Objective-C | none in the C parts; ARC for objects | ASan + UBSan on every unit test; `leaks` 0 | `fuzz-chunks` 100,000 (release) + 3,000 (ASan), `fuzz-wal` 3,000 |
| Python | memory-safe outside ctypes; exceptions, no integer overflow | `mypy --strict`, `python -X dev -W error` | 5,000 per target: chunks, WALs, query results, TUI frames, jobs JSON, import tables |
| TypeScript | memory-safe; numbers are doubles (i64 via `bigint` where needed) | `tsc` strict with `noUncheckedIndexedAccess` | 20,000-iteration campaign (95 M checks): WAL, chunks, job blocks, frames, xz |

Every port also passed the 440-archive LZMA bit-flip set and the
`compare-import.py` corpora identically to Zig in the zig-fixes3 round
(parity/REPORT.md).

### Zig bugs the ports found

Porting turned out to be an adversarial review of the reference: every
port reread the Zig code with different rules, and most found real bugs.
Counts are what each port's COMPARISON.md lists as new (bugs already listed
by an earlier port are not counted again); all were fixed in Zig or are
recorded in parity/REPORT.md. Data:
[shootout/zig-bugs-found.csv](shootout/zig-bugs-found.csv).

| found by | Zig bugs | the most serious |
|---|---|---|
| Rust (first port) | 17 | WAL replay panic on a CRC-valid record (daemon crash loop); fleet view crashed by a long multi-byte process name from any daemon |
| C | 8 numbered, about 20 more listed | **one `q` frame with i64-extreme times stopped the daemon** (remote, unauthenticated); import memory quadratic in rows (11 GB for a 9,065-row CSV); xz checks not verified; a dozen TUI crashes from hostile daemon frames |
| C++ | 10 | answers of 8 to 16 MiB dropped instead of sent; NaN temperature into a float-to-int cast; fs device lists cut silently |
| Odin | 7 | a corrupt chunk on disk (scale 0) crashes the daemon on a query; `--zoom 5` panic; config floats panic |
| Go | 7 | `.vjs` block start near 2^61 overflows a cast; jobs matched unit names as substrings; LZMA range-coder end check missing (fixed in zig-fixes3) |
| Nim | 3 | NVML left loaded after a failed init (18 MiB on nas); file-mode export allocating about 22 GB |
| Swift | 5 | macOS process scan capped at 8,192 pids; process scans continuing in the classic view |
| Objective-C | 2 | three mounts on one path labelled `data-2-3` |
| Python | 1 (+1 found again) | import panics on rows out of time order |
| TypeScript | 0 new | reproduced the SIGPIPE, idle-client and F-key findings |
| the parity harness | 11 (Z1-Z11) | the TUI killed by SIGPIPE when a daemon closes first; 64 idle clients locking everyone out |

Reading: the ports that read the code most suspiciously found the most.
C, where nothing is checked at run time, had to decide wrap, saturate or
reject at every arithmetic step on untrusted input and found the remote
daemon crash; Rust's explicit byte-versus-text types exposed the fleet
overflow; Odin's lack of overflow checks forced a reread of every
conversion. The later ports (Nim, Swift, Objective-C, Python, TypeScript)
started from those lists and found fewer new ones. Zig's ReleaseSafe checks
turned most of these into clean panics rather than memory corruption, which
is how many were reproduced; they did not prevent them.

## 6. Developer experience

Every implementation was written by Claude agents (model claude-opus-5-5) in
one long Claude Code session: the Zig original from the spec, then each port
from the Zig source, the format and protocol specs and the earlier ports'
notes. No port had a human expert's idioms.

### Effort, from the session logs

`tools/shootout/effort.py` reads every agent log of that session
(`subagents/agent-*.jsonl` and their `.meta.json`), leaving out agents that
did not work on vitals. Each tool call, and the tokens of the message that
made it, is attributed to the port its input mentions most (paths, worktree
names, binary names), or else to the agent's main port; helper agents
started by an agent inherit its phase. Phases: **first version**;
**features** (Zig's process and sensors boxes, mouse and touch, the process
scan work); **catch-up** (a port following those features); **fixes** (the
fix-up rounds after the parity audit, zig-fixes 1-3 and their copies); and
**audit/QA** (the parity harness and its runs). **Active hours** sum the
gaps between an agent's log events, at most 5 minutes per gap, so waits for
builds, leases and pauses do not count; parallel agents add up. In total:
90 agents and 13,865 tool calls; the coordinating main session made 764
more calls (19.75 active hours over a 22.3-hour span), not attributed to a
port. Data: [shootout/effort.csv](shootout/effort.csv).

| port | first version: calls, active h | features + catch-up: calls, active h | fixes: calls, active h | audit/QA: calls, active h | total calls | total active h | output Mtok | processed Mtok | agents |
|---|---|---|---|---|---|---|---|---|---|
| Zig | 659, 3.7 | 992, 5.5 | 579, 1.9 | 124, 0.7 | 2,354 | 11.9 | 3.96 | 758 | 76 |
| Rust | 448, 2.2 | 568, 2.9 | 325, 2.0 | 351, 1.9 | 1,692 | 8.9 | 3.21 | 593 | 35 |
| C | 580, 3.2 | 632, 3.0 | 218, 1.1 | 212, 0.5 | 1,642 | 7.8 | 3.51 | 543 | 51 |
| C++ | 664, 3.9 | 364, 1.5 | 162, 0.8 | 1, 0.0 | 1,191 | 6.2 | 2.07 | 421 | 18 |
| Odin | 433, 1.8 | 291, 1.1 | 387, 1.7 | 141, 0.4 | 1,252 | 5.0 | 2.35 | 475 | 24 |
| Go | 559, 3.2 | 293, 1.1 | 95, 0.6 | 5, 0.0 | 952 | 4.9 | 2.04 | 376 | 8 |
| Nim | 470, 2.6 | 375, 1.8 | 82, 0.4 | 3, 0.0 | 930 | 4.8 | 1.83 | 359 | 12 |
| Swift | 507, 2.4 | 286, 1.4 | 86, 0.5 | 8, 0.1 | 887 | 4.3 | 1.89 | 316 | 14 |
| Objective-C | 649, 3.4 | 225, 0.9 | 86, 0.4 | 1, 0.0 | 961 | 4.8 | 1.60 | 342 | 11 |
| Python | 414, 1.6 | 374, 1.8 | 44, 0.2 | 2, 0.0 | 834 | 3.6 | 1.57 | 296 | 9 |
| TypeScript | 367, 1.9 | 289, 1.8 | 413, 2.1 | 101, 0.4 | 1,170 | 6.2 | 1.95 | 438 | 11 |

Reading: **writing the first version took 1.6 to 3.9 active hours and 370
to 660 tool calls in every language**, including Zig's original. Python,
Odin, TypeScript and Rust were the quickest first versions (1.6 to 2.2 h);
C++, Zig, Objective-C, Go and C the slowest (3.2 to 3.9 h). Following the
later Zig features cost 0.9 to 3 active hours per port. How to read the
rows:

- **Zig's row is inflated** by audit and harness commands that name
  `vitals-zig` as the reference, and its "features" phase is the design and
  first implementation of the process and sensors boxes, mouse and touch
  and the process-scan work that every port then copied.
- **Rust and C were written first**, while Zig was still changing, so their
  catch-up columns are larger, and their audit/QA columns hold much of the
  harness development.
- **TypeScript's fixes** include the daemon memory work (typed arrays per
  series after the hostile-client RSS finding) and Bun-specific fixes.
- Tokens are one model's output tokens and processed (input, including
  cached) tokens, in millions.

The ports' own COMPARISON.md files give the qualitative side, summarised
below. Where the time went was the same in every document: **matching Zig's output
byte for byte** (Zig's `{d}` float formatting, which no other standard
library reproduces; the chunk encoder's tie-breaking; the TUI's layout
rules), not memory safety. Every port had to reimplement Zig's float
formatting (`zfmt` or equivalent).

Per port, the friction and the notable bugs each document reports:

- **Zig** (reference). About 15 std and build-system breaks going to 0.17
  (`std.posix` shrank, `std.Thread.sleep` and `**` removed, readers and
  writers redone; docs/DEV-NOTES.md). Its std xz decoder skipped block
  checks and accepted truncated archives, so vitals reads the xz container
  itself. Cross-compiling with no setup is the standout tool feature.
- **Rust.** Borrow splitting in draw code that writes state (about ten
  reorderings), signal handlers through `AtomicPtr`, `cfg_attr` for per-OS
  dead code. 118 `unsafe` blocks, all at the C boundary. Its own bugs were
  logic bugs (a monotonic-clock origin, `-0.0` from an empty `sum()`, an
  HTTP request split across writes); the type system forced the byte-vs-text
  decision that later exposed Zig's fleet overflow. Dropped its only
  non-libc dependency (lzma-rs) in the last round because it could not
  express the LZMA end check.
- **C.** Integer overflow is silent, so every arithmetic step on untrusted
  input is a deliberate wrap/saturate/reject; UBSan with
  `-fno-sanitize-recover` in every test run is what makes that hold. One
  bounds-checked reader (`rd_t`) for all decoding. gcc 16's extra
  `-Werror` warnings on Linux. Found the most Zig bugs, including the
  critical remote daemon crash and the 11 GB import.
- **C++.** RAII removed the cleanup paths and the macOS leaks;
  `std::expected`/`optional` made failure visible. Overflow is as silent as
  in C. clang and GCC disagree on several constructs, so both compilers are
  part of the build check; ASan caught a `string_view` into a temporary.
  Slowest C-family build (a header edit rebuilds everything).
- **Odin.** The easiest port of a C-style program (slices, `defer`,
  multiple returns, direct C calls), bounds checks on in release, zeroed
  memory. But integers wrap silently, float-to-int has no defined result,
  errors are not forced to be handled, one flat package namespace (two
  forks' `info_get` clashed at merge), no struct field defaults. Pre-1.0
  with monthly releases; the core library had no breaks during the port.
- **Go.** Goroutines, `net` with timeouts and the race detector made
  concurrency and name lookups easy; `go vet`, fuzzing and the race detector
  need no setup; fastest clean build. cgo is needed on macOS and for NVML,
  which makes cross-compiling a C-toolchain problem (`zig cc`). A SIGSEGV sent
  with `kill` on macOS cannot be handled, so the TUI cannot restore the
  terminal there. No xz in std (own 750-line decoder). Largest source and
  binary.
- **Nim.** `-d:release` keeps bounds, overflow and range checks; `importc`
  makes C bindings quick; fast builds. Friction: no signed wrapping
  operators, style-insensitive identifiers that clash with the standard
  library (`getenv`/`getEnv`, `Key`), and a `defer` that ran on the success
  path and unloaded NVML (a segfault). Survived every hostile-daemon case
  in the first audit.
- **Swift.** Bounds, overflow and NaN-conversion traps stay on in release;
  CF objects are memory-managed. Friction: avoiding Foundation (to keep the
  Linux binary at 8.5 MB rather than 56 MB) meant rewriting basics; explicit
  integer conversions everywhere; Glibc, Musl and Darwin import C
  differently; Swift 6.4 code that 6.2.1 on Linux rejected; whole-module
  release builds (a one-line edit costs a full rebuild). Arch is not an
  official platform (Ubuntu tarball plus symlinked sonames).
- **Objective-C.** ARC and Foundation make IOKit/CF natural on macOS and
  remove C's frees, but hot paths stay plain C (largely transliterated from
  the C port), `NSString` cannot hold invalid UTF-8, overflow is silent, and
  Linux needs GNUstep Base and libobjc2 built from source (four attempts,
  three compiler/header workarounds). A link error from GNUstep's ivar
  symbols cost time in the catch-up.
- **Python.** No build, standard library only, `mypy --strict` clean,
  tracebacks pointed at each mismatch. Friction: `select.select` fails for
  fds above 1024 (the process scan keeps thousands open), no `f32`, NaN and
  integer semantics differ from Zig's, ctypes is unchecked. Its worst bug
  (a variable renamed for mypy that left a stale binding) crash-looped the
  daemon on the NVIDIA host until the deployment check; a compiled language
  would have rejected it.
- **TypeScript (Bun).** `bun:ffi` reaches IOKit, IOReport, the SMC and NVML
  without a C compiler; `tsc` checks the program in 0.25 s and bundling is
  instant. Friction: every i64 is a `number`/`bigint` decision (its fuzzer
  found a WAL whose start lost precision as a double and hung recovery);
  Bun ignores the listen backlog and queues writes without reporting what
  reached the kernel; JSC starts a GC marker thread per core (tripled idle
  CPU until the launcher set one); compiled executables are killed by code
  signing on this macOS, so the Mac runs a bundle with a pinned `bun`.

## Caveats

- The machines are shared and were not idle: build times carry the load of
  other jobs (recorded in the agent-coord history), so differences under
  about 20% between ports in the build table are not meaningful.
- The ports were written by Claude agents in a few hours each. The effort
  figures come from the session logs with a heuristic attribution of each
  tool call to a port (section 6); the bug and friction figures come from
  each port's own notes. Treat both as indicative.
- Every port deliberately reproduces Zig's output byte for byte, including
  Zig's quirks; idiomatic code in each language would be shorter in places
  and differ in output.

## Reproducing

```sh
python3 tools/shootout/loc.py                              # lines of code
agent-coord run --cores 4 --mem 4G --label vitals-shootout-build -- \
  tools/shootout/build-times.sh "$PWD" builds.csv           # build times
python3 tools/shootout/build-table.py docs/shootout/builds.csv builds.csv
agent-coord run --cores 4 --mem 4G --label vitals-shootout-parity -- \
  parity/run.sh vitals-zig vitals-rs vitals-c vitals-cpp vitals-odin \
  vitals-go vitals-nim vitals-swift vitals-objc vitals-py vitals-ts
```

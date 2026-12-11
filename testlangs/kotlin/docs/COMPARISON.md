# vitals-kt and vitals-ktjvm compared with vitals (Zig)

vitals-kt (Kotlin/Native) and vitals-ktjvm (Kotlin/JVM) are one full port of
the Zig reference in `testlangs/zig/src` (24,892 lines) to Kotlin 2.5.0,
built from a single Kotlin Multiplatform project: the storage format, WAL,
wire protocol, CLI, config, daemon and collectors (macOS and Linux),
`summary`/`jobs`/`export`/`status`/`fsck`/`import-host-telemetry` (with its
own xz/LZMA2 decoder), and the TUI (btop and classic styles, fleet, process
and sensors boxes, mouse, history zoom, jobs view). It is 22,152 lines of
Kotlin and 307 lines of C header in `src/`, plus 3,759 lines of tests, with
no dependency outside the Kotlin stdlib: `platform.posix` and cinterop on
native, `java.base` and the FFM API on the JVM.

## How much is shared

| source set | what | files | lines |
|---|---|---|---|
| `src/common` (commonMain) | everything that is not an OS call: format, codec, store, db, WAL, protocol, daemon, reports, import + xz, config, Zig float formatting, JSON, the Linux collector (/proc, /sys, hwmon, RAPL helper, NVML logic), the macOS collector's logic (which keys, how values combine, names), procs, jobs, fs, sensors, plug, the whole TUI | 48 | 19,532 |
| `src/native` (nativeMain, both native targets) | `Os`, `Net`, `Tty`, NVML `dlopen` on `platform.posix` | 5 | 680 |
| `src/macos` (macosArm64) | `Darwin` (libproc, sysctl, getfsstat, mach) and `MacApi` (CF, IOKit, IOReport, SMC, IOHID, notify) through cinterop | 3 | 372 |
| `src/linux` (linuxX64) | stubs for the macOS-only APIs | 3 | 96 |
| `src/cinterop` | `vsys.h` (signal handlers, terminal restore, `posix_spawn`, struct shims) + .def files | 3 | 313 |
| `src/jvm` (jvmMain) | `Os`, `Net`, `Tty`, `Darwin`, `MacApi`, NVML through java.nio and FFM | 8 | 1,472 |

So 88% of the Kotlin is common, and each program is 93% common code plus
a thin platform layer: vitals-kt adds 1,148 Kotlin lines (both native
targets) and the 307-line C header, vitals-ktjvm adds 1,472 Kotlin lines. The tests are all
common (`tests/`, run on the JVM and on each native target).

What kept code out of commonMain:

- **OS calls themselves.** Files, sockets, poll, clocks, `localtime_r`,
  `flock`, `statvfs`, `posix_spawn`, termios, `ioctl`: cinterop types
  (`CPointer`, `memScoped`, `alloc<timespec>()`) on native, `MethodHandle`s
  and `MemorySegment`s on the JVM. They sit behind `expect object Os`,
  `Net`, `Tty` with byte-array/`Long` signatures.
- **The macOS frameworks.** CoreFoundation, IOKit, IOReport, SMC and IOHID
  calls are behind `expect object MacApi` (handles are plain `Long`/`Int`,
  Create/Copy owned, Get borrowed, as in darwin.zig), and libproc/sysctl/
  getfsstat behind `expect object Darwin`, which returns raw struct bytes
  that common code decodes (one layout, LP64 little-endian). All ownership
  logic (every CFRelease) is in common code, once.
- **Signals.** Kotlin/Native code must not run in a signal handler, so the
  TUI's handlers (SIGWINCH, SIGTSTP/SIGCONT, SIGTERM/INT/HUP/QUIT, fatal
  signals restoring the terminal) and the daemon's stop flag are C in
  `vsys.h`; the JVM has no signal API in `java.base` (below).
- **Gaps in Kotlin/Native's `platform.posix`.** The commonized posix klib
  has no `statvfs`, `getifaddrs`, `getrusage`/`rlimit` on linuxX64, and
  `flock()` clashes with `struct flock`; these became small C helpers in
  `vsys.h` rather than per-target Kotlin.
- **Threads and locks.** `startThread`/`VLock` (`Worker` and a pthread
  mutex on native, a platform thread and `ReentrantLock` on the JVM), used
  by the fleet view's name lookups.

Nothing user-visible differs between the two builds except as listed under
"Kotlin/JVM friction".

## Parity harness

`parity/run.sh` (full, not `--quick`; `hostile-auth` skipped, as no port and
not this Zig build implement auth: Zig itself "differs 18/22" there) under
`agent-coord run --cores 4 --mem 5G --label vitals-shootout-parity`, with
Zig, vitals-kt and vitals-ktjvm in one run. `--data` is a fixture made by
the Zig binary (`import-host-telemetry` of a synthetic host-telemetry tree:
93 raw hours of 1 s rows plus 1m and 15m rollups), not a real data dir.
Reference: `zig build -Drelease` of `testlangs/zig` with Zig 0.17.1.

| group | Mac (M1 Pro, macOS), kt / ktjvm | gpu-box (Linux x86_64, RTX 3090), kt / ktjvm |
|---|---|---|
| cli (26 cases) | identical / identical | identical / identical on reruns (see below) |
| flags (29), flags-notty, daemon-interval0 | identical | identical |
| dump-fake btop / classic / jobs / fleet | identical | identical |
| dump-real-history | identical | identical |
| daemon start / info keys / series / live | ok / identical / identical / ok | ok / identical / identical / ok |
| dump-real-daemon (each TUI against each daemon) | differs 1–3 of 12, live data only | differs 1–7 of 12, live data only |
| hostile-daemon (125 cases) | ok | ok |
| hostile-client (41 cases), answers | ok, identical | ok, identical |
| stall-recover | ok | ok |
| nodaemon-dump, nodaemon-pty | identical, ok | identical, ok |
| keys (3) | ok | ok |

The `dump-real-daemon` differences are two TUIs drawing a live machine a
moment apart, the same kinds the other ports list: the "3 of 12 ≥90%"
hot-core note, process rows (the TUI processes themselves and their
arguments; the harness renames only the binary of the TUI under test, so
`vitals-zig daemon` in one dump is `vitals daemon` in the other). The
`--quick` runs of the same group, and every check against the fake
daemons, were identical.

On gpu-box the full run's `cli` group differed in `summary-1d-json` (both
builds: `start`/`end` one or two seconds later, the brief's known
timing case) and, for vitals-ktjvm, in `summary-1d` (`mem.used` average
11555.8 against 11555.7): `--since 1d` is relative to the clock, and the
JVM starts 0.1–0.2 s later, so its window can begin a second later and
take in one sample less. Two reruns of `--only cli` on gpu-box: identical
in all 26 cases, then identical except `summary-1d-json` for vitals-ktjvm.

## Unit tests and fuzzing

- **Unit tests:** `./gradlew jvmTest macosArm64Test` (Mac) and
  `./gradlew jvmTest linuxX64Test` (gpu-box): 172 tests per target, all
  passing, on all four (JVM and native, both hosts). They port the Zig
  `test` blocks of every module (codec, store, db, WAL recovery, import and
  xz, report, procs, sensors, parse, jobs, fs, term, graph, btop, btheme,
  panels, fleet, jobsview, the TUI and tui_hostile_test.zig with its
  2,500-iteration fuzz), plus `FoundationTest`: 400 doubles formatted by
  Zig 0.17.1 at `{d}` and `{d:.0}`–`{d:.3}` (`tests/data/zigfmt-cases.txt`,
  made by `tests/data/zigfmt-gen.zig`), Zig's `parseInt`/`parseFloat` edge
  cases, saturating arithmetic, the config parser, the result frame
  codec, `checkQuery` limits, JSON.
- **fuzz-chunks** (`--from` the Zig-made data, mutated chunks decoded and
  queried): native 200,000 mutations, seed 3: 30,665 decoded, 169,335
  rejected, 0 crashes, about 3 minutes; the C port with the same seed
  gives exactly the same counts (also checked at 20,000, seed 2). JVM:
  33,000 mutations, 0 crashes.
- **fuzz-wal** (WAL files cut and corrupted, then replayed): native on
  gpu-box, 20,000 replays, seed 7: 20,000 recovered, 0 crashes, 11 min 19 s.
  On the Mac each replay waits on `F_FULLFSYNC` (0.25–0.4 s; the C port is
  as slow), so the Mac runs were 2,000 replays (native) and 3,000 (JVM):
  all recovered, 0 crashes.
- **WAL handoff** (`testlangs/c/tests/handoff.sh`): Zig → vitals-kt → Zig →
  vitals-kt on one data dir, 20 s each: exports identical, no gaps; Zig →
  vitals-ktjvm: identical, no gaps.
- **Leaks**: `leaks --atExit` on the native macOS collector, 100 samples
  with `info` and `sensorList` each time: 0 leaks.

## Safety

- **Memory safety** is Kotlin's on both targets: array accesses are
  bounds-checked (`IndexOutOfBoundsException`), there is no pointer
  arithmetic in common code. The unsafe parts are the platform layers:
  cinterop pointers on native (`reinterpret`, `readBytes` of C buffers)
  and `MemorySegment.reinterpret` on the JVM for pointers C hands back
  (CF strings, IOReport dictionaries, `getpwuid`), where the length is our
  claim. Both are confined to `src/native`, `src/macos` and `src/jvm`.
- **Integer overflow wraps** silently in Kotlin, as in Java. Zig's checked
  arithmetic in ReleaseSafe panics; the port ports Zig's explicit guards
  (Zig's code is already hardened against hostile input) and spells out
  the saturating and wrapping operators (`satAdd`, `satSub`, `satMul`,
  `usatSub`). u64 values are `Long` bit patterns compared with
  `ucmp`/`ult`; Zig's i128 bucket sums use `satAdd` where the Zig result
  saturates on encoding anyway. `@round` is `zround` (half away from zero;
  Kotlin's `round()` is half-even). Float-to-int conversions of untrusted
  values go through `satI64`/`clampUsize`.
- **Errors.** Zig error unions became a `VErr(name)` exception carrying the
  Zig error name, because the names are printed (`vitals: …: BadRange`,
  `E` frames). Optionals became nullable types; f32 samples use NaN for
  "missing" where Zig has `?f32` in hot arrays.
- **Resource lifetime.** CF/IOKit objects are released by hand following
  darwin.zig's create/copy/get rules, in common code. `leaks --atExit` on
  the native collector after 100 samples (with `info` and `sensorList`
  every sample): 0 leaks. On the JVM, `leaks` reports only HotSpot's own
  allocations, no CF/IOKit/IOReport objects.
- **Hostile input.** The daemon's frame parser, the TUI's daemon-frame
  decoding, key/mouse parsing and the config parser are ports of Zig's
  hardened code; parity's 125 hostile-daemon and 41 hostile-client cases
  pass on both builds, and so do tui_hostile_test.zig's cases and its
  2,500-iteration fuzz (`tests/TuiHostileTest.kt`).

## Zig bugs found

None that change behaviour with Zig's current inputs. One latent bug,
kept as Zig has it:

- `collect_macos.zig:975` (`readFans`) reads `F{k}Ac` where `k` is the
  fan's position among the fans found at start-up, not its SMC index. If
  a fan key were skipped (an unreadable `F0Mx`), a later fan would read the
  wrong key.

Nit: procs.zig's header comment omits the `-n` that the nettop command line
passes. The two Zig bugs earlier ports found in `collect_macos.zig` (the
8192-pid cap and the IOReport `subscribed` dictionary leak) are fixed in
this Zig source and the port follows the fixed code.

Kotlin bugs the checks caught: the classic cost line printed the currency
before the watts ("at $39W"); `Math.floorDiv` (JVM-only) in common code
broke the native build; `java.nio` refuses `APPEND` with
`TRUNCATE_EXISTING` (`O_APPEND|O_TRUNC` is fine in C), which broke the WAL
reset on the JVM only; `System.nanoTime()` on macOS is
`mach_absolute_time` (stops during sleep) where Zig's `monoNs` is
`CLOCK_MONOTONIC`, now read through FFM; `parseInt` edge cases (a
trailing `_`, `-0` for unsigned).

## Kotlin friction

- **Bytes are not strings.** As in every port on a managed runtime, Zig's
  `[]const u8` (series names, paths, config values, terminal output)
  became Kotlin `String`s with one char per byte (Latin-1): `bs()` in,
  `toBytes()` out, `u8("…")` for UTF-8 literals (box drawing, `≥`, `°`).
  Lengths and slices are then byte operations as in Zig; any API that
  decodes, case-folds or measures code points is off limits.
- **No unsigned arithmetic worth using.** Kotlin has `ULong`/`UInt`, but
  they are inline classes that don't mix with `Long` arrays and indexes;
  the port keeps u64 as `Long` bit patterns with helpers, and uses `ULong`
  only inside Ryu and the codec's 64-bit multiplies.
- **Zig's `{d}` float formatting** has no Kotlin equivalent (Kotlin's
  `toString` is shortest-round-trip Java style, `String.format` doesn't
  exist in common code): `ZigFmt.kt` ports Ryu plus Zig's layout and is
  checked against 400 Zig-generated values at 5 precisions.
- **Kotlin/Native and cinterop.** Each target gets its own `platform.posix`
  klib, and their commonization (`nativeMain`) drops whatever differs
  between macOS and Linux: `statvfs`, `ifaddrs`, `rusage`, `rlimit` are
  absent there, struct field names differ (`st_mtimespec`/`st_mtim`),
  `ByteVar` is ambiguous between packages. Small C helpers were simpler
  than per-target Kotlin. libproc and `getfsstat` live in `platform.osx`,
  CF in `platform.CoreFoundation`; private symbols (IOReport, IOHID) are
  `dlsym` pointers called through `CPointer<CFunction<…>>`, which works
  but is noisy.
- **No `fork`.** The Kotlin/Native runtime has threads (GC), so child
  processes (nettop, the RAPL helper) use `posix_spawn` through a C helper.
- **A Kotlin/Native process pays more for some syscalls.** The macOS
  collector's `NET_RT_IFLIST2` sysctl costs about 210 µs inside the
  Kotlin/Native process and about 65 µs in a standalone C program; the same
  C code called from the Kotlin/Native process costs the same 210 µs, and a
  C program forced onto background QoS shows the same 2.4× slowdown. Linked
  libraries, extra threads and the minimum OS version were ruled out; the
  cause was not found, but it is not the Kotlin code.

## Kotlin/JVM friction

- **FFM from Kotlin.** `invokeExact` is signature-polymorphic; Kotlin
  compiles it correctly only with an `as` cast at the call site (`h.invokeExact(a, b) as Int`), and void functions need `invoke`. Every C
  struct (termios, tm, rusage, statvfs, kinfo_proc, SMC key data,
  if_msghdr2) is hand-written offsets per OS, since the jar is the same
  on macOS and Linux.
- **System frameworks are not files.** `SymbolLookup.libraryLookup(Path,
  …)` fails for every macOS system framework, because their binaries exist
  only in the dyld shared cache; the `String` overload (a plain `dlopen`)
  works. Until this was found the JVM build silently had no IOKit at all.
- **No signals in `java.base`.** The brief allowed only `java.base` and
  FFM, so no `sun.misc.Signal`: SIGTERM/SIGINT end the JVM through a
  shutdown hook (the daemon syncs and closes the db, the TUI restores the
  terminal), but the exit status is 143/130 where Zig exits 0; SIGWINCH is
  replaced by a thread that polls the terminal size every 100 ms; ^Z stops
  the JVM without giving the terminal back, and after `fg` the same thread
  notices the shell's cooked mode, takes raw mode back and repaints;
  SIGQUIT prints a JVM thread dump; a crash in native code leaves an
  hs_err file and no terminal restore.
- **No poll() on file descriptors.** NIO selects only on its own channels:
  sockets are NIO channels polled through a per-thread `Selector`, stdin is
  read on a thread into a `Pipe`, as in the Java port.
- **The JVM talks.** `JAVA_TOOL_OPTIONS` (set by `agent-coord run`) makes
  the JVM print "Picked up …" on stderr; the launcher unsets it and its
  siblings, and turns off AOT/CDS log lines.

## What Kotlin made easier

- **One codebase, two runtimes.** expect/actual kept the platform layer at
  about 1,500 lines a side, and every fix in common code (the bulk of the
  parity work) fixed both binaries at once. The unit tests run unchanged on
  the JVM (fast to iterate) and on native.
- Value classes for the TUI's cells (`Ink`, `Style`) give packed `Int`/
  `Long` arrays without allocation; `when`, data classes, extension
  functions and default arguments made the ports of Zig's switch-heavy
  code (the TUI, config, codec) shorter than the Zig.
- Sealed classes for JSON values, `LinkedHashMap` for ordered output,
  stable `sortWith`, `StringBuilder`: the jobs report and the JSON outputs
  were mechanical.
- The daemon's server code (client cap, idle eviction, output
  back-pressure) mapped one to one onto the `Net` interface.

## Runtime knobs

**Kotlin/Native: no GC knobs.** Release builds (`linkRelease…`, the
compiler's `-opt`) with the default memory manager (parallel mark,
concurrent sweep). The candidate for a daemon was the single-threaded
stop-the-world collector (`kotlin.native.binary.gc=stms`,
`gcMarkSingleThreaded=true`); it made no measurable difference, so the
default stays. The daemon reuses its buffers and arrays across ticks, so
there is little garbage to collect either way.

**Kotlin/JVM: the Java port's flags.** `bin/vitals-ktjvm` uses the same
flags as `testlangs/java` so the two compare directly:

- `-XX:+UseSerialGC`: no GC threads; the live heap is a few MB.
- `-Xmx256m -XX:MaxMetaspaceSize=64m -XX:ReservedCodeCacheSize=16m`: caps.
- `-XX:TieredStopAtLevel=1 -XX:CICompilerCount=1`: C1 only, one compiler
  thread, for the daemon and the TUI only. The one-shot CLI commands
  (export, summary, jobs, import-host-telemetry, fsck, status, show, tail)
  run with the default tiered compilation (C1+C2): they are throughput work
  and exit, so C2's threads and memory do not stay around.
- `-Xss512k`, `-XX:-UsePerfData` (no hsperfdata file).
- `-XX:AOTCache=…/vitals-ktjvm.aot` (JEP 483/515), made by
  `./gradlew ktjvmAot` from a no-daemon `--dump 120x40` training run with
  the same flags.

Idle daemon, 60 s warm-up then a 5-minute window, all variants side by
side on the same host (RSS at 60 s and 360 s; CPU = user + sys over the
window):

| Mac (M1 Pro, 2 s interval, 66 series) | RSS at 60 s / 360 s | CPU in 300 s |
|---|---|---|
| Zig | 10.9 / 14.8 MiB | 0.49 s |
| vitals-kt, default GC | 14.0 / 11.6 MiB | 0.75 s |
| vitals-kt, `gc=stms` + single-threaded mark | 14.0 / 11.6 MiB | 0.75 s |
| vitals-ktjvm, default JVM flags | 90.1 / 94.3 MiB | 1.58 s |
| vitals-ktjvm, chosen flags + AOT cache (the launcher) | 59.1 / 61.8 MiB | 1.07 s |

| gpu-box (Linux x86_64, 12 cores, 1 s interval, 73 series) | RSS at 60 s / 360 s | CPU in 300 s |
|---|---|---|
| Zig | 14.3 / 14.3 MiB | 0.36 s |
| vitals-kt, default GC | 22.0 / 22.0 MiB | 0.42 s |
| vitals-kt, `gc=stms` + single-threaded mark | 21.9 / 21.9 MiB | 0.42 s |
| vitals-ktjvm, default JVM flags (G1, C2, heap from RAM) | 110 / 174 MiB | 1.58 s |
| vitals-ktjvm, chosen flags + AOT cache (the launcher) | 66 / 72 MiB | 0.66 s |

The JVM numbers are close to the Java port's (Mac 48–60 MiB / 0.9 s,
gpu-box 65 MiB / 0.65 s with the same flags); the Kotlin stdlib adds a
little class data. vitals-kt's larger RSS on Linux (22 MiB against
Zig's 14) is the Kotlin/Native runtime's heap and allocator arenas; its
CPU is within 20% of Zig's there.

Start-up. `--version` (Mac: hyperfine, 20 runs; gpu-box: mean of 20);
first full frame of the TUI in a 120x40 pty against a Zig daemon (median
of 5); `--dump 100x30` against a Zig daemon (wall time is mostly the 2.5 s
Zig waits for frames; user CPU and max RSS are the cost):

| | Zig | vitals-kt | ktjvm, default flags | ktjvm, chosen flags | ktjvm, chosen + AOT (launcher) |
|---|---|---|---|---|---|
| `--version`, Mac | 7.2 ms | 8.7 ms | 161 ms | 140 ms | 99 ms |
| `--version`, gpu-box | 0.7 ms | 1.4 ms | 134 ms | 118 ms | 75 ms |
| first frame, Mac | 11 ms | 18 ms | 268 ms | 238 ms | 160 ms |
| first frame, gpu-box | 6 ms | 13 ms | 244 ms | 209 ms | 141 ms |
| `--dump 100x30`, Mac: user CPU, max RSS | 0.00 s, 8.6 MiB | 0.01 s, 14.4 MiB | 0.49 s, 78.8 MiB | 0.28 s, 60.8 MiB | 0.21 s, 58.7 MiB |

Collector and process-scan cost (thread CPU, `bench-sample`/`bench-procs`
and the helpers' measurements; gpu-box was busy):

| | Zig | vitals-kt | vitals-ktjvm (warm) |
|---|---|---|---|
| macOS collector, per sample | ~600 µs | ~950 µs | ~1.7 ms |
| Linux collector, per sample (40 samples) | 430–500 µs | 550–730 µs | 1.0–1.4 ms in-thread |
| macOS process scan / 70-row answer | 3.1 / 0.9 ms | 3.4 / 1.4 ms | 3.9 / 2.9 ms |
| Linux process scan / answer | 3.4–4.3 / 1.0 ms | 5.4–6.1 / 2.1 ms | 6–7.5 / 4–5 ms |

The macOS native gap is almost all the `NET_RT_IFLIST2` sysctl (above);
the Linux scan gap is a String and about 22 substrings per process in
`parseStat` (parsing the bytes in place would close it).

Sizes: vitals-kt 2.7 MB (macOS arm64), 3.4 MB (Linux x86_64), self-contained;
vitals-ktjvm: jar 2.9 MB (Kotlin stdlib bundled) + AOT cache 21 MB + a JDK
27; Zig 1.5 MB.

## Build times

From clean, Gradle daemon warm (first use also downloads Gradle, the
Kotlin compiler and about 1.7 GB of Kotlin/Native toolchain into
`~/.konan`):

| | Mac (M1 Pro, shared, load 20–40) | gpu-box (12 cores) |
|---|---|---|
| `linkReleaseExecutable…` (native release, 22k lines) | 82 s | 33 s |
| `ktjvmJar` | 9 s | 7 s |
| `ktjvmAot` (training run) | 3 s | 4 s |
| `linkDebugExecutableMacosArm64` | 12 s | - |
| `jvmTest` + native tests | 40 s | 24 s |

Zig reference `zig build -Drelease`: 24 s on the Mac (Java port's
measurement).

## Where the time went

About four hours of wall time, most of it with four helper agents in
parallel, each in its own copy of the tree against a shared foundation and
fixed contracts: storage + db + reports + import + daemon + CLI (about 2.2
hours), the Linux collectors and jobs (1.4 hours), the Darwin/macOS layer,
the macOS collector and procs (1.6 hours), the TUI (2.6 hours, itself
split into three). The foundation (byte strings, `Os`/`Net`/`Tty` on both
runtimes, Zig float formatting, codec, protocol, config) and the
integration, parity runs and measurements were done in the main thread.

Where the effort went:

- **The TUI** (the largest module, about 7,000 lines of Kotlin): every Zig
  fixed-size buffer whose overflow falls back to "" or "?" had to be found
  and reproduced (`fit()`), NaN-as-null for f32 samples, `{d:3.0}`
  padding, and terminal handling on the JVM without signals.
- **The xz/LZMA2 decoder** and matching Zig's number formatting and
  buffer limits byte for byte in the reports (`humanBytes` printing "?" in
  narrow fields, `parseInt` edge cases, 128-bit bucket sums).
- **macOS on two runtimes**: getting cinterop's packages and types right,
  then the same CF/IOKit/IOReport/SMC calls again through FFM (the
  dyld-shared-cache trap cost the most time), and a JVM process-list
  answer that allocated a 256 KiB native buffer per row (12 ms, now
  2.9 ms).
- **Kotlin/Native's posix gaps** (the C helpers in `vsys.h`) and the
  `NET_RT_IFLIST2` cost difference (not resolved).
- **Waiting**: the shared Mac ran at load 20–40 during most of the work,
  so Gradle builds took minutes, and the WAL fuzz waits on `F_FULLFSYNC`.

Parity needed little fixing after the parts were merged: two source-set
clashes (a private `typealias P` in a macOS file against the TUI's class
`P`, the decoding helpers both T and M had written), the JVM's
`O_APPEND|O_TRUNC`, `System.nanoTime()` on macOS, and the AOT cache's
training run, which at first trained on an error path.

**Import speed.** `import-host-telemetry` of the synthetic tree (10 MB of
xz and CSV, 341,613 rows) on the Mac, release builds: Zig 0.74 s (86 MiB
max RSS), vitals-kt 1.37 s (156 MiB), vitals-ktjvm 2.03 s (316 MiB). An
earlier 12.5 s against 2.9 s was a debug build on a loaded machine. A
`sample` profile of vitals-kt puts about 30% of the time in the LZMA
decoder (`Xz.text`), 20% in `Codec.encodeColumn`, 14% in
`_tlv_get_addr` (Kotlin/Native's thread-local runtime state, touched on
allocation and global access), and the rest in CSV splitting and
substrings; the CSV parser allocates a String per field where Zig slices.

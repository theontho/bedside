# vitals-java compared with vitals (Zig)

vitals-java is a full port of the Zig reference in `testlangs/zig/src`
(24,879 lines) to Java 27: the storage format, WAL, wire protocol, CLI,
config, daemon and collectors (macOS and Linux), `summary`/`jobs`/`export`/
`status`/`fsck`/`import-host-telemetry`, and the TUI (btop and classic
styles, fleet, process and sensors boxes, mouse, history zoom, jobs view).
It is 24,105 lines of Java in `src/` and 4,044 lines of tests, with no
dependency outside the JDK: `java.base`, `jdk.unsupported` (signals) and the
FFM API for every native call. No JNI, no C, no build tool (`build.sh` runs
javac and jar).

## Parity harness

`parity/run.sh` (full, not `--quick`; `hostile-auth` skipped, as no port and
not this Zig build implement auth) under
`agent-coord run --cores 4 --mem 4G --label vitals-shootout-parity`.
Neither host has a real `~/.local/state/vitals`, so `--data` is a fixture:
6 hours of 1 s rows imported by the Zig binary (`import-host-telemetry`,
raw + 1m + 15m chunks). Reference: `zig build -Drelease` of
`testlangs/zig` with Zig 0.17.1.

| group | Mac (M1 Pro, macOS) | gpu-box (Linux x86_64, RTX GPU) |
|---|---|---|
| cli (26 cases) | identical | identical |
| flags (29), flags-notty, daemon-interval0 | identical | identical |
| dump-fake btop / classic / jobs / fleet | identical | identical |
| dump-real-history | identical | identical |
| daemon start / info keys / series / live | ok / identical / identical / ok | ok / identical / identical / ok |
| dump-real-daemon (Zig TUI vs Java TUI, each daemon) | differs 1–3 of 12, live data only | differs 1–2 of 12, live data only |
| hostile-daemon (125 cases) | ok | ok |
| hostile-client (41 cases), answers | ok, identical | ok, identical |
| stall-recover | ok | ok |
| nodaemon-dump, nodaemon-pty | identical, ok | identical, ok |
| keys (3) | ok | ok |

The `dump-real-daemon` differences are between two TUIs drawing a live
machine a moment apart: the "3 of 12 ≥90%" hot-core note, the PSI line
on Linux, a process's arguments, the GPU "power cap" flag (gpu-box's card sat
at its 350 W cap and the throttle bit flickered). One is a harness artefact:
the Zig daemon's process row says `vitals-zig daemon`, and the harness
replaces only the binary name of the TUI being tested. The same checks
against the Zig daemon in a `--quick` run, and every check against the fake
daemons, are identical.

The first full run differed in every cli and flags case: `agent-coord run`
sets `JAVA_TOOL_OPTIONS=-XX:MaxRAM=...` and the JVM announces it on stderr
("Picked up JAVA_TOOL_OPTIONS ...", plus "Ignoring option MaxRAM; support was
removed in 27.0"). The launcher now unsets `JAVA_TOOL_OPTIONS`,
`JDK_JAVA_OPTIONS` and `_JAVA_OPTIONS`; the rerun of cli, flags and daemon on
both hosts was identical. One `--quick` run showed `summary-1d-json` with an
`end` one second later than Zig's: the JVM starts 0.1 s later, so the two
runs can fall into different seconds; two reruns were identical.

The GraalVM native image (not the default) passed `--quick` with every
check identical or ok on both hosts, including the real-daemon dumps.

## Unit tests and fuzzing

- `./build.sh test`: 147 tests, 0 failed, about 116,600 checks, on the Mac
  and on gpu-box. They port every Zig `test` block of the modules (codec,
  store, db, proto, sys, config, series, energy, import with its xz tests,
  report, procs, parse, fs, sensors, jobs, collectors, term, graph, btop,
  panels, tui, fleet, jobs view, hostile frames) and add a golden-file test of
  Zig's `{d}`/`{d:.0..6}` formatting: about 1,650 doubles and 1,220 f32s
  printed by Zig 0.17.1 (`tests/vitals/zigfmt-gold.txt`). A port of Zig's
  default PRNG (`ZigRandom.java`) makes the randomised tests feed the same
  inputs as Zig's.
- `vitals-java fuzz-chunks --from FIXTURE -n 200000`: 200,000 mutated,
  CRC-fixed chunks: Mac 28,543 decoded, 171,457 rejected, 0 crashes (327 s);
  gpu-box 27,396 decoded, 172,604 rejected, 0 crashes.
- `vitals-java fuzz-wal -n 20000`: 20,000 mutated WALs (including
  overflowing deltas and torn tails), all recovered, 0 crashes, on both hosts
  (698 s on the Mac, mostly fsync).

A crash here is any exception other than the decoder's own error: the
program turns every uncaught throwable into Zig's panic (message on stderr,
terminal restored, exit 134), so the harness counts them.

## Safety: what the JVM gives and what it doesn't

- Memory safety is the JVM's: every array access is bounds-checked, and an
  out-of-range index is an exception, which the port turns into a panic
  (exit 134) as Zig's ReleaseSafe would. FFM memory segments are
  bounds-checked too; the unsafe part is `MemorySegment.reinterpret` on
  pointers that C hands back (CF strings, IOReport dictionaries, `ifaddrs`,
  `dirent`), where the length is our claim.
- Integer overflow wraps silently in Java. Where Zig's ReleaseSafe panics on
  overflow and the port can meet it, the port uses `Math.addExact`/
  `multiplyExact`/`subtractExact`; where Zig uses saturating or wrapping
  operators the port spells them out (`Sys.satAdd`, `satMul`, ...). u64 is a
  `long` with `Long.compareUnsigned`/`divideUnsigned`/`remainderUnsigned`
  and `Math.unsignedMultiplyHigh`; i128 sums go through `BigInteger` only
  when a 64-bit sum would overflow.
- Null is the hazard Zig does not have. Zig's optionals became `null`
  (boxed `Double`, `Long`) or a NaN/`MISSING` sentinel. One slipped through:
  the TUI unboxed a missing `p.pkg` value into `PowerMean.add(double)` with
  no daemon on gpu-box and Mac (parity `nodaemon-dump` crash, fixed).
- Resource lifetime: CoreFoundation/IOKit objects are released by hand
  (`CFRelease`, `IOObjectRelease`) following the same create/copy/get rules
  as Zig; `leaks` found no CF or IOKit object leaked after thousands of
  samples. Native scratch buffers are allocated once per collector from
  arenas and reused.

## Zig bugs found

None new. The two Zig bugs earlier ports found in `collect_macos.zig`
(`listAllPids` sizing, the IOReport `subscribed` dictionary leak) are already
fixed in this Zig source, and the Java port follows the fixed code.

Java bugs the checks caught: `Float.toString` returns at least two digits
(JDK spec), so the smallest f32 subnormals printed `1.4e-45` where Zig's Ryu
prints the one-digit `1e-45` (golden-file test; fixed by trying the one-digit
neighbours); `System.nanoTime()` starts near zero at JVM start, while Zig's
`monoNs` is `CLOCK_MONOTONIC` from boot, so `last = 0` timers did not fire on
the first sample and gpu-box lacked `cpu.mhz`, `g0.pl`, `g0.fan`, `t.board`
and the fan row for the first 10–30 s (`Sys.monoNs` now calls
`clock_gettime` through FFM); the null unboxing above.

## Java friction

- **Bytes are not strings.** Zig's `[]const u8` is everywhere: series names,
  paths, config values, terminal output. The port uses `String`s whose chars
  are bytes 0–255 (ISO-8859-1), converts UTF-8 literals once (`Sys.u`), writes
  with `-Dsun.stdout.encoding=ISO-8859-1` and its own buffered fd writer, and
  turns `argv` (decoded by the JVM with `sun.jnu.encoding`) back into bytes.
  Every `String` API that would decode or case-fold is off limits.
- **No unsigned types, no structs.** u32/u64 arithmetic needs the unsigned
  helpers above; C structs (rusage v6, `vm_statistics64`, `if_msghdr2`, SMC
  key data, `ifaddrs`, `dirent`, `termios`, `tm`, `statvfs`, ioctl buffers)
  are hand-written byte offsets, per OS.
- **FFM is complete but verbose.** Every C function is a `MethodHandle` with
  a `FunctionDescriptor`; `invokeExact` needs exact static types and throws
  `Throwable`, so each call site is a cast plus try/catch. `errno` needs
  `Linker.Option.captureCallState`. Variadic calls (`ioctl`, `fcntl`,
  `open`) need `firstVariadicArg`. In exchange there is no C to compile:
  private symbols (IOReport, IOHID, `proc_pid_rusage`) are just lookups.
- **No poll() on file descriptors.** NIO selects only on its own channels,
  so the TUI reads stdin on a thread that forwards bytes into a `Pipe`
  registered with the same `Selector` as the daemon socket.
- **Signals.** `java.base` has none; `sun.misc.Signal` (in
  `jdk.unsupported`) handles SIGWINCH, SIGTSTP/SIGCONT, SIGHUP, and SIGTERM/
  SIGINT go through a shutdown hook. SIGQUIT is reserved by the JVM (thread
  dumps) even with `-Xrs`, so the TUI takes the terminal's quit key (Ctrl-\,
  VQUIT) as an ordinary byte in raw mode and quits on it; an external
  `kill -QUIT` prints a thread dump instead of restoring the terminal. A
  SIGSEGV in native code kills the JVM with an hs_err file and no terminal
  restore (the same gap vitals-go has on macOS).
- **Exit codes.** Uncaught exceptions exit 1 by default; `Main` installs a
  default handler that prints `panic:` plus the stack, restores the terminal
  and `Runtime.halt(134)`, so crashes look like Zig's abort to the harness.
- **The JVM talks.** `JAVA_TOOL_OPTIONS` and friends print to stderr (see
  above). An AOT cache whose class path or flags do not match is rejected
  with a log line unless `-Xlog:aot=off -Xlog:cds=off`.

## What Java made easier

- Strict, fast arithmetic helpers (`Math.*Exact`, `Long.*Unsigned`,
  `BigInteger` for the rare i128), `CRC32`, `MessageDigest` (SHA-256 for xz
  checks), `HashMap`, sorting, and `UnixDomainSocketAddress` are in the JDK.
- Exceptions with stack traces: a failure in the TUI or a collector names its
  line, where a Zig ReleaseFast build would be silent.
- FFM's `SymbolLookup.libraryLookup` made NVML's `dlopen` and the private
  macOS frameworks no harder than libc.

## Runtime knobs

The launcher's JVM flags were chosen for an always-on daemon and a TUI that
starts often:

- `-XX:+UseSerialGC`: no GC threads; the live heap is a few MB.
- `-Xmx256m -XX:MaxMetaspaceSize=64m -XX:ReservedCodeCacheSize=16m`: caps;
  the daemon's committed heap stays near 8 MB (NMT).
- `-XX:TieredStopAtLevel=1 -XX:CICompilerCount=1`: C1 only, one compiler
  thread; the daemon's hot loops are short. Daemon and TUI only: the
  one-shot CLI commands (export, summary, jobs, import-host-telemetry, fsck,
  status, show, tail) keep default tiered compilation (C1 then C2), whose
  throughput they need; the launcher picks by subcommand.
- `-Xss512k`, `-XX:-UsePerfData` (no hsperfdata mmap file).
- `-XX:AOTCache=build/vitals-java.aot` (JDK 25+ AOT cache, JEP 483/515),
  trained by `build.sh` on a no-daemon `--dump`: classes pre-parsed, linked
  and profiled. It beat a dynamic AppCDS archive.

Idle daemon, 60 s warm-up then a 5-minute window, all variants running side
by side on the same host (RSS sampled every 10 s; CPU = user + sys over the
window):

| Mac (M1 Pro, 2 s interval, 66 series) | RSS avg (max) | CPU in 300 s |
|---|---|---|
| Zig | 10 MiB (12) | 0.51 s |
| Java, default JVM flags | 66–72 MiB (82–87) | 1.56–1.61 s |
| Java, chosen flags + AOT cache (the launcher) | 48–55 MiB (60) | 0.89–0.94 s |
| Java, chosen flags with -Xmx32m | 47 MiB (61) | 0.91 s |
| GraalVM native image (serial GC) | 60–64 MiB (72) | 0.98–0.99 s |
| GraalVM native image, -Xmx32m | 25 MiB (28) | 0.99 s |

| gpu-box (Linux x86_64, 12 cores, 1 s interval, 73 series) | RSS avg (max) | CPU in 300 s |
|---|---|---|
| Zig | 14 MiB (14) | 0.39 s |
| Java, default JVM flags (G1, C2, heap from RAM) | 121 MiB (138) | 1.14 s |
| Java, chosen flags + AOT cache (the launcher) | 65 MiB (65) | 0.65 s |
| GraalVM native image (serial GC) | 77 MiB (79) | 0.89 s |
| GraalVM native image, -Xmx32m | 34 MiB (34) | 0.91 s |

Start-up (Mac: hyperfine, 20 runs; gpu-box: 20 timed runs):

| command | Zig | Java default flags | default + AOT | chosen flags | chosen + AppCDS | chosen + AOT (launcher) | native image |
|---|---|---|---|---|---|---|---|
| `--version`, Mac | 5.9–7.0 ms | 118 ms | 88 ms | 94 ms | 80 ms | 71–91 ms | 11 ms |
| `--version`, gpu-box (mean of 20) | 0.7 ms | 107 ms | - | 97 ms | - | 68 ms | 4.1 ms |

`--dump 100x30` (a TUI start-up that renders once) against a running daemon
takes 2.7–2.8 s wall in every variant (it waits for frames); CPU is the
difference: Zig 0.00 s user, Java default flags 0.46 s, chosen flags
0.25 s, chosen + AOT 0.19 s; max RSS 8.6, 73, 56 and 53 MiB. With no daemon
(local sampling, 4.2–4.3 s wall): Zig 0.05 s user / 12.7 MiB, the launcher
0.31 s / 57.5 MiB, the native image 0.07 s / 52.3 MiB.

Heap size is not what costs memory: NMT on the idle daemon shows 8 MB of
committed heap, 14 MB of mapped AOT/CDS class data, 4 MB metaspace, 4 MB code
cache and a few MB of JVM internals; the rest of the RSS is the JVM's own
libraries and malloc. `-Xmx32m` therefore does not help the JVM, but it
does help the native image, whose serial GC otherwise sizes its young
generation from physical memory.

Default: the JVM launcher with the flags above. The native image passes
parity and starts in 11 ms, but it needs GraalVM 25 (one Java version
behind), a 35–50 s `native-image` build with 1.6 GB peak RSS, and its FFM
downcall shapes must be recorded by tracing runs ahead of time: a code path
the tracing missed (an error path on a host with different hardware) fails
at run time. Binary sizes: jar 544 KB + AOT cache 16 MB + a JDK (374 MB,
or 42 MB as a `jlink` image of `java.base` and `jdk.unsupported`); native
image 24 MB (macOS arm64), 25 MB (Linux x86_64); Zig 1.5 MB.

## Build times

- `./build.sh` (javac of 24k lines + jar + AOT training run): 8 s on the
  M1 Pro, 6 s on gpu-box; `./build.sh test` adds about 10 s.
- `native-image`: 34–42 s on the Mac (6 cores, 1.7 GB peak RSS), 48.5 s on
  gpu-box.
- Zig reference `zig build -Drelease`: 24 s on the Mac.

## Where the time went

About four hours of wall time with four agents in parallel (core + daemon +
reports + import, macOS collectors and the process scanner, Linux collectors
and jobs, TUI), then one more for the unit-test port. Most of the effort
went into the collectors (CoreFoundation/IOKit ownership rules and struct
offsets in FFM), the TUI (the largest module), and the byte-string
convention. Parity needed little fixing: the JVM environment variables, the
clock origin, one null unboxing and the f32 formatting were the only
differences found by the checks.

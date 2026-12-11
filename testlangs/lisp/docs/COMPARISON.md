# vitals-lisp compared with vitals (Zig) and the other ports

vitals-lisp is a port of vitals (Zig, `testlangs/zig/src/`) to Common Lisp on
SBCL 2.6.11. It uses only ANSI Common Lisp, what ships with SBCL
(`sb-alien`, `sb-posix`, `sb-ext`, `sb-thread`, `sb-sys`), libc and the OS
libraries that Zig also uses (IOKit, CoreFoundation, IOReport,
IOHIDEventSystem, SystemConfiguration on macOS; libnvidia-ml through
`dlopen` on Linux). It reads and writes the same chunks (FORMAT.md), speaks
the same protocol (PROTOCOL.md) and takes the same CLI and config keys, so
its daemon and TUI can be mixed with every other port.

Claude wrote the port from the Zig source in one sitting, about 2 h 20 min of
wall-clock time. An integrator agent wrote the foundation (`base`, `zigfmt`,
`sys`, `net`, `codec`, `series`, `config`, `proto`, `main`, the build) and
then ran seven module agents in parallel: store/db/status/dev,
report/energy/xz/import, Linux collectors, macOS collectors, jobs,
daemon/procs/sensors/plug, and the TUI, which split into btop, panels with
jobsview, and fleet. The Rust, Odin, C and Nim notes served as a list of
Zig bugs not to copy.

Hosts: **mac** is an M1 Pro laptop that ran several other ports' agents at
the same time, so Mac timings are noisy. **gpu-box** is a Ryzen 5 5600X
with an RTX 3090 running Arch. **nas** is a Ryzen APU with ZFS; only the
collectors were checked there.

## Build settings and safety

`./build.sh` compiles every file in `modules.sexp` into one image and saves
it with `save-lisp-and-die :executable t :save-runtime-options t`. The SBCL
runtime then parses none of the command line, so `--help`, `--version` and
`--dynamic-space-size` reach the program. A clean build takes about 5 s of
CPU (7.5 s wall clock) on the Mac and 6 s on gpu-box. The build fails on any
full WARNING, including ones SBCL defers to the end of the compilation unit
such as undefined variables. It also fails on a function defined in two
files and, in strict mode, on a call to a function that no file defines.

Every file is compiled under `(sb-ext:restrict-compiler-policy 'safety 1)`,
so no declaration can lower safety below 1. The hot paths are
`(speed 3) (safety 1)`: the codec, chunk decode, query aggregation, `/proc`
parsers, the daemon's frame writer and the TUI's cell buffer. At safety 1,
SBCL still checks:

- array bounds on every `aref`, `char`, `svref` and `schar`;
- declared types on arguments, typed struct slots and stores into
  specialised arrays, in the "weakened" form it uses when speed > safety (it
  may check a simpler supertype, e.g. `fixnum` for `(integer 0 1000)`);
- argument counts and keywords, `the` and `check-type`;
- unbound variables and undefined functions.

Three primitives use raw memory access (`sb-sys:sap-ref-32/64`), which SBCL
does not bounds check: the codec's 64-bit word store and load (as Zig's
`writeInt`/`readInt`) and the slicing-by-8 CRC-32. Each checks its range
explicitly first, so an out-of-range access is still a Lisp error.

A failed check signals a Lisp error. The top level turns an unhandled
`zig-error` into Zig's `error: Name` and exit 1, restores the terminal and
reports anything else as `panic:` with exit 134, which is the equivalent of
a Zig ReleaseSafe panic. Integers never overflow; they become bignums. So
where Zig wraps, the code says so explicitly (`u64`, `i64+%`, `u64+%`); where
Zig saturates, it says so too (`i64+sat`, `sat-`); and where a Zig
ReleaseSafe build would panic on overflow, the port either checks and
rejects (`check-i64`, the sane-time check) or saturates. Typed `i64`/`u64`
slots also catch a bignum that escapes before it reaches a chunk or a
frame.

Float traps are off in every thread, which gives Zig's semantics: inf and
NaN, never an exception.

## Compatibility checks

| check | result |
|---|---|
| `{d}` float formatting against 7,385 values printed by Zig 0.17 (f64 and f32, shortest and with precision) | identical |
| `recode` of 36 Zig chunks (raw, 1m, 15m), `chunk-stats`, `fsck`, `status` | byte-identical |
| `rebuild-rollups` and WAL recovery against Zig's own rollups (empty dir and existing rollups) | byte-identical |
| `summary`, `export`, `jobs` (all variants) on Zig data, and against a Zig daemon | identical |
| 105 hostile `J` replies (truncated, 1e400, duplicate keys, bad UTF-8) through `jobs` | identical to Zig |
| `import-host-telemetry`: a real day archive, 1m/15m-only sets, a 91-file corrupt corpus, re-imports, lock held | identical messages and `diff -r`-identical chunk trees |
| series sets against the Zig collector | identical names, order and scales: 68 on mac, 91 on gpu-box, 86 on nas; host info lines identical |
| jobs `.vjs` files and `k` answers, mac and gpu-box | byte-identical |
| TUI dumps (TUI agents' own comparison: 12 sizes, privacy 0-2, zoom 1-4) | classic 156/156, btop 148/148, btop+jobs 256/256, fleet 48/48 plus 285 ansi/scroll cases, process and sensor boxes against a p/n-answering fake 369/369 |
| `fuzz-chunks` against vitals-c with the same seeds | identical decode/reject counts |

### Parity harness (`parity/run.sh`)

Full runs (no `--quick`), `vitals-zig` (ReleaseSafe, Zig 0.17.1) against
`vitals-lisp`, on the Mac and on gpu-box:

| check | mac | gpu-box |
|---|---|---|
| cli | identical | identical |
| flags, flags-notty, flags-daemon-interval0 | identical | identical |
| dump-fake-btop, -classic, -jobs, -fleet | identical | identical |
| dump-real-history | identical | identical |
| daemon-start, daemon-live | ok | ok |
| daemon-info-keys, daemon-series | identical | identical |
| dump-real-daemon (each daemon) | 11/12 identical, see below | 11/12 identical, see below |
| hostile-daemon (125 cases) | ok | ok |
| hostile-client (41 probes) and its answers | ok, identical | ok, identical |
| stall-recover | ok | ok |
| nodaemon-dump, nodaemon-pty | identical, ok | identical, ok |
| keys (shift-right, F1, F2) | ok | ok |

The one `dump-real-daemon` case that differs is the btop process box at
160x50, which lists live processes. `parity.py` replaces each binary's own
name with `vitals` in its output (line 88), so a running `vitals-lisp ...`
or `vitals-zig daemon` row comes out differently in the two outputs. On
gpu-box, the other agents' processes also changed between the two dumps.
An identical copy of the Zig binary renamed `vitals-zag` gets the same
`differs 1/12` against `vitals-zig`. Two dumps taken at the same moment
from one Zig daemon are byte-identical for Zig and Lisp.

`hostile-auth` checks only the reference: the frozen ports have no auth.

## Zig bugs found or avoided

The bugs listed by the other ports were all avoided. The Lisp port also
found these:

- **Panels `unitText` with a 1e300 sensor `min`:** Zig panics (float to int
  out of range). Lisp prints an empty field.
- **Jobs view after a failed reparse:** Zig keeps drawing labels from the
  arena it just freed (seen with a JSON bomb at 120x40). Lisp keeps the
  previous label.
- **`connect-host` prefill:** Zig leaves frames already in the buffer until
  more bytes arrive. When Zig loses that race it shows "waiting for data".
  Lisp drains them.
- **Jobs blocks near 2^61:** a valid block or restored start that far out
  overflows Zig's u32 step and panics. Lisp drops times beyond ±2^40 s and
  recomputes, as the Go port does, but only in the case that would panic.
- **`export` span arithmetic:** i64 overflow panics in Zig. In Lisp the
  bignum reaches the sane-time check, which rejects it with BadArgs.
- **Float to int on NaN or out-of-range values** (unreachable from real
  counters): Zig panics; Lisp saturates.

Kept on purpose for parity: `jobOfPid` matches the unit name as a
substring of the cgroup path, as this Zig does; Zig's fixed buffer limits
(128-byte JSON values become `0`, 32-byte spark values become `null`, 512-byte
`live.state` lines are skipped, 48-byte number fields print `-`).

Fleet takes at most 600 buckets from one `R` frame; that bound is the
port's own.

## What Lisp made easier and harder

Easier:

- **Bignums instead of overflow.** Arithmetic is exact unless code asks for
  wrapping, so the question is always "what does Zig do here", answered in
  the code by `u64`, `i64+%` or `sat-`. Most of the Zig overflow panics
  became a range check on a bignum.
- **Macros for Zig's format strings.** `zfmt` and `zprint` parse
  `"{s:<9} {d:.1}"` at macro-expansion time, so the TUI and report code was
  copied with its format strings unchanged, and a bad format string is a
  compile error. A reader extension for Zig's string escapes did the same
  for literals.
- **The REPL and `sb-alien`.** Struct layouts were checked in the image
  against C `offsetof` output, and the C calls needed no glue code or
  headers.
- **Exact rationals** made the Ryu port and `parseFloat` easy to check:
  every table entry is computed from its definition when the code loads,
  and `zparse-float` rounds with `float` on an exact rational.
- **Fast builds.** About 22,000 lines compile and save in 5 s.

Harder:

- **Text.** Lisp strings are characters, Zig text is bytes. The port keeps
  every Zig `[]const u8` as a string of byte-valued characters, with Latin-1
  I/O and a UTF-8 encoder for literals. It was cheap once decided, but two
  early bugs were double UTF-8 encoding: the tests, and `zfmt` calling
  `utf8` on an already-encoded format string.
- **Variadic C functions.** `sb-alien` has no varargs calls, and on arm64
  macOS varargs go on the stack. `fcntl`, `ioctl` and `open` go through
  `sb-posix`. `sb-posix:ioctl` wants an alien pointer for its third
  argument, so the first `TIOCGWINSZ` returned nothing and the TUI was
  always 80x24 in a real terminal (the dumps did not catch it, because they
  set the size).
- **Missing constants.** SBCL 2.6.11's `sb-posix` has no `O_CLOEXEC`. The
  build only warned (later builds fail on that), and every open failed at
  run time with an unbound variable.
- **No fork.** Once threads exist, `fork` is unsafe in SBCL, so the RAPL
  helper and `nettop` start through `sb-ext:run-program` with an empty
  environment and explicit fds.
- **Allocation.** Doubles and 64-bit integers are boxed unless the compiler
  can keep them in registers or typed arrays. The per-sample paths were
  rewritten with typed reusable buffers. A Mac sample conses about 1.3 KB in
  a tight loop, and parsing `/proc` allocates nothing.
- **Fixed buffers.** Zig's `[N]u8` buffers behave a particular way when full
  (`NoSpaceLeft`, cut output, `?`). Each one became an explicit cap argument.
- **Signals.** SBCL reserves some signals and installs its own handlers.
  SIGPIPE is ignored with `enable-interrupt`. SIGINT and SIGTERM in the
  daemon and SIGWINCH in the TUI set flags that the main loop polls.

## Fuzz and test results

| run | result |
|---|---|
| `fuzz-chunks -n 200000 --seed 1`, mac | 30,057 decoded, 169,943 rejected, 0 crashes, 176 s CPU; vitals-c gives the same counts with the same seed in 63 s |
| `fuzz-chunks -n 200000 --seed 1`, gpu-box | 30,057 decoded, 169,943 rejected, 0 crashes, 184 s |
| `fuzz-wal -n 20000 --seed 7`, gpu-box | 20,000 recovered, 0 crashes, 605 s (fsync per replay) |
| parity `hostile-daemon` (125 cases) and `hostile-client` (41 probes) | ok on both hosts |
| TUI hostile port of `tui_hostile_test.zig` | 2,500 iterations over both styles, the jobs view and zoom: no error |

On the Mac, `fuzz-wal` and `fuzz-chunks --out` are bound by `F_FULLFSYNC`
(about 5% CPU), so the long runs were done without `--out` or on gpu-box.

Unit tests: `./build.sh test` runs 179 tests on the Mac and 165 on
gpu-box (the macOS-only collector tests are left out there). They include
the Zig tests of every module, the 7,385 float vectors, and regression tests
for each deviation above. All pass.

## Size and cost

| | Zig (ReleaseSafe) | Lisp |
|---|---|---|
| binary | 1.5 MB | 45.9 MB (runtime + core); 12.4 MB with a zstd core |
| start-up (`--version`, mean of 10, mac) | 8 ms | 25-30 ms; 55 ms with the zstd core |
| daemon idle RSS, 5 min, mac | 15.0 MB | 67.5 MB (chosen settings), 83.7 MB (SBCL defaults) |
| daemon idle CPU, 5 min, mac | 0.64 s | 0.71 s |
| sample CPU, mac | 1811 µs | 1793 µs |
| sample CPU, gpu-box | 756 µs | 806 µs |
| TUI frame at 160x48 | 0.35 ms | 1.4 ms |
| `import-host-telemetry` of a day archive | 0.27 s | 0.76 s |

On gpu-box (Linux maps the core file, so most of it is shared file-backed
memory), an idle daemon after 5 minutes measures: Zig 14.7 MB RSS (6.0 MB
anonymous), Lisp with the chosen 1 MB nursery 44.6 MB (7.9 MB anonymous,
36.7 MB file-backed core pages), Lisp with SBCL's default 57.8 MB (21.5 MB
anonymous). All three used under 1 s of CPU in the window.

The uncompressed core is the default. The compressed core is a quarter of
the size, but it doubles start-up and is decompressed into anonymous memory,
which raises RSS by about 5 MB. Only the Homebrew SBCL is built with
`:sb-core-compression`; the official Linux binary is not.

### Runtime knobs

- `bytes-consed-between-gcs` is set to 1 MB at start-up (SBCL's default
  is 53 MB). Five-minute idle daemon windows on the Mac, run side by side:
  default 83.7 MB, 16 MB nursery 81.3 MB, 4 MB 69.8 MB, 1 MB 67.5 MB,
  512 KB 68.1 MB. CPU was the same for all of them (0.71 s per 300 s), so
  1 MB costs nothing measurable. `VITALS_LISP_GC_BYTES` overrides it (0
  keeps SBCL's default).
- `dynamic-space-size` is 1 GB (`DYN=` at build time), which is only
  reserved address space. The query path holds at most a few tens of MB.
- The floor is the core itself: about 46 MB of the 67 MB is the saved image
  (a bare `sbcl` is 42 MB resident). Generation tuning cannot reduce it.

## Effort

About 2 h 20 min of wall-clock time with eight agents. The longest parts
were the TUI (about 1 h 45 min across four agents, most of it comparing
dumps at every size, privacy and zoom), store/db (75 min) and the macOS
collectors. The foundation (the Ryu port, the Zig-semantics helpers, the byte
strings and the build) took about 40 minutes before the module agents
could start.

## Not ported

Nothing user-visible. The development commands follow vitals-c and
vitals-nim (`recode`, `rebuild-rollups`, `fuzz-chunks`, `fuzz-wal`, the
benches). The `--listen` daemon option is an extension, as in vitals-c.
RAPL through the setcap helper was implemented but not exercised, since
neither Linux box had the helper installed with its capability.

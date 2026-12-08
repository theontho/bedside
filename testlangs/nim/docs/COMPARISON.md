# vitals-nim compared with vitals (Zig), vitals-rs, vitals-odin and vitals-c

vitals-nim is a port of vitals (Zig) to Nim 2.4.2. It was written against
783f5bc, then brought up to Zig main 8ac1005, which includes the hardening
merge 8b786d5. The parity target is now Zig main (75c4048): the process
and sensors panels, mouse and touch input, the scrolling fleet and host
views, and `import-host-telemetry` (see "Catch-up to main" below). It uses only the Nim standard library, libc, and the
OS frameworks and libraries that Zig also uses (IOKit, CoreFoundation,
IOReport, libnvidia-ml through `dlopen`). It reads and writes the same chunks
(FORMAT.md), speaks the same protocol (PROTOCOL.md), and takes the same CLI
and config keys. Daemons and clients of all the ports can
be mixed. The port was written by Claude from the Zig source, with the Rust,
Odin and C notes as a list of Zig bugs not to copy. Effort figures are
indicative only.

Hosts: **mac** is an M1 Pro laptop. **gpu-box** is a Ryzen 5 5600X with an
RTX 3090 running Arch, usually loaded by batch jobs. **nas** is a Ryzen 5 PRO
5350GE APU with ZFS. During this port the Mac ran six port agents at once
(load average 17 to 35), so Mac timings are noisy.

## Build settings and safety

The shipped binary is built with `-d:release --mm:orc`. In Nim 2,
`-d:release` keeps bounds checks, overflow checks, range checks, nil checks
and assertions on. Only `-d:danger` removes them. `./build.sh danger` exists
for benchmarks but is not installed. A failed check raises a `Defect`, which
ends the process with a stack trace (the Nim version of a Zig safety panic).
Expected corruption (bad chunks, bad frames, bad WAL records) raises the
catchable `CorruptError` and never reaches a `Defect`.

ARC and ORC were both measured. `bench-sample` on the Mac gave 478 to 505
µs of CPU per sample for both, which is within the noise. ARC is 17 KB
smaller (755 KB against 771 KB). ORC is kept as the default, because the TUI
and the registry hold `ref` objects that could form cycles in future code.

## Compatibility checks

| check | result |
|---|---|
| `recode` of every Zig chunk on the Mac (raw, 1m, 15m: 10 files) | byte-identical |
| `rebuild-rollups` from Zig raw chunks, compared with Zig's own 1m and 15m files | byte-identical |
| `testlangs/c/tests/compare-cli.sh` style run: 14 commands (fsck, status, export, summary, jobs) on a copy of the Mac Zig data | identical output |
| fsck, 3 exports, summary and status over a 3000-file corrupted corpus (`fuzz-chunks`) | identical output and exit code (fsck: 5575 lines, exit 1) |
| WAL handoff on one data dir: Zig daemon, then Nim, then Zig, and the reverse | no lost samples, identical exports |
| Zig and Nim clients (`summary`, `export`, `export --wall`, `jobs`, `status`) against the Nim daemon (TCP 7784) and the Zig daemon (socket), on mac, gpu-box and nas | 28 of 28 comparisons on Linux and 8 of 8 on the Mac byte-identical |
| series sets: Nim collector against Zig collector | identical names (65 on mac, 92 on gpu-box, 86 on nas) and identical `info` keys |
| `jobs` JSON, table, `--by` and the `k` response on gpu-box | byte-identical |
| Zig TUI against the Nim daemon, and the Nim TUI against the Zig daemon | work |
| Nim TUI `--dump` against Zig `--dump` | see the TUI section |
| `testlangs/c/tests/compare-cli.sh` style run against a Zig main (8ac1005) build: 14 commands, including the new edge cases (`--interval 0`, `--interval 99999`, `--zoom 7`, `--step` above u32, `--since 1970-01-01`) | identical output and exit codes |
| parity harness (`parity/` on the parity-audit branch, a work-in-progress snapshot, `--quick`) against a Zig main build | the groups that ran were identical or ok in both: fake-daemon dumps (btop, classic, jobs, fleet), daemon info keys and series, real-daemon dumps both ways, hostile-client answers, stall recovery, no-daemon dump and pty. The `cli`, `flags` and `hostile-daemon` groups failed inside the harness itself (a Python TypeError) for both binaries |

## Safety: Zig bugs avoided

The bugs already listed in vitals-rs, vitals-odin and vitals-c were all
avoided in the port, each by rejecting or saturating the input:

- `q` with `start = INT64_MIN`, `end = INT64_MAX`: Nim answers `E BadRange`.
  Responses that would exceed the 16 MiB frame limit get `E TooLarge`.
- Chunks with a CRC-valid but absurd start are skipped (`saneTime`, ±2^62),
  and so are WAL headers with an absurd start.
- WAL `S` deltas wrap (two's complement), as the format intends.
- `interval=0` or a huge interval from a daemon is clamped by the client.
- u16 counts are capped when encoding, `export --step` above u32 is
  rejected, and `pickStep` saturates.
- `--zoom` above 4 is rejected with the message the installed vitals-zig
  prints. Zig 783f5bc itself panics with "invalid enum value".

A hostile-client run against the Nim daemon (bad ranges, oversized
results, corrupt frames, unknown requests, zero-length and 2 GiB length
prefixes, 70 clients at once) left it running. Every bad request got its
`E` reply. The first 64 clients were served and the rest were refused.

In the harness's `rss-growth` hostile-client check, the Nim daemon grew
from 14 MB to 81 MB, against 15 MB to 58 MB for Zig. Neither failed. Nim's
allocator keeps freed pages for reuse, and that has not been tuned.

## Zig bugs found in this port that are not in the other lists

1. **NVML stays loaded after a failed init (nas).** On a host where
   `libnvidia-ml.so` exists but `nvmlInit` fails (nas has the library but
   no NVIDIA GPU), Zig keeps the library mapped. It costs about 18 MiB of
   resident memory for the life of the daemon, which is most of why the
   Zig daemon is 32 to 34 MB on nas. Nim calls `dlclose` when init fails,
   and its collector drops from 28 MB to 8 MB there.
2. **`vitals jobs` trusts the reply shape.** The client assumes the `J`
   reply is a JSON object and indexes it directly. A daemon, or anything on
   the socket, that answers with an array or a scalar crashes the Zig
   client. Found by code reading and not reproduced. Nim checks the kind and
   reports `Corrupt`.
3. **Runaway `export`/`summary` in Zig main.** 8b786d5 caps `pickStep` at a
   year per bucket. In file mode (no daemon), `export --since
   999999999999d` then needs about 2.7e9 buckets, and Zig allocates and
   fills 8 bytes per bucket for every column, about 22 GB each. It ran for
   minutes before it was stopped. `summary --since 99999999y` has the same
   problem, at 1e8 buckets per query. Before the cap, pickStep scaled the
   step instead. Against a daemon the same request gets `E BadRange`. Nim
   answers `vitals: BadRange` in file mode as well.
4. **`parseJson` depth** is a porting hazard rather than a Zig bug. Nim's
   `std/json` recurses without a limit, so a deeply nested `state.json` or
   `.jsonl` line would overflow the stack in a direct port. Nim checks the
   nesting depth (256) before parsing.

## What Nim made easier and harder

**Easier**
- `-d:release` keeps the checks, so the shipped build has the same safety
  net as Zig ReleaseSafe without a separate sanitizer build. Fuzzing ran on
  the shipped binary.
- Exceptions suit the decoders. One `Reader` (pointer, length, position)
  raises `CorruptError` on any short read, and the callers that need to
  survive corruption (fsck, recovery, the daemon request loop) catch it in
  one place.
- `importc` and `{.header.}` make the C APIs (IOKit, CoreFoundation,
  `getifaddrs`, `dlopen`) quick to bind, with no binding generator.
- Compile times are short. A clean release build takes about 5 s and a
  one-line edit about 2 s (see below), against about 15 s for a Zig
  ReleaseSafe build.

**Harder**
- **Integer semantics.** Overflow checks trap, which is the goal, but the
  format needs wrapping arithmetic in places (WAL deltas, Simple-8b
  zigzag). Nim has no wrapping operators for signed integers, so `wrapAdd`
  and `wrapSub` cast through `uint64`. Unsigned array index types also
  need explicit conversions everywhere.
- **`defer` and implicit results.** A proc that ends in an expression and
  also has a `defer` runs the `defer` before the caller sees the value. In
  the NVML loader, a `defer: dlclose` meant for the error path also ran on
  success and unloaded the library, which caused a segfault on the first
  call. The fix was an explicit `result` and a flag.
- **Byte buffers.** `string` is the practical byte buffer, but
  `string.add` does not take an `openArray[char]`, and `setLen` zero-fills,
  which costs time in hot loops. Helpers (`addBytes`) fill the gaps.
- **Style-insensitive identifiers.** `getenv` and `os.getEnv` are the same
  identifier to Nim, so a local helper clashed with the standard library.
  `AF_UNIX` was ambiguous between `posix` and `nativesockets`. A constant `HIST`
  clashed with a type `Hist`. `posix` exports `DIR` and `Mode`, which clash
  with ordinary names, and `SIGWINCH` had to be declared by hand.
- **Generics and visibility.** Generic procs need `mixin` to find overloads
  that are defined in the caller's module. `import x {.all.}` exposes
  private procs to tests, but not private object fields.
- **Missing POSIX pieces.** `rename`, `struct ifaddrs` and
  `getifaddrs` are not in `std/posix` and needed `importc` declarations.
- **Float formatting.** Zig's `{d}` (shortest round trip, then half-up
  rounding of those digits) and its shortest `f32` formatting have no Nim
  equivalent. `zfmt` reproduces them from Nim's `$` output, so `summary`,
  `export` and the TUI match byte for byte.

## Fuzz and test results

| run | result |
|---|---|
| unit tests (`./build.sh test`, checks on): codec, store, db, protocol, config, parsers, jobs, macOS collector, TUI | all pass |
| `fuzz-chunks` 200000 mutations of real chunks (seed 1) | 0 crashes; 28620 decoded, 171380 rejected |
| `fuzz-wal` 20000 CRC-valid mutated WALs | 0 crashes |
| parser and jobs fuzzing (mutated CRC-valid `.vjs` blocks, `state.json`, `.jsonl`, `/proc` files) | 0 crashes |
| `leaks` on the macOS collector | 0 leaks |
| hostile daemon frames against the Nim TUI | see the TUI section |

## TUI

The TUI (btop, classic, fleet and jobs views, zoom, privacy levels, host
switching with a cache, reconnects) was compared with `--dump WxH` against
Zig. Each comparison ran both binaries side by side, at 11 sizes and in 12
modes, for 320 cases per host:

| host, reference | raw-identical | identical after masking digits | differ |
|---|---|---|---|
| Mac, Zig main build (8ac1005) | 313 | 1 | 6 |
| Mac, installed vitals-zig | 313 | 2 | 5 |
| gpu-box, installed vitals-zig | 318 | 1 | 1 |
| nas, installed vitals-zig | 320 | 0 | 0 |

Every difference was a live sample or a second boundary between the two
runs, and every one matched when rerun. The Mac's load average was about
150 during the Zig-main sweep.

- Tests: 35 of 35 pass on the Mac and on gpu-box. They include Zig's
  `tui_hostile_test` cases (hand-picked extremes plus a 2500-iteration
  fuzz), the two new fleet hostile tests and a fake daemon on a unix socket
  serving malicious `I`/`D`/`L`/`R`/`J` frames. No Defects.
- A pty smoke test passed on the Mac and on gpu-box: every key, every view,
  and resizes down to 0x0 and 1x1. It ran against a local daemon, a remote
  one, no daemon (local sampling) and an unreachable host.
- Cost at 120x40 over 60 s: on the Mac, Nim used 26 ms of CPU and 7.6 MiB
  max RSS, against Zig's 20 ms and 8.0 MiB. On gpu-box it was 37 ms and
  7.4 MiB against 28 ms and 7.4 MiB. Both wrote identical bytes.
- One deliberate difference: a bad `--dump` size prints `vitals: bad
  --dump size` and exits 2. Zig main ends with the unhandled `error:
  BadSize` and exit 1.

## Catch-up to main (75c4048)

A second session brought the port up to Zig main 75c4048:

- the fs label rules;
- `import-host-telemetry`, with a standard-library xz/LZMA2 decoder (`src/xz.nim`);
- the process and sensor collectors, and the daemon's back-pressure and idle limits;
- the process and sensors boxes in every btop layout;
- mouse, touch and scrolling;
- the Zig fix-ups (whole CSI/SS3 parsing, the reconnect status, the retention clamp, address fallback, lookups off the UI thread).

| check | result |
|---|---|
| `--dump` against the Zig main build, fake daemons that also answer `p`/`n`: btop, classic and jobs views × 3 hosts × 3 privacy levels × 14 sizes; 11 `--keys` sequences (`o`, sort keys, arrows, PgDn, End, wheel, a click, F1/F2) and 3 `--scroll` values per size for two hosts; the fleet view with 15 hosts (privacy, `--scroll`, keys) | 910 of 910 identical on the Mac and on gpu-box |
| interactive pty check | 13 of 13 on both hosts, for Nim and Zig alike. Mouse reporting is on only when wanted (`--no-mouse`, `mouse = false`). Mouse reporting is turned off before the main screen on `q`, SIGTERM, SIGHUP, SIGINT and SIGQUIT. ^Z hands the terminal back. SIGSEGV restores the terminal and dies of the signal. |
| ^Z under a job-control shell (`bash -i` in a pty) | stopped with the terminal restored; `fg` takes it again with mouse reporting on; `q` restores (both hosts, Nim and Zig) |
| unit tests | all pass on the Mac and on gpu-box. Zig's new TUI, mouse, fleet and panel tests are ported. |
| `import-host-telemetry` | byte-identical to Zig on generated archives. Over 30 mutated-archive seeds, the only differences are CRC errors (see below). |

**Daemon cost.** Each figure is CPU over 120 s and RSS at the end of
the window. Nim and Zig ran side by side. On Linux the figures come from
`/proc/PID/stat` and `VmRSS`; on the Mac from `ps` TIME and RSS (`ps` TIME
has 10 ms resolution). "Before" is the vitals-nim installed from
port-fixes; "after" is this branch. Each daemon was measured once, on hosts
shared with other agents' builds.

| host | Nim before | Nim after | Zig (main) |
|---|---|---|---|
| Mac, idle | 0.18%, 9.1 MB | 0.21%, 13.6 MB | 0.21% (1.17% in the first window), 10.8 MB (20.9 MB) |
| Mac, a btop TUI on each daemon at 200x55 (process and sensors boxes shown) | | 0.78%, 14.3 MB | 0.78%, 12.1 MB |
| gpu-box, idle | 0.16%, 17.6 MB | 0.17%, 16.2 MB | 0.19% (0.20%), 19.2 MB (16.9 MB) |
| nas (lin-omarchy), idle | 0.09%, 10.9 MB | 0.09%, 9.2 MB | 0.11% (0.10%), 6.7 MB (8.6 MB) |

On the Mac, the new daemon's RSS includes the process scanner's tables.
Those were allocated by the TUI checks that asked it for processes before
the idle window.

The stripped binary is now 938 KB on macOS arm64. On Linux it is 1.5 MB
when built natively with gcc on gpu-box; the 956 KB figure above was
cross-compiled with `zig cc`.

**Deliberate differences.** Zig's `std.compress.xz` did not check block
CRC32/CRC64 values, so a corrupted archive whose LZMA data still decoded was
imported by Zig and rejected by Nim. Since zig-fixes2 Zig verifies them
(below), and the two agree.

## zig-fixes2 copied (bbb632a)

The port copies the Zig fixes of branch zig-fixes2:

- the status line keeps up to 512 bytes and cuts a longer message on a
  UTF-8 boundary with "…" (`cutText`; it dropped messages over 128 bytes),
  and so do the jobs view's "REQUESTER LEASE" line (256 bytes; it was not
  cut at all) and the privacy-2 sensor labels (32 bytes);
- the fleet's top-process name is cut to 32 characters and then to 32
  bytes on a character boundary (it was 32 characters);
- `markDups` re-checks every host after each info frame (the earlier entry
  wins whatever answers first), and a hidden host drops its pending connect
  and lookup;
- `draw` clears `wantProcs`/`wantSensors` every frame, so classic, jobs,
  fleet, `o` and too-small screens send no process or sensor requests, and
  the sort keys do nothing in the classic view;
- the process header below 35 columns is laid out as the rows;
- `src/xz.nim` checks what Zig's `xzText` checks: block header reserved
  bits, declared sizes and trailing zeros; SHA-256 block checks (new; CRC32
  and CRC64 were checked); the index records' unpadded and uncompressed
  sizes; the footer's stream flags; and that each LZMA chunk uses exactly its
  packed size. Like Zig's decoder it no longer requires properties in the
  first LZMA chunk. Everything after the stream header is `ReadFailed`;
- a column line of an archive is parsed before its field count is checked,
  so a bad field reports `InvalidCharacter` as in Zig (it was `Corrupt` when
  the line had fewer fields than `#rows`).

| check | result |
|---|---|
| unit tests, with Zig's new tests ported (xz: every prefix and bit flip of five archives, SHA-256 known answers; cut text; status cut; process requests; header widths 22–60; top-process name; duplicates in 4 arrival orders) | all pass on the Mac and lin-big-omarchy |
| `--dump` against the Zig daemon: 17 sizes (incl. 22–40 columns with the process box) × 10 modes; duplicate-host fleets; long socket paths, up to 600 columns | 200 of 200 identical |
| import vs vitals-zig: `testlangs/cpp/tests/compare-import.py` (200 Mac, 100 lin-big-omarchy cases); every prefix and bit flip of six archives (4,070 files) | identical |
| xz fuzz (mutated archives, runtime checks on, lin-big-omarchy) | 303,000 inputs, no Defect |
| `parity/run.sh --quick vitals-zig vitals-nim` | identical or ok in every row, `flags` included (`host-unknown`) |

**Friction met while porting**

- **Name clashes.** Zig nests names in their files. In Nim, the btop
  layout options (`Opts`) clashed with `graph.Opts` in the same module and
  became `BoxOpts`. The key type `Key` clashed with `posix.Key` and became
  `TermKey`.
- **Signal plumbing.** `raise` is a keyword, and `posix.sigprocmask`
  wants `var Sigset` arguments where Zig passes null. Both were declared
  with `importc` (`cRaise`, `cSigprocmask`). Nim installs its own SIGSEGV
  handler, which `installSignals` replaces so the terminal is restored
  first.
- **Panics.** Zig needs a panic handler to restore the terminal. In Nim a
  failed check raises a Defect, and Defects unwind through `defer`, so
  `run`'s `defer: app.t.leave()` covers that path.
- **Detached lookup threads.** `std/typedthreads` needs the `Thread`
  object to outlive the thread and has no detach. The fleet's name
  lookups use `pthread_create`/`pthread_detach` directly. Their state lives
  in `calloc` memory with `std/atomics`, and the thread runs no code that
  allocates on the Nim heap. Whichever side finishes last frees it, as in
  Zig.
- **Off-screen page.** Zig swaps two `Screen` values. Nim's `Screen` is a
  `ref`, so `swap(app.scr, app.vscr)` exchanges the pointers. The views
  re-read `app.scr` on every call, so nothing kept a stale reference.
- **Tests and private fields.** `import x {.all.}` still does not expose
  private object fields, so the fleet's address fields are exported.

## Size and cost

| | Zig (783f5bc) | Nim |
|---|---|---|
| source lines (cloc, code only) | 14,802 (including inline tests) | 11,365 src + 1,581 tests |
| stripped binary, macOS arm64 | 1.02 MB | 771 KB |
| stripped binary, Linux x86_64 | 1.28 MB | 956 KB |
| clean release build, Mac (`--parallelBuild:4`) | about 15 s (ReleaseSafe) | 4.7 s |
| clean debug build, Mac | about 7 s | 3.4 s |
| one-line edit, release / debug | | 1.7 s / 1.9 s |
| generated C cache (`nimcache`) | | 6.7 MB release, 13 MB debug |

Nim compiles to C and then runs clang. The C cache keeps one `.c` and one
`.o` per module, so a one-line edit recompiles only the module that changed
and relinks. The Linux binary was cross-compiled on the Mac with `zig cc
-target x86_64-linux-gnu.2.17` as the C compiler and linker. The full build
takes about 7 s.

Daemon cost over 60 s, with the installed Nim and Zig daemons running side
by side. On Linux it is read from `/proc/PID/stat` (10 ms ticks, so ±0.017%),
and on the Mac from `ps` TIME.

| host | CPU (Nim / Zig) | RSS (Nim / Zig) |
|---|---|---|
| Mac, M1 Pro (2 s interval) | 0.18% / 0.32% | 11.3 MB / 51 MB (`ps` RSS; `top` footprint 5.4 MB / 11 MB) |
| gpu-box, NVIDIA (1 s, NVML, RAPL, jobs) | 0.13% / 0.13% | 14.3 MB / 23.0 MB |
| nas, AMD APU + ZFS (1 s) | 0.12% / 0.43% | 12.8 MB / 34.3 MB |

The per-sample cost measured with `bench-sample` is close to Zig's: 1.3 ms
against 1.1 to 1.4 ms on the Mac, 520 to 575 µs against 520 to 530 µs on
gpu-box, and 800 to 850 µs against 780 to 800 µs on nas. The Zig daemon's
higher CPU on nas in the 60 s window probably comes from clients attached to
it at the time. Nim's daemon had none. `bench-jobs` takes 2.19 ms in Nim
against 1.87 ms in Zig.

## Effort

The port was done in one session by a coordinator and three parallel
agents: the macOS collector, the Linux collectors with fs and jobs, and the
TUI. The coordinator wrote the storage, protocol, daemon and CLI.

| part | tool calls | wall time |
|---|---|---|
| coordinator: storage, protocol, daemon, CLI, install, measurements, Zig-main merge | about 245 | 63 min |
| macOS collector | 33 | 9 min |
| Linux collectors, fs and jobs, plus the Zig-main follow-up | 120 | 42 min |
| TUI, plus the Zig-main follow-up and dump sweeps on three hosts | 172 | 54 min |
| catch-up to main 75c4048 (one agent, no sub-agents): fs, import-host-telemetry and xz, process and sensor collectors, daemon limits, panels, mouse and scrolling, fleet, tests, sweeps, install | about 435 | 110 min, much of it queued behind other agents' leases |

That is about 570 tool calls and just over an hour of wall time, with the
agents running in parallel. The timings come from the session transcripts.

As with the other ports, most of the time went to matching output byte for
byte: Zig float formatting, chunk encoder tie-breaking and TUI layout rules.
Very little went to memory safety. Nim's checks stay on in the release
build, and the single `Reader` meant fuzzing found no decoder crashes.

## Not ported

- `--listen` is accepted as a service flag but is not in the usage text,
  because the usage text matches Zig byte for byte.

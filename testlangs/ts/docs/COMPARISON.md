# vitals-ts compared with vitals (Zig), vitals-rs (Rust), vitals-odin and vitals-c

vitals-ts is a port of vitals (Zig) to TypeScript, run by Bun. The parity
target is now Zig main d304a77 (see "Catch-up to main" at the end); the
first port followed main 8ac1005, including the 8b786d5 hardening (BadRange and
TooLarge query errors, `--zoom` above 4 rejected, the `--interval` and
config clamps, UTF-8-safe label cuts, sorted `done-*.jsonl`, the `--dump`
retry sleep and size cap). It has no runtime dependencies: the OS interfaces
(IOKit, IOReport, SMC, Mach, NVML, `flock`, `ioctl`, `statfs`) go through
`bun:ffi`, and the xz decoder is written here. `typescript` and `@types/bun`
are development dependencies only.

## Runtime choice

| | Bun 1.3.13 | Node 26 | Deno 2.9 |
|---|---|---|---|
| idle RSS, `setInterval` loop, macOS arm64 | 22 MB | 39 MB | 38 MB |
| idle RSS, Linux x86_64 | (as above, measured on the Mac) | 46 MB | not installed |
| C calls without third-party packages | `bun:ffi` (dlopen, pointers, callbacks) | none (needs a native addon or `ffi-napi`) | `Deno.dlopen` |
| single executable | `bun build --compile` | SEA, experimental, needs postject | `deno compile` |
| test runner | `bun test` | `node:test` | `deno test` |
| TypeScript | runs `.ts` directly | type stripping only | runs `.ts` directly |

Bun was chosen because it runs TypeScript directly, has the lowest idle
memory of the three, and has FFI built in. Node would have needed a native
addon (a third-party dependency and a C++ build) for IOKit, IOReport, NVML
and `flock`. Deno would have worked too, at 16 MB more RSS and with
permission flags on every FFI call site.

Bun's single executable works on Linux: `./build.sh linux` gives one
102 MB file with the runtime inside, which is what gpu-box and nas run. On
this macOS release, `bun build --compile` output is killed at exec by the
code-signature checks (SIGKILL). The Mac install is therefore the 258 KB minified bundle run by a pinned
copy of `bun` (63 MB) in `~/.local/opt/vitals-ts`.

## Compatibility checks

| check | result |
|---|---|
| parity harness (`parity/` from branch parity-audit), full run, Mac: cli, flags (tty and no tty, `--interval 0`), dumps against fake daemons (btop, classic, jobs, fleet), daemon start, info keys, series and live frames, dumps against both real daemons, hostile daemon (125 runs), hostile client (41 probes), stall and recover, no-daemon dump and pty, keys | identical to Zig in every group, except as noted in the next rows |
| hostile client, `q-n65535` (an 11 MB answer) | Zig answered, vitals-ts dropped the client: Bun queues a write without trying the socket, so the 8 MiB unsent-output limit saw the whole answer. Fixed: only output still queued from earlier writes counts |
| hostile client, RSS after the probes | 92 MB to 400 MB (Zig: 15 to 64 MB). An object per bucket cost about 70 bytes; a 200 000-bucket, 15-series answer made 3 million. Fixed with typed arrays per series (`store.Aggs`) |
| hostile client, 100 idle connections | "fail" for Zig and vitals-ts alike: the protocol has no idle timeout, so idle clients lock new ones out |
| keys F1, F2, shift-right | "fail" for Zig and vitals-ts alike (the same key decoding, kept on purpose) |
| `--dump` sweep: btop, classic, jobs and fleet views × local, gpu-box and nas fixtures × privacy 0/1/2 × 6 sizes (16x5 to 200x55) | 180 of 180 byte-identical (clock masked) |
| `vitals-ts --fleet --dump 120x40` against the installed daemons | shows the three vitals-ts daemons (Mac, gpu-box, nas) on port 7787 |
| `import-host-telemetry` of the Mac's host-telemetry archives (raw .htz and .csv, 1m and 15m .htz) | the same output and the same 14 chunk files, byte for byte; a rollup-only import also matches |
| Zig `status`, `export` and TUI against the vitals-ts daemon, and the reverse | work; the same output |
| series names, scales and info keys | identical on the Mac, gpu-box (NVML, RAPL, jobs) and nas (AMD APU, ZFS) |

The daemon adds `impl=vitals-ts` to its info reply, like vitals-rs; the
harness allows extra keys.

## Safety

JavaScript has no integer overflow and no out-of-bounds writes, but its
numbers are doubles, and that is where the port's bugs came from:

- **i64.** Times, WAL deltas and chunk starts are i64 on disk. Plain numbers
  lose precision above 2^53, so the decoders read i64 fields as `bigint`
  (`Reader.i64Big`), saturate with explicit helpers (`satI64`,
  `clamp32`, `saneTimeBig`) and turn them into numbers only once in range.
  Hostile queries with i64 extremes give the same `BadRange` and `TooLarge`
  answers as Zig. Simple-8b and varint decoding have a `BigInt` path for
  values beyond 2^53 and are tested against the Zig encoder's output.
- **Zig's integer parsing.** `std.fmt.parseInt` accepts `+` and `_` and has
  its own error names (`InvalidCharacter`, `Overflow`), which appear in
  messages; `sys.parseIntZ` reimplements it over `bigint`. Number parsing in
  the collectors takes a fast path for plain digits below 2^53.
- **Formatting.** Zig's `{d}` (shortest round-trip digits),
  `{d:N}` (right padding by default) and `bufPrint` overflow (an empty
  string, or `?` in `human()`) are mimicked by hand; the dump sweep caught
  every difference.
- **Strings.** Remote names are bytes. `sys.zdec` decodes them the way
  Zig's screen code does (one U+FFFD per invalid byte, overlongs and
  surrogates rejected), and labels are cut by code points.
- **Async.** The TUI's connection is event-driven; a global waker replaces
  Zig's `poll` loop, and every frame read checks lengths before use.

Fuzzing (`test/fuzz.test.ts`, `FUZZ_ITER` mutations per target, records'
CRCs recomputed after mutation so the decoders see them):

| target | result |
|---|---|
| WAL replay (flip, set, insert and delete bytes in CRC-valid records) | no exceptions escape `recover`; values stay integers |
| chunk files (CRC fixed up) | only `Corrupt` and the store's own errors; no non-finite values |
| job block files (`.vjs`, CRC-valid frames) | `readJobSeries` never throws; averages finite |
| query result frames | decode or `Corrupt` |
| xz archives (Python `lzma` output, mutated) | decode or `XzError` |
| vmstat/arcstats fast parsers vs a line-by-line reference | identical |

A 20 000-iteration campaign (95 million checks, 93 s) passes. Its first
run found one real bug: a CRC-valid WAL header with the start
-504402606713087200 (inside Zig's 2^62 bound) hung recovery for good. A
double cannot hold such a time exactly, so the rollup bucket loop computed
`start + i` equal to `start` and never advanced. The bucket loop now works
on small offsets from the chunk start, and a WAL whose start is beyond
±2^53 (years past 285 million) is dropped the way Zig drops one beyond
2^62. A regression test keeps it fixed; Zig handles the same WAL.

### Zig bugs reproduced

The port found no Zig bugs beyond the existing lists in the other ports'
COMPARISON files. The parity harness reproduced these on main 8ac1005:

1. The Zig TUI dies with SIGPIPE (rc -13) when a daemon closes the
   connection right after accepting it (`close-now` scenarios, 2 of 125
   hostile-daemon runs), and when `--dump --jobs` runs while 64 clients are
   held. vitals-ts survives both (Bun reports EPIPE as a socket error).
2. 100 idle connections lock new clients out (no idle timeout); both
   implementations share it.
3. F1, F2 and shift-arrow escape sequences are read as separate keys.

## What TypeScript made easier

- **Iteration speed.** Bun runs `.ts` directly and bundles in 10 ms; there
  is no compile step between an edit and a run. `tsc` checks the whole
  program in 0.25 s.
- **Strict types caught real bugs.** `noUncheckedIndexedAccess` forced a
  decision at every array read, the place Zig's safety checks would trap.
- **FFI without a C compiler.** `bun:ffi` opened IOKit, IOReport,
  CoreFoundation, the SMC user client and NVML with only TypeScript
  declarations.
- **JSON.** agent-coord's state and the jobs frames use `JSON.parse`.

## What TypeScript made harder

- **Numbers.** Every i64 and u64 needs a decision: `number` if bounded
  below 2^53, `bigint` otherwise, and the two do not mix. `bigint`
  arithmetic is slow, so hot paths avoid it.
- **Bun's networking.** `net.Server.listen` ignores `backlog` (the
  protocol asks for 16). The workaround finds the listening fd after Bun
  binds and calls `listen(fd, 16)` again through FFI. Bun also cannot
  listen on an fd made elsewhere.
- **Writes are queued, not attempted.** Bun's socket `write` does not tell
  how much reached the kernel, which made Zig's "drop a client with 8 MiB
  unsent" rule mismatch (see above).
- **Monotonic time.** `process.hrtime` starts near 0 at process start;
  `monoNs` adds a fixed base so values behave like Zig's `CLOCK_MONOTONIC`
  readings.
- **CF references** are pointers that FFI returns as numbers or bigints
  depending on width; they are kept as `bigint` (`T.u64`) so they never
  round.
- **Garbage collection.** JSC wakes one GC marker thread per core for every
  small collection. With 12 threads this tripled the idle CPU. JSC reads
  `BUN_JSC_numberOfGCMarkers` only from the environment at startup, so the
  launcher and the service files set it to 1.
- **`ru_maxrss` units.** Bun passes the raw value through: bytes on macOS,
  KiB on Linux.
- **Compiled executables on macOS** are SIGKILLed (see above).

## Tool support

- `bun test` (Jest-like, no setup), `tsc` 7 for type checking, `bun build`
  for bundling and single executables, cross-compiled from the Mac for
  Linux x86_64 in 0.1 s.
- No debugger was needed; `VITALS_DEBUG=1` prints stack traces.

## Size and cost

| | Zig | vitals-ts |
|---|---|---|
| source lines (cloc, code only) | 15,638 (with inline tests) | 13,987 src + 520 tests |
| macOS install | 1.05 MB | 258 KB bundle + 63 MB `bun` |
| Linux x86_64 binary | 1.3 MB | 102 MB (runtime included) |

Build times on the Mac (M1 Pro, under load from other agents). The debug
build is the plain bundle, release the minified bundle or the Linux
executable:

| | debug | release |
|---|---|---|
| clean build | 0.01 s | 0.01 s bundle; 0.12 s Linux executable |
| after a one-line edit | 0.01 s | 0.01 s |
| type check (`tsc --noEmit`) | 0.26 s | |
| build directory | `dist/` 113 MB (bundles and a Linux executable); `node_modules` 42 MB (tsc and types) | |

Daemon cost over the same 60 s, both installed daemons side by side (with
`BUN_JSC_numberOfGCMarkers=1`; see the final report for the run):

| host | CPU (vitals-ts / Zig) | RSS (vitals-ts / Zig) |
|---|---|---|
| Mac, M1 Pro | 0.38% / 0.20% | 83 MB / 12 MB |
| gpu-box, NVIDIA + RAPL + jobs | 0.45% / 0.15% | 76 MB / 15 MB |
| nas, AMD APU + ZFS | 0.40% / 0.10% | 127 MB / 32 MB |

Throwaway daemons (empty config) for 60 s after a 20 s warm-up, nas:
1.27% CPU with JSC defaults, 0.35% with one GC marker, Zig 0.08%. gpu-box:
1.33%, 0.47% and 0.13%. Per thread, the default runs spent 0.5% on the
main thread and 0.8% on seven `HeapHelper` threads. `bench-sample` costs
about 2.2 ms per sample on nas against about 1 ms for Zig, `bench-jobs`
0.8 ms per tick against 0.2 ms.

TUI at 120x40 for 60 s: Mac 302 ms CPU (0.50%) and 70 MB against Zig's 25 ms
and 8 MB; gpu-box 1152 ms (1.9%) with JSC defaults and 445 ms (0.74%) with
one GC marker, against Zig's 29 ms and 7 MB. Start-up: 35 ms to `--version`
(Zig 6 ms), 44 ms to the first full frame in a pty (Zig 7 ms).

## Effort

One session (with a context reset midway), the coordinating agent alone, no
sub-agents. Most of the time went to output parity in the TUI: Zig's number
formatting, `bufPrint` overflow behaviour, padding defaults and the btop
layout arithmetic, found by sweeping 180 dumps against the Zig binary on
fake daemons. The daemon and CLI were quick, the FFI collectors medium
(IOReport and the SMC structs need exact layouts), and the tail was spent on
Bun specifics: the listen backlog, queued writes, GC threads and macOS
executables.

## Catch-up to main (d304a77)

The second round followed Zig main from 8ac1005 to d304a77 (branch
ts-catchup): the fix-ups (idle and overflowing clients, 1 MiB requests,
back-pressure at 8 MiB, the command after options, `--dump` size errors,
jobs replies that are not objects, out-of-order import rows, fs label
rules, whole escape sequences, the reconnected state, every address of a
fleet host), the process and sensors collectors with the daemon's `p` and
`n` requests, the new series `fan.N`, `batt.w` and `t.board`, the process
and sensors boxes, privacy rules for owners and command lines, the
fleet's top process, and mouse and touch: SGR mouse modes, `^Z`/`SIGCONT`,
clicks, wheel and drag scrolling, a paged narrow layout, a fleet of up to
256 hosts, `--keys`, `--scroll` and `--no-mouse`. New files:
`src/procs.ts`, `src/sensors.ts`, `src/panels.ts`, `src/args.ts`; tests in
`test/catchup.test.ts`.

| check | result |
|---|---|
| `bun test` (51 tests), Mac and lin-big-omarchy | pass |
| parity harness `--quick`, reference vitals-zig built from d304a77 | identical (or ok) in every group on the Mac and lin-big-omarchy, after the memory fix below. An earlier Linux run differed once in `summary --since 1d`, whose end is "now": the two binaries ran a second apart |
| `--dump` against fake daemons that also answer `p` and `n` (three hosts; sizes 16x5 to 200x55; btop, classic, jobs, fleet; privacy 0 to 2; 18 `--keys` cases; `--scroll` 3 and 40) | Mac 1218 of 1218 byte-identical; lin-big-omarchy 1176 of 1218, the 42 others all fleet: there the local fixture and `gpu-box` report one host name, and which of the two cards is hidden depends on which info frame arrives first (RC3 in parity/REPORT.md, ported as Zig has it). Zig hid it in some runs, vitals-ts in others; run one at a time, both show the same 3 cards 8 times of 8 |
| pty: mouse modes on at start, off before the main screen on `q`, `SIGTERM`, `^Z` and an outside `SIGTSTP`, on again after `SIGCONT`; `--no-mouse` never on | the same as Zig |
| sensors list (`n`) of fresh daemons started together on the Mac | the same 312 rows and labels |

Cost. A process scan with its 60-row answer takes 3.0 ms for 620
processes on the Mac and 8.7 ms for 572 on lin-big-omarchy (scan 5.3 ms,
rows 3.4 ms), with no heap growth over 30 scans: readings live in typed
arrays that grow by doubling, one Map entry per process is updated in
place, `/proc/<pid>/stat` fds stay open between scans, and one read
buffer serves every row. Throwaway daemons (empty config, one GC marker),
60 s after a 20 s warm-up, CPU and RSS:

| | idle | a client asking for `p` and `n` every 2 s |
|---|---|---|
| Mac, vitals-ts | 0.25%, 75 MB | 0.76%, 102 MB |
| Mac, Zig | 0.12%, 13 MB | 0.38%, 14 MB |
| lin-big-omarchy, vitals-ts | 0.55%, 110 MB | 1.12%, 125 MB |
| lin-big-omarchy, Zig | 0.20%, 17 MB | 0.58%, 17 MB |

Over 180 s idle on lin-big-omarchy the new daemon used 0.43% against
0.37% before this round (same RSS). `bench-sample` is 2.03 ms of CPU per
sample against 1.93 ms before; the rest is the daemon loop.

The hostile-client probes grew the Mac daemon from 115 MB to 390 MB
(60 MB to 300 MB before this round; the harness allows 200 MB of growth). An 11 MB answer left
the client's grown output buffer and its garbage until the heap next
grew. A big answer now gets a fresh buffer and a full collection once
written: 60 MB to 235 MB. Handing the buffer itself to the socket
instead was worse (450 MB): the next big answer grew a new one from
4 KiB.

Friction met while porting:

- `bun test` fails a test when a Unix-socket connect is refused, even
  with an `error` listener; the tests connect to a listening socket that
  never answers instead.
- A Bun socket can emit `error` twice; `once("error")` let the second one
  through as an uncaught exception. `Conn.connect` now listens with `on`.
- `setRawMode` turns off `ISIG`, so `^Z` arrives as byte 0x1a: the TUI
  leaves the screen, removes its `SIGTSTP` listener, sends itself
  `SIGTSTP`, and re-enters on `SIGCONT`.
- A `bun build --compile` executable runs as `bun` with `BUN_BE_BUN=1`,
  which ran the tests on Linux hosts without Bun installed, but it cannot
  itself compile (`NoGnuStackSegment`); Linux builds are cross-compiled
  on the Mac.
- `ps -o time=` on Linux has one-second resolution; CPU was read from
  `/proc/<pid>/stat`.
- Matching Zig's fixed buffers means keeping their limits on purpose:
  the status line keeps 512 bytes and cuts a longer message to 509 bytes
  on a character boundary plus "…" (`sys.fmtCut`), as Zig's `fmtCut` does
  since zig-fixes2 (it dropped statuses over 128 bytes before: RC2 in
  parity/REPORT.md, which this port copied until then).

Effort: one session with one context reset, no sub-agents. About half
went to the TUI (keys, mouse, hit areas, paged layout, fleet grid), a
quarter to the collectors and daemon, the rest to the sweeps, the cost
runs and the memory fix.

## zig-fixes2 (bbb632a)

Branch ts-fixes2 copies the rules of "Fixes on branch zig-fixes2" in
parity/REPORT.md:

- The status line keeps 512 bytes; a longer message is cut to its first
  509 bytes on a character boundary plus "…" (`sys.fmtCut`), as are the
  jobs view's "REQUESTER LEASE" line (256 bytes) and privacy-2 sensor
  labels (32 bytes). Until now the port dropped statuses over 128 bytes on
  purpose, as Zig did (RC2).
- The fleet's top process name: 32 characters, then at most 32 bytes on a
  character boundary (RC1 could not overrun here, but the text now matches).
- Fleet duplicates: every host is re-checked in table order after each info
  frame (`markDups`); a hidden host also drops a connect or lookup in
  progress (RC3).
- `App.draw` clears the process and sensor requests before every frame, so
  classic, jobs, fleet, `o` and too-small screens send no `p`/`n` and the
  sort keys do nothing in the classic view.
- The process header without the pid column is laid out as the rows.
- `src/xz.ts` verifies the container as Zig's `xzText` does (block header
  CRC32, reserved bits and sizes; CRC32, CRC64 and SHA-256 block checks; the
  index's count, sizes, padding and CRC32; the footer), reads only the first
  stream, and follows Zig's LZMA2 decoder where a damaged archive could
  decode differently (window since the last dictionary reset, normalization
  after each bit, exact packed sizes, a first LZMA chunk without
  properties). Errors after the stream header are `ReadFailed`. The CRC64
  check no longer uses BigInt: a 20 MB day decodes in 1.8 s instead of 3.1 s.
- CSV columns already grew by `push` (linear memory).

The Zig regression tests are ported in `test/fixes2.test.ts`.

| check | result |
|---|---|
| `bun test` (61 tests), Mac and lin-big-omarchy (compiled binary, `BUN_BE_BUN=1`) | pass |
| `--dump` vs vitals-zig (bbb632a): 252 narrow process-box cases (20–40 columns, btop and classic, three hosts, privacy 0–2), 12 fleets with duplicate hosts, 12 long-status cases (socket paths and host names up to 600 columns) | Mac 276 of 276 identical; lin-big-omarchy 275, the other a clock cut at 20 columns (`##:##:4` against `:5`) |
| the catch-up's 1218-case panel sweep vs vitals-zig (bbb632a), Mac | 1218 identical |
| import vs vitals-zig: every prefix and bit flip of six archives (none, CRC32, CRC64, SHA-256, two multi-block), 4,070 files | identical on the Mac and lin-big-omarchy (3,889 `ReadFailed`) |
| import vs vitals-zig: `testlangs/cpp/tests/compare-import.py` | Mac 200 of 200, lin-big-omarchy 100 of 100 identical |
| `parity/run.sh --quick vitals-zig vitals-ts` | Mac: identical / ok in every row, `flags` identical (`host-unknown` shows the cut status as Zig does); lin-big-omarchy: the same except `cli` 1/26, `summary-abs-json` ending a second later (timing) |

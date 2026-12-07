# vitals-go compared with vitals (Zig), vitals-rs, vitals-odin and vitals-c

vitals-go is a port of the Zig program, started at 783f5bc and brought up to
Zig main after its hardening merge (8b786d5). It keeps the same storage
format, wire protocol, CLI, config file and TUI output. It uses only the Go
standard library. On macOS it needs cgo for IOKit, CoreFoundation, IOReport
and IOHID. On Linux everything is pure Go through `syscall` except NVML, which
needs `dlopen` and therefore cgo.

## Compatibility checks

| check | result |
|---|---|
| `fsck`, `status`, 8 `export` forms, 3 `summary` forms, 5 `jobs` forms, from files, on a copy of the Mac's and of gpu-box's Zig data (`tests/compare-cli.sh`) | byte-identical, same exit codes (the only difference is the `end` field of `summary --json`, which is "now") |
| `recode` of every Zig chunk (20 files, all tiers, Mac and gpu-box) | byte-identical |
| `rebuild-rollups` from Zig raw chunks vs Zig's own 1m/15m files | byte-identical |
| `import-host-telemetry` of a real host-telemetry directory (xz archives + live CSV, all tiers), Zig vs Go | identical output; all 10 chunk files byte-identical; a second import skips the same 7 hours |
| Zig `fsck` vs Go `fsck` on 3000 mutated chunks | identical report (463 decode, 2537 rejected) |
| WAL handoff on one data dir: Go daemon, then Zig, then Go | every sample kept in both directions |
| Zig CLI against the Go daemon over TCP and the Go CLI against the Zig daemon | works; `status` info lines identical to Zig's |
| collector series names, order and info lines vs Zig `bench-sample`/`status` | identical on the Mac (65 series), gpu-box (92) and nas (86) |
| Zig float formatting (`{d}`, `{d:.N}`, f32) on 4000 values printed by Zig 0.17.1 | identical (unit test with the Zig output as test data) |
| TUI `--dump WxH` and `--dump-ansi` vs `vitals-zig`, fake daemons (sane, hostile, truncated directory, no GPU) and real ones, every style, zoom, privacy level, `--jobs`, sizes 30x10 to 160x50 | byte-identical |
| `parity/run.sh --quick vitals-zig vitals-go` (main's harness) | identical in cli, flags, dump (btop, classic, jobs, fleet), daemon info and series, real-daemon dumps, no-daemon and stall checks; see below for the rest |

## Parity harness

`parity/run.sh --quick vitals-zig vitals-go` on the Mac. Remaining
differences, all deliberate:

- `--help` and the unknown-option usage list `--listen` (as vitals-c does).
- `summary --json` differs only in `start`/`end` (the runs are a second apart).
- `len-exactly-1MiB`: a query frame whose length is exactly 1 MiB, the
  documented maximum (`docs/PROTOCOL.md`), is answered by Go; Zig closes the
  connection because its input-buffer check counts the 4-byte header.
- `hostile-daemon`: Zig crashes twice (SIGPIPE, rc -13, when a daemon closes
  the connection during `--dump`); Go is ok.
- `100-idle-conns` fails for both: idle clients can hold all 64 slots.
- The three `keys` checks fail identically for both.

The harness found two Go bugs, both fixed: a query naming one series 65535
times copied the open-hour column per name (RSS 16 MB to 587 MB, now 88 MB
against Zig's 57 MB), and a single answer over 8 MiB dropped the client where
Zig streams it.

## Safety: Zig bugs not copied

From the lists in the other ports' comparisons, all handled in Go:

- Query ranges near the i64 limits (Zig overflows `stop - start`): Go answers
  `E BadRange`; a response that would exceed 16 MiB gets `E TooLarge`.
- Remote `interval=0` or huge values, `--zoom` of 5 or more, scale 0 in a
  chunk next to another scale (Zig divides by zero), chunk start times beyond
  ±2^62 (skipped), WAL `S` deltas that overflow (wrap, as the writer does),
  WAL `H` records with absurd starts (rejected), config floats out of integer
  range (saturate), summaries read in directory order (sorted by name),
  fixed-size path, interface and process buffers (grown as needed), UTF-8
  cut in the middle of a character, and the IOReport/CoreFoundation leaks.

New ones found by this port:

- `collect_macos.zig` keeps the CPU name in a 32-byte buffer, so longer Intel
  brand strings are cut in `cpu=` and `gpu.m0=`.
- Zig never releases the dictionary that IOReport's create-subscription call
  returns, and never cancels the thermal notify token.
- The jobs tracker's `jobOfPid` matches a unit name as any substring of the
  cgroup path, so `a.service` also claims processes of `xa.service`. Go
  requires a whole path component.
- `readJobSeries` (jobs.zig, still on main): a CRC-valid `.vjs` block with a
  start time near 2^61 makes `step = span / 4000` overflow its u32 cast
  (panic); without the cast it would allocate about a billion buckets. Go
  accepts block times only in [0, 2^40).
- A request frame of exactly 1 MiB is refused (see the parity section).
- `import-host-telemetry`: a `#rows` count or delta sum that overflows panics
  (Go returns Corrupt with a checked add), `@intFromFloat` in the value
  conversion panics on huge values (Go saturates), and an archive with
  absurd timestamps makes Zig walk every hour in between (Go jumps to the next
  row's hour) or allocate absurd bucket arrays (Go rejects spans over 2^22
  buckets).

## What Go made easier, and what it made harder

Easier:

- The concurrency model. The daemon is a goroutine per client (reader plus
  writer with a bounded output queue) and one sampling goroutine, guarded by
  two mutexes with a fixed lock order. The race detector checks this in every
  test run; Zig's single poll loop has nothing comparable to check.
- Memory safety came almost free: bounds checks turn a decoder bug into a
  panic, not corruption, and the fuzzers (native `go test -fuzz`) found none.
- `encoding/json`, `net`, `os`, `sort`, `strconv`, `crypto/sha256` and
  `hash/crc32` replaced code Zig keeps in its own modules.
- Built-in tooling: `go vet`, `gofmt`, the race detector and fuzzing need no
  setup; incremental builds take about a second.

Harder:

- Float formatting. `strconv` rounds the exact binary value, as C's printf
  does; Zig's `{d:.N}` rounds the shortest decimal form half-up. The port
  reimplements Zig's rule on top of `strconv.FormatFloat(v, 'e', -1)`, as the
  C port did.
- Zig pads by bytes, `fmt`'s width counts runes, so all padding goes through
  small byte-based helpers.
- cgo. The macOS collector needs IOKit, CoreFoundation and two private
  frameworks; writing it as C in the cgo preamble was simpler than wrapping
  every CF call in Go. cgo also turns cross-compiling into a C toolchain
  problem (solved with `zig cc` as the C compiler for linux/amd64).
- NVML without cgo. A hand-written purego-style `dlopen` needs the runtime's
  internal fakecgo and `cgo_import_dynamic` tricks, which the brief ruled out
  as too close to a third-party module, so NVML uses a ~60-line cgo shim. The
  `CGO_ENABLED=0` Linux build is fully static and simply has no NVIDIA series.
- `golang.org/x/sys` was not used. `syscall` covers everything needed
  (`Statfs`, `Getfsstat`, `Flock`, `Sysctl`, raw `ioctl` for the terminal),
  with a few constants written out per OS.
- No xz in the standard library: the port has its own LZMA2-only decoder
  (`internal/xz`, 750 lines, fuzzed).
- A garbage-collected heap. The daemon allocates little after start-up, so GC
  settings barely matter (below), but the runtime adds a few MiB of RSS over
  C and Rust.

## GC settings

The daemon calls `debug.SetGCPercent(50)` and `debug.SetMemoryLimit(24 MiB)`
unless `GOGC` or `GOMEMLIMIT` are set. Measured on the Mac with two scratch
daemons side by side:

| | GOGC=50, 24 MiB limit | GOGC=100, no limit |
|---|---|---|
| idle, after 3 min, CPU / RSS | 0.17% / 17.4 MiB | 0.15% / 16.2 MiB |
| after three 7-hour raw queries (1.5 MB of CSV each), RSS 30 s later | 19.8 MiB | 21.0 MiB |

The live heap is 1–2 MiB, so at idle the difference is noise; the settings
only trim about 1 MiB after large queries. The rest of the RSS is the Go
runtime, cgo and the macOS frameworks.

## Size and cost

| | Zig | Go |
|---|---|---|
| source lines (cloc) | 16,704 incl. tests | 21,630 incl. tests (Go 20,983, C 649) |
| release binary, macOS arm64 | 1.0 MB | 4.3 MB |
| release binary, Linux x86_64 | 1.3 MB | 4.8 MB (cgo for NVML), 4.7 MB (static, no NVML) |
| clean build, debug / release | about 14 s ReleaseSafe | 4.3 s / 3.6 s |
| rebuild after a one-line edit in `store` (or `tui`), debug / release | | 1.04 s (0.93 s) / 0.46 s (0.37 s) |
| build cache (GOCACHE) per mode | | 83 MB |

Build times are on the M1 Pro with `-p 4`, while other agents kept the load
between 13 and 30.

Daemon cost over the same 60 s, installed daemons running side by side
(final binaries, after several hours of uptime):

| host | CPU Go / Zig / C / Rust | RSS Go / Zig / C / Rust |
|---|---|---|
| Mac, M1 Pro | 0.27% / 0.52% / 0.62% / 0.22% | 24.0 / 20.5 / 17.2 / 11.1 MiB |
| gpu-box, NVIDIA | 0.20% / 0.18% / 0.18% / 0.18% | 22.1 / 15.6 / 12.7 / 13.0 MiB |
| nas, AMD APU + ZFS | 0.10% / 0.07% / 0.08% / 0.10% | 18.2 / 7.1 / 6.1 / 5.7 MiB |

An earlier run, a few minutes after start, gave Go 0.18% / 18.2 MiB on the
Mac (Zig 0.20% / 49.8 MiB), 0.17% / 21.7 MiB on gpu-box and 0.15% / 35.5 MiB
on nas; CPU is within noise of the other implementations, and Go's RSS is
consistently 5 to 11 MiB above C and Rust (runtime, GC headroom, goroutine
stacks).

Go's per-sample work is a little slower than Zig's (gpu-box: 1.4 ms against
0.96 ms, most of it the RAPL helper round trip; Mac: 1.1 ms against 0.56 ms
of CPU), which at a 2 s interval is lost in the noise of the 60 s window.

The TUI attached to the local daemon for 60 s at 120x40: 38 ms of CPU
(0.06% of a core), 15 MiB peak RSS.

## TUI

`--dump WxH` and `--dump-ansi WxH` against a deterministic fake daemon (fixed
series, info and jobs answers), 190 cases over sizes from 16x2 to 200x55,
btop and classic styles, zoom 1–4, privacy 1 and 2, the jobs view and the
fleet: 380 of 380 outputs byte-identical to Zig 783f5bc.

Against the live daemons (Mac, gpu-box, nas; 448 cases, digits and braille
masked because the two processes sample a moment apart): 437 identical and
11 different (live data, so not deterministic; the exact fake-daemon cases
above are the check that counts).

## Tests

`go test ./...` and `go test -race ./...` pass on the Mac and, as
cross-compiled race-enabled test binaries, on gpu-box. Coverage:

- codec: varints, zigzag, Simple-8b, all column modes, 400 random columns,
  20,000 garbage decodes and a native fuzz target (2.7 million runs in 60 s
  under the race detector on gpu-box, no failures);
- store: chunk round trip and CRC, rollups, 15m merges, bucket merges, int128
  averages, the scale-0 rescale, WAL recovery with a torn tail, sealing,
  300 garbage WALs and overflowing WAL deltas and headers;
- daemon: the wire protocol over a Unix socket, hostile ranges, `TooLarge`,
  unknown and truncated requests, a growing directory and the live stream;
- xz: round trips against the `xz` tool at several presets and checks,
  multi-block and concatenated streams, 20,000 mutations and a fuzz target;
- collect, jobs and plug: parsers, fake cgroup trees and a fake Shelly plug;
- the `fuzz-chunks` and `fuzz-wal` commands (3000 mutations each, no crashes).


# Development notes

Rust is now the chosen implementation: it lives at the repository root
and is installed as `bedside`. Here, written before the rename, "vitals-rs" is
today's `bedside`, and "bedside" for the Zig build is today's `vitals-zig`
(frozen in [testlangs/zig](https://github.com/theontho/bedside-testlangs/tree/main/testlangs/zig), with the other ports).

These are measurements and lessons from porting bedside to Rust 1.96.1. They
are meant to compare directly with the [bedside DEV-NOTES](https://github.com/theontho/bedside/blob/24df663/docs/DEV-NOTES.md).

They are a record of the port. bedside is now standalone: it shares the
on-disk format and wire protocol with the frozen ports, but its output is no
longer kept identical to Zig's (numbers, for one, round as Rust's `{:.N}`
does), and the parity harness that compared them is gone
([PARITY.md](PARITY.md) keeps its last results).

The hosts:

| host | hardware | notes |
|---|---|---|
| **gpu-box** | Ryzen 5 5600X, 12 threads, RTX 3090, Arch | Heavily loaded by batch jobs during every measurement: load 11 to 14, about 11 of 12 cores busy. |
| **nas** | Ryzen 5 PRO 5350GE APU, ZFS | Load 11 to 14. |
| **mac** | M1 Pro laptop | Load 6 to 11. |

The Zig figures in this file come from bedside at 9724d45, built here with
`zig build -Drelease` (ReleaseSafe). They were measured at the same time and
on the same hosts as the Rust figures.

## Build

| | mac | gpu-box |
|---|---|---|
| clean debug build (`cargo build`, empty target dir, deps included) | 1.9 s | 2.3 s (4-core lease) |
| incremental debug rebuild after touching `tui/mod.rs` | 0.4 s | — |
| clean release build, shipping profile (fat LTO, 1 codegen unit) | 13.2 s | 4.7 s (4-core lease); 16 s at `-j2`, niced |
| incremental release rebuild after touching `tui/mod.rs` | 13.3 s (fat LTO redoes everything) | — |
| clean release build, cargo's default release profile | 3.9 s | — |
| compiler peak RSS | 510 MB debug, 370 MB release | 275 MiB debug, 249 MiB release |
| Zig, same mac: clean ReleaseSafe build / cross-compile to x86_64-linux | 15.4 s / 13.5 s | |

Notes:

- The debug profile uses `opt-level = 1`; plain `-O0` made the codec and
  fuzz tests slow.
- Peak RSS on mac comes from `/usr/bin/time -l`, which reports the largest
  child, rustc. On gpu-box it comes from `getrusage` of the children.
- CI on GitHub Actions (ubuntu-latest, macos-latest and windows-latest:
  `cargo fmt --check`, test, clippy, release build, collector and daemon
  smoke tests) takes about 1 min 20 s per push. Zig's CI takes about 3 min.

### Binary size

| | mac (arm64) | gpu-box (x86_64 glibc) |
|---|---|---|
| shipping profile: `opt-level=3`, fat LTO, `codegen-units=1`, `panic=abort`, `strip`, overflow checks on | **838 KB** | **1.09 MB** |
| cargo's default release profile (no LTO, 16 CGUs, unwind, not stripped) | 1.29 MB | — |
| debug | 1.5 MB | — |
| bedside (Zig) ReleaseSafe, for comparison | 822 KB | 1.05 MB |

The release profile keeps `overflow-checks = true` on purpose: arithmetic
overflow panics instead of wrapping silently.

## Dependencies

At the port there was one direct dependency and 1 crate in total, plus
vitals-rs itself. Everything is built from source by cargo. Since then the
wire protocol and the client moved into the workspace crates
`bedside-proto` and `bedside-client`, and token authentication (the `net`
feature, through bedside-client's `remote`) added `hmac` 0.13 and `sha2`
0.11 without default features: 12 crates from crates.io in all
(Cargo.lock).

| crate | why | lines of Rust (vendored) |
|---|---|---|
| `libc` 0.2 | System calls and C types: termios, poll, flock, getrusage, clock_gettime, dlopen, madvise, sysctl and the Mach types. std does not expose these. Only the target's modules are compiled. | 133 106 (all platforms) |

Deliberately **not** used, and written by hand instead:

| not used | written by hand instead |
|---|---|
| serde/serde_json | `json.rs`: a 250-line value parser and escaper for agent-coord's `state.json` and the jobs API |
| crc32fast | a const-built table (`codec.rs`) |
| crossterm/ratatui | `tui/term.rs`, about 290 lines: a cell grid with diffed output, the same design as `term.zig` |
| core-foundation and io-kit-sys | `collect/darwin.rs`: hand-declared `extern "C"` and an RAII guard for CF objects |
| nvml-wrapper | `collect/nvml.rs`: dlopen and the 15 functions actually used |
| reqwest/ureq | `plug.rs`: an HTTP/1.0 GET over `TcpStream` |
| clap | `Args::opt` and `flag`, about 15 lines, the same as Zig |

Each of these would have added tens to hundreds of crates, and binary size,
for a few hundred lines saved. The Zig version has zero dependencies; Rust's
std lacks only JSON and the C bindings.

## Code size

As of December 2026 (Zig f6546f1): Rust has 18 889 lines in `src/`,
comments and tests included, of which about 1 950 are `#[cfg(test)]`
modules. Zig has 16 526, of which about 1 210 are `test` blocks. At the
first port (Zig 9724d45) the counts were 12 819 and 10 852.

| area | Rust files | Rust lines | Zig lines |
|---|---|---|---|
| Linux collector: /proc, /sys, NVML, AMD, RAPL client, filesystems | `collect/{linux,parse,nvml,rapl,fs}.rs` | 2 548 | 2 318 (incl. the helper) |
| macOS collector | `collect/{macos,darwin}.rs` | 1 666 | 1 275 |
| storage: codec, chunks, rollups, WAL, query | `codec`, `store`, `db`, `series` | 2 091 | 1 977 |
| daemon, wire protocol, smart plug | `daemon`, `proto`, `plug` | 1 220 | 927 |
| per-job tracking and energy | `jobs`, `energy` | 1 380 | 1 181 |
| TUI: classic, btop-style and fleet views, themes, graphs | `tui/*.rs` | 7 166 | 6 572 |
| CLI reports, import, config, OS helpers, JSON | `report`, `status`, `import`, `main`, `config`, `sys`, `collect/mod`, `json` | 2 818 | 2 276 |

Rust is about 14% longer. Where the extra lines come from:

- More tests: 75 against 56.
- `json.rs` (Zig has `std.json`).
- Explicit `// SAFETY:` comments.
- The rustfmt-style one-field-per-line struct literals that the forks wrote.

Per line, the Rust is denser where iterators replace index loops (reports,
import, rollups). It is longer where Zig's `defer` and error unions are
shorter than an RAII type plus `?`/`map_err`, mostly in the FFI code.

`vitals-rapl`, the privileged RAPL helper, is **not** ported. vitals-rs
speaks its protocol and uses the installed binary, as the brief required.

## Tests

At the port there were 75 unit tests. 72 ran on macOS (plus one ignored
live test), and 69 on Linux (plus 2 ignored live tests). The workspace now
has about 560. Compared with the Zig suite:

- **Added:**
  - WAL records with valid CRCs and wild deltas;
  - an end-to-end `import-host-telemetry` run;
  - the plug's HTTP client against a local server;
  - protocol `R` frame round trip;
  - TUI rendering, including every Zig TUI test: no writes outside a box
    at 21 sizes on Linux and macOS data, boxes that do not move, plan
    tiling, stacked graph colours, loading states, the A → B → A host
    switch, fleet layout and duplicates, privacy levels;
  - Zig-identical number rounding;
  - jobs summary JSON;
  - a live two-sample macOS collector test.
- **Ported:** all the Zig fixtures and cases.

Beyond the unit tests, this was checked against the Zig implementation
(details in [COMPARISON.md](COMPARISON.md#interoperability-verified)):

- byte-identical chunk re-encoding and import;
- both `fsck`s on each other's data;
- identical `summary`, `export` and `jobs` output;
- each TUI against the other's daemon;
- WAL handoff in both directions;
- a fuzz corpus of 3000 chunks fed to both.

The decoders of untrusted bytes are also fuzzed continuously with
cargo-fuzz: see [FUZZING.md](FUZZING.md).

Development commands (not in the usage text):

| command | does |
|---|---|
| `vitals-rs chunk-stats FILE.vch` | bytes and bits per value for each series, and its first column's mode byte |
| `vitals-rs bench-sample [-n N] [--sleep-ms MS]` | collector cost, per phase |
| `vitals-rs bench-jobs [-n N]` | job-tracker tick cost, per phase |
| `vitals-rs recode IN OUT` | decode and re-encode a chunk; reports whether the bytes are identical |
| `vitals-rs fuzz-chunks --from DATA [--out DIR] [-n N] [--seed S]` | mutated chunks with valid CRCs: decoded and queried in-process, optionally written out for any implementation's `fsck` |
| `vitals-rs --dump WxH [--zoom N] [--jobs] [--fleet] [--style S] [--privacy N]` | render one TUI frame to stdout (`--dump-ansi` keeps the colours) |

## Footprint (measured)

CPU is the share of one core over the run, from process CPU time (`ps` on
macOS, `/proc/PID/stat` on Linux). RSS is resident memory. Each run started
a Rust and a Zig daemon side by side, each with an empty config and its own
temp directory, plus each implementation's TUI attached to its own daemon
through a pty.

| | run | Rust CPU | Zig CPU | Rust RSS | Zig RSS |
|---|---|---|---|---|---|
| daemon, gpu-box, 1 s, job tracking on (5 live jobs) | 15 min | **0.15%** | 0.16% | 13.4 MB (4.5 MB anon) | 13.2 MB (5.0 MB anon) |
| daemon, nas, 1 s | 15 min | **0.094%** | 0.093% | 30.3 MB (22.8 MB anon) | 31.2 MB (23.9 MB anon) |
| daemon, mac, 2 s | 12 min | **0.083%** | 0.085% | 11.3 MB | 11.2 MB |
| TUI on its daemon, gpu-box | 15 min | 0.032% | 0.024% | 4.0 MB | 3.4 MB |
| TUI on its daemon, nas | 15 min | 0.029% | 0.023% | 3.8 MB | 3.6 MB |
| TUI on its daemon, mac | 12 min | 0.011% | 0.008% | 6.5 MB | 6.5 MB |

Linux CPU figures come from `/proc` ticks (10 ms). Over 900 s, one tick is
about 0.001%, so differences under 0.01% are noise. Both implementations
land on the brief's targets: about 0.1% and about 12 MB for the gpu-box
daemon, 0.17% or better on mac, and 0.03% and 3 MB for the TUI. The one
exception is the gpu-box job tracker, which costs about 0.05% on top in
both. The TUI in Rust takes a few hundredths of a percent more CPU than
Zig's; its per-frame path allocates one `Vec` per received frame, which is
the obvious thing to remove.

December 2026, after the second round (Zig f6546f1), with both daemons
installed as services side by side on each host (Zig on 7777, Rust on
7778), sampled over the same 5 minutes:

| daemon | Rust CPU | Zig CPU | Rust RSS | Zig RSS |
|---|---|---|---|---|
| mac, 2 s | 0.18% | 0.22% | 12.5 MB | 28.6 MB |
| gpu-box, 1 s, job tracking, loaded by batch jobs | 0.19% | 0.19% | 12.5 MB | 13.4 MB |
| nas, 1 s | 0.09% | 0.10% | 30.8 MB | 30.9 MB |

The Rust daemons had been running for a few minutes, the Zig ones for
days, so the mac RSS difference is not like-for-like (long-running
caches and heap growth). CPU is the same within noise.

On nas both daemons hold about 23 MB of anonymous memory, against about
4 MB on gpu-box. The cause is the same in both implementations and was not
investigated further; it is probably the amdgpu/DRM side of `gpu_metrics`
reading.

Windows 11, December 2026, in a 6-core VM (16 GB) on gpu-box's Ryzen, from
process cycle counts (`QueryProcessCycleTime`; Windows charges process times
a whole 15.6 ms tick at a time, too coarse for these figures):

| | CPU | memory |
|---|---|---|
| daemon, 1 s, idle (20 s) | 0.063% | 8.5 MB working set, 2.3 MB private, 5 threads |
| daemon with a TUI attached | 0.078% | 10.4 MB working set, 4.4 MB private |
| TUI on it, through ssh (ConPTY) | 0.039% | 8.7 MB working set |

Parts (`cargo test -- --ignored --nocapture call_costs windows_proc_costs
connection_costs` in a Windows build): a sample is about 0.3 ms of CPU, the
system process list (read every 5 s) about 0.3 ms with 105 processes and
1.9 ms on a busy guest, a `P` answer (top 40) 18 µs. A connection over the
named pipe (connect, request, 2 KB answer, close) is 1.7 ms of CPU for both
ends together, most of it the loopback socket pair (0.3 ms each end) and
the two copy threads (0.09 ms each) of each end's bridge; a request and
answer on an open connection 0.09 ms of CPU and 0.65 ms of wall time.
Starting `bedside.exe` dominates a CLI call: 18 to 24 ms for `status`.

Per-sample collection cost (`bench-sample -n 20`, 100 ms apart):

| | Rust wall / CPU | Zig wall / CPU |
|---|---|---|
| gpu-box (74 series; NVML is about 230 µs of it) | 656–699 / 551–575 µs | 615–764 / 514–567 µs |
| nas (72 series; AMD `gpu_metrics` is about 420 µs) | 1108 / 850 µs | 968 / 823 µs |
| mac (50 series; IOReport amortized) | 456–780 µs CPU | 333–602 µs CPU |

Job-tracker tick, gpu-box (`bench-jobs -n 15`, 5 live jobs): Rust 1.29 ms
per 2 s tick, Zig 1.47 ms. NVML per-process queries dominate both.

Per-process GPU reads for jobs on other GPUs (2026-12-11, release builds,
thread CPU time per read; a read runs every 10 s and only while a job is
alive, so with no job it costs nothing):

| | per read | per second |
|---|---|---|
| nas, DRM fdinfo, 2 small jobs (5 processes, one DRM fd) | 22–50 µs | ≤ 5 µs |
| nas, the same plus a 102-process GPU job, steady | 0.48–0.54 ms | ~50 µs |
| nas, first read of those 102 processes (fd tables listed once) | 3.3 ms | once |
| mac, Apple GPU user clients (94 clients, one GPU job) | 0.64–0.69 ms | ~65 µs |

The DRM read costs one `stat` of `/proc/PID/fd` per job process (its
st_size is the fd count on Linux 6.2+; the fd table is listed again only
when that changes) plus one fdinfo read per DRM fd. Hosts whose only DRM
devices are NVIDIA's (gpu-box) skip it entirely. The Apple GPU read is one
registry lookup per user client (`IOUserClientCreator`) and the `AppUsage`
of job processes only.

The daemon's own "avg µs/sample" at shutdown is wall time per tick on a
loaded host. It includes preemption, so it is not a CPU figure: Rust 4.7 ms
vs Zig 4.3 ms on gpu-box, 1.56 vs 1.60 ms on nas, 7.7 vs 5.0 ms on mac.
The mac gap was not investigated; process CPU time is the same, as the
table shows.

## Storage size

A Rust daemon and a Zig daemon ran side by side on the same host, each
sampling the same machine at the same rate. The sizes below are the sealed
**full** hour 18:00–19:00 on 2026-12-06, every slot present:

| | Rust | Zig | difference |
|---|---|---|---|
| gpu-box raw hour, 62 series × 3600 slots | 129 912 B | 129 788 B | +0.10% |
| mac raw hour, 50 series × 1800 slots | 55 272 B | 55 238 B | +0.06% |
| **gpu-box raw per day** | **3.12 MB** | 3.11 MB | |
| **mac raw per day** | **1.33 MB** | 1.33 MB | |
| gpu-box 1m tier per day (scaled from 86 buckets: 18 889 B / 18 880 B) | ≈316 KB | ≈316 KB | |
| mac 1m tier per day (scaled from 85 buckets: 12 620 B / 12 635 B) | ≈214 KB | ≈214 KB | |

Why the bytes differ by a fraction of a percent:

- The encoders are identical: `recode` of every Zig chunk gives the same
  bytes, and both importers write identical files from the same input.
- The difference is in the *values*. Each daemon samples at its own instant
  within the same second, and on a loaded box rates such as disk and network
  traffic and `forks` differ between those two reads. Noisy series take 8 to
  15 bits per value, so small differences in noise give small differences
  in size, in both directions: the partial 17:00 hour on gpu-box came out
  64 621 B for Rust against 64 643 B for Zig.

The gpu-box daemons in this run registered 62 series at start (no `c.N` until
the first stat parse, and fewer devices than the 74 of `bench-sample`). The
Zig DEV-NOTES figure of about 3.3 MB/day was for 74 series, so it is
consistent. The projection for the tiers matches the Zig notes, because the
format is the same.

## Bugs found while writing vitals-rs, and how

In the Rust code:

- **`mono_ns()` started at 1 s instead of at boot.** Periodic work keyed on
  "last run at 0" was therefore not due on the first sample, so the slow
  NVML fields (`g0.pl`, `g0.fan`, `g0.ps`) came out empty at first. Found on
  gpu-box by the Linux port's live test, comparing against
  `vitals-zig bench-sample`. Fix: `mono_ns` reads `CLOCK_MONOTONIC`, as Zig
  does.
- **Coverage printed as `-0.0%`.** `Iterator::sum` over an empty iterator
  of `f64` returns −0.0 (IEEE: the identity for addition is −0.0). Found by
  diffing `summary` output against Zig's on the fuzz corpus. Fix: fold from
  `+0.0`.
- **The plug's HTTP request was split across TCP segments.** An unbuffered
  `write!` to a `TcpStream` issues one `write(2)` per format piece; the test
  server read only the first one. Found by an intermittent test failure.
  Fix: format into a `String` and call `write_all` once. A strict embedded
  HTTP server on a real plug could have failed the same way.
- **Chunks with a non-UTF-8 series name were rejected as corrupt.** Rust's
  `&str` forced a decision that Zig never made. Found because the fuzz
  corpus produced two files where the two `fsck`s disagreed. Fix: lossy
  decoding. FORMAT.md now says readers should be lenient
  ([theontho/bedside#1](https://github.com/theontho/bedside/pull/1)).
- **`fsck` output differed** on corrupt chunks with mismatched headers: Zig
  reports the header mismatch and then CORRUPT. Found the same way. Fixed
  for identical output.
- **zsh does not split words in `$A`**, so an early interop comparison
  silently used default paths and appeared to show a large difference.
  This was a test-harness problem, not a bug in vitals-rs.

In the Zig code: see [COMPARISON.md](COMPARISON.md#zig-bugs-found-while-porting).
Two of those bugs are integer-overflow panics on corrupt but CRC-valid
input, and one is the prefill bug fixed upstream in 9724d45.

There were no panics or crashes on the test hosts.

## Toolchain and API friction

- **Borrow checker vs. "context passing".** The Zig `Db` holds a pointer
  to the `Registry` that the collector also mutates. In Rust that would be
  `Rc<RefCell<…>>` or a lifetime knot. Passing `&Registry` / `&mut Registry`
  into each call was simpler and made the data flow explicit; it took one
  redesign before any code was written.
- **Self-borrows in the daemon loop.** Code like
  `self.handle(i, …, &mut self.clients[i].out)` is rejected.
  `std::mem::take` the buffer, then put it back. This is idiomatic but
  noisy.
- **`OpenOptions` cannot combine `append` and `truncate`.** The WAL is
  opened with append and then `set_len(0)`.
- **Edition 2024:** `extern` blocks must be `unsafe extern`; let-chains
  (`if let … && …`) are stable and shortened several parsers; `std::env`
  setters are `unsafe`, but they are not used.
- **rustfmt:** `cargo fmt` is the standard and CI runs `cargo fmt
  --check`. `rustfmt.toml` keeps the code's wide lines (`max_width = 160`,
  `use_small_heuristics = "Max"`); with rustfmt's defaults the first run
  rewrote 57 files (+14k lines), with this config 50 files (+1.1k/-0.6k).
  The mechanical reformat is listed in `.git-blame-ignore-revs`
  (`git config blame.ignoreRevsFile .git-blame-ignore-revs`).
- **Cross-compiling.** Zig cross-compiles to Linux from the Mac with no
  setup. Rust needs a target toolchain and a linker (for example
  `cargo-zigbuild`), so the Linux binaries were built on gpu-box instead.
- **macOS FFI.** No `-sys` crates were used. Declaring CoreFoundation,
  IOKit, IOReport (via dlsym) and Mach by hand took about as much code as
  in Zig. Zig's `@cImport` was not used there either; the Zig version also
  declares these by hand. Rust adds `unsafe` at each call and RAII guards
  for CF objects.
- **Stability:** no toolchain churn was hit. Only 1.96.1 was tested. The
  declared MSRV is 1.88, the first release with let-chains in edition 2024.
  Zig hit about 15 std API breaks moving to 0.17 (see the Zig DEV-NOTES).

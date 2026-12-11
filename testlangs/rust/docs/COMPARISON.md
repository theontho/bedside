# vitals (Zig) vs vitals-rs (Rust)

> **This copy is frozen.** It is `docs/COMPARISON.md` as it stood at commit
> a2ba840 (8 December 2026), the last commit in which the Rust program at the
> repository root still spoke the protocol the ports speak (protocol 1). The
> next commit, 6cdc235, added TCP authentication (protocol 2), and the root
> crate has since been renamed `bedside` and kept moving. The code in this
> directory is that a2ba840 source, so the shootout can measure Rust on the
> same terms as the other ports; see [../README.md](../README.md) for what
> was changed since (the name, and the leveling fixes shared by every port).
> The numbers below were measured on the a2ba840 code, before those changes.
>
> History of the Rust implementation, from git: it was written as
> `vitals-rs` in its own repository by reading the Zig program (Zig snapshot
> 24df663, then f6546f1 and the catch-up rounds below), and brought in under
> `rust/` with its history by 5a56068 (6 December 2026). It won the shootout
> ([docs/SHOOTOUT.md](../../../docs/SHOOTOUT.md)); a3a96b4 renamed it to
> `vitals` with the `vitals` defaults, 77d7aeb moved it to the repository
> root (this file moved from `rust/docs/` to `docs/`), and a2ba840 added
> the v0.1.0 release workflow. In the text below, written before the rename,
> "vitals-rs" is this program and "vitals" for the Zig build is today's
> `vitals-zig` (in [testlangs/zig](../../zig/)).

This compares two implementations of the same program, written from the same
spec: the same features, on-disk format and wire protocol. The Zig version
was written first. The Rust port was written by reading it. Both were written
by Claude, so neither got a human expert's idioms; treat the "effort" rows as
indicative only.

- Zig snapshot: [theontho/vitals@24df663](https://github.com/theontho/vitals/commit/24df663),
  plus the TUI fixes from 9724d45, for the first port. The second round
  ported everything up to [f6546f1](https://github.com/theontho/vitals/commit/f6546f1):
  new collectors, the btop-style and fleet views, the host cache,
  reconnecting and privacy levels. The "December 2026" rows below are
  measured at that point. The third round (the "catch-up" rows) follows
  vitals `main` after the zig-fixes, zig-panels and zig-mouse merges:
  process and sensors boxes, mouse and touch, scrolling pages and fleet.
- Rust: this repository.

Hosts:

- **mac:** an M1 Pro laptop.
- **gpu-box:** a Ryzen 5 5600X with an RTX 3090, Arch, usually loaded by
  batch jobs.
- **nas:** a Ryzen 5 PRO 5350GE APU with ZFS.

## Headline

| | vitals (Zig 0.17.1) | vitals-rs (Rust 1.96.1) |
|---|---|---|
| lines of code (`src/`, with tests) | 10 852 | 12 819 |
| unit tests | 33 | 50 |
| third-party dependencies | 0 | 1 (`libc`) |
| `unsafe` blocks | n/a (no such keyword) | 97, all at the C boundary (64 of them macOS frameworks) |
| clean release build, mac | 15.4 s (ReleaseSafe) | 13.2 s (fat LTO), 3.9 s (no LTO) |
| clean debug build, mac | 6.9 s | 1.9 s |
| compiler peak RSS | 160–330 MB | 250–510 MB |
| release binary, mac / Linux x86_64 | 822 KB / 1.05 MB | 838 KB / 1.09 MB |
| daemon CPU, gpu-box (1 s, job tracking) | 0.16% | 0.15% |
| daemon CPU, nas (1 s) | 0.093% | 0.094% |
| daemon CPU, mac (2 s) | 0.085% | 0.083% |
| daemon RSS, gpu-box / mac | 13.2 / 11.2 MB | 13.4 / 11.3 MB |
| December 2026 (f6546f1): release binary, mac / Linux x86_64 | 1.02 MB / 1.28 MB | 1.05 MB / 1.41 MB |
| December 2026: installed daemon CPU, mac / gpu-box / nas (5 min) | 0.22% / 0.19% / 0.10% | 0.18% / 0.19% / 0.09% |
| December 2026: installed daemon RSS, mac / gpu-box / nas | 28.6 / 13.4 / 30.9 MB | 12.5 / 12.5 / 30.8 MB |
| catch-up (main, process and sensors boxes, mouse): release binary, mac / Linux x86_64 | 1.42 MB / 1.76 MB | 1.20 MB / 1.64 MB |
| catch-up: idle daemon CPU, mac / gpu-box / nas (10 min; before → after) | 0.17% → 0.73% (serving other clients during the second window) / 0.30% → 0.25% / 0.087% → 0.090% | 0.15% → 0.16% / 0.27% → 0.24% / 0.088% → 0.092% |
| catch-up: idle daemon RSS, same hosts (after) | 21.6 / 16.5 / 8.4 MB | 13.2 / 12.8 / 6.2 MB |
| catch-up: daemon while a TUI shows the process and sensors boxes (5 min), CPU / RSS, mac / gpu-box / nas | 0.61% / 21.6 MB, 1.46% / 18.8 MB, 0.30% / 7.1 MB | 0.61% / 13.4 MB, 1.53% / 16.1 MB, 0.31% / 7.0 MB |
| catch-up: lines of Rust (`src/`, with tests), unit tests, `unsafe` blocks | | 25 705, 140, 161 |
| TUI on its daemon, CPU / RSS, gpu-box | 0.024% / 3.4 MB | 0.032% / 4.0 MB |
| per-sample cost, gpu-box (CPU) | 514–567 µs | 551–575 µs |
| raw storage per day, gpu-box / mac (same hour, side by side) | 3.11 / 1.33 MB | 3.12 / 1.33 MB |
| chunk bytes for the same values | — | byte-identical |
| panics found by fuzzing (chunk decoder) | 0 in 200 000 | 0 in 200 000 |
| panics found on corrupt WAL / import input | 2 (integer overflow) | 0 |
| agent effort to write it | about 284 tool calls, 1 h 56 min, 124k subagent tokens | see below |

Both implementations meet the footprint targets, and they are
indistinguishable in CPU, memory and storage. Zig ran all measurements at
9724d45, built ReleaseSafe; the Rust release profile keeps overflow checks
on.

Effort for vitals-rs: about 280 tool calls in total (about 140 in the
coordinating session, about 140 across three parallel forks for the macOS
collector, the TUI and the Linux collector with jobs) and about 525k
subagent tokens. It took about 2 hours of wall time, including an
hour-long wait for sealed full-hour chunks. A port with a working reference
and a spec is not a fair comparison with writing the original: the hard
design decisions had already been made.

## Interoperability (verified)

| check | result |
|---|---|
| Rust `recode` of every Zig chunk on mac (raw, 1m, 15m) | byte-identical |
| `import-host-telemetry` of the same synthetic archives (raw CSV + 1m `.htz`) by both | all 8 chunk files byte-identical (raw, rollups, merged buckets) |
| `vitals-zig fsck` on Rust-written data | all OK |
| `summary`, `summary --json`, `export --wall`, `jobs` from files, Zig vs Rust on the same data | identical output |
| Zig `status`, `export` and TUI `--dump` against a Rust daemon | works; `export` identical to the Rust client |
| Rust TUI `--dump` against a Zig daemon (120x40, 80x30, 60x50, zoom 1 and 2, jobs view) | identical to the Zig TUI, except the program name in "too small" |
| WAL handoff: Rust daemon stopped, Zig daemon started on the same data, then back to Rust | every sample is preserved both ways |
| 3000 mutated chunks with valid CRCs, run through both `fsck`s | identical reports |
| `export` over those mutated chunks | identical bodies |

## Memory safety

### `unsafe` in vitals-rs

118 `unsafe { }` blocks in 18 889 lines (97 in 12 819 at the first port),
all at the C boundary:

| where | blocks | for |
|---|---|---|
| `collect/macos.rs`, `collect/darwin.rs` | 70 | Mach host statistics, `sysctl`, libproc process list, IOKit registry walks, the IOReport sample/delta API and IOHID sensor reads (both via `dlsym`, since they are private frameworks), CoreFoundation create/get/release, `getifaddrs`. 25 more `unsafe extern` / `unsafe fn` items are the declarations themselves, plus one `unsafe impl Send` for the collector. |
| `tui/term.rs`, `tui/mod.rs`, `main.rs` | 11 | termios raw mode, `ioctl(TIOCGWINSZ)`, `sigaction` for SIGWINCH/SIGTERM, and a `write(2)` from the handler to the wake socket; `poll`, unbuffered `read`, `getrusage`, `isatty` |
| `tui/fleet.rs` | 4 | non-blocking `connect(2)` with hand-built `sockaddr_in`/`sockaddr_in6`, `getsockopt(SO_ERROR)`, adopting the connected fd as a `TcpStream` |
| `collect/fs.rs` | 4 | `statfs`, `getfsstat` |
| `collect/nvml.rs` | 7 | `dlopen`/`dlsym` and the function-pointer casts, NVML device, process and utilization queries, `madvise(MADV_PAGEOUT)` on NVML's init memory |
| `sys.rs` | 13 | `clock_gettime`, `localtime_r`, `mktime`, `gethostname`, `getifaddrs` walk |
| `daemon.rs` | 3 | `flock`, `signal`, `poll` over listeners and clients |
| `collect/rapl.rs` | 2 | `poll` with the helper timeout, `kill(SIGTERM)` to the helper |
| `status.rs`, `proto.rs`, `config.rs` | 4 | `getrusage`, `poll`, `getuid` |

Zig has no `unsafe` keyword, so there is no equivalent count. Every
`extern` call, `@ptrCast` and `@intToPtr` in Zig is the same kind of
trust-me code, but it is not marked or grep-able as a class.

Each block has a `// SAFETY:` comment. The rest of the program has none: the
codec, the chunk store, rollups, the WAL, the protocol, the job tracker's
logic, reports, import and the TUI's drawing are all safe Rust. That code
handles untrusted bytes from disk and the network.

### What each language catches

Zig's ReleaseSafe mode keeps run-time checks: bounds, integer overflow,
`@intFromFloat` range, null unwrap, and union tags. A failed check is a
*panic*, which means the daemon dies and restarts. Rust's release profile here
also keeps `overflow-checks = true`, so the run-time checks are about the
same. The difference is at compile time:

| bug class | Zig (ReleaseSafe) | Rust |
|---|---|---|
| out-of-bounds index | run-time panic | run-time panic, or ruled out by iterators |
| integer overflow | run-time panic | run-time panic (`overflow-checks = true`); `wrapping_`, `saturating_` and `checked_` make the intent explicit |
| float to int out of range (`@intFromFloat`) | **run-time panic** | `as` saturates, with no panic and no UB |
| use-after-free, double free, dangling slices into freed arenas | **not detected** (GPA in debug only) | ruled out at compile time by ownership and borrowing |
| data race (plug thread vs sampler) | not detected | ruled out at compile time (`Send`/`Sync`, atomics) |
| leaked CF object / fd | not detected | RAII guards (`Drop`) release them |
| forgetting to handle an error | compile error (`try`, error unions) | compile error (`Result`, `#[must_use]`) |
| uninitialized memory (`undefined`) | allowed; only a debug-mode fill | not expressible in safe Rust |
| invalid UTF-8 in a `str` | no `str` type; bytes everywhere | must be handled at the boundary (see the bug below) |

### Zig bugs found while porting

| # | bug | class | found by | would Rust catch it? |
|---|---|---|---|---|
| 1 | **WAL replay panics on a CRC-valid record with wild deltas.** `prev.items[i] += codec.unzigzag(x - 1)` (db.zig) overflows i64. The daemon then cannot start until the WAL is deleted. | integer overflow, from corrupt input | a Rust test written for the port; reproduced in Zig with the same record ("panic: integer overflow", db.zig:266) | Rust panics too, with overflow checks on. vitals-rs uses `wrapping_add` because the type system made the question visible when writing it. Neither language prevents this class; each turns it into a clean panic instead of UB. |
| 2 | **`import-host-telemetry` panics on an archive whose delta column overflows.** `prev += parseInt(...)` in `parseTable`. | integer overflow, from corrupt input | a crafted `.htz` run through both importers | same as #1. vitals-rs uses `checked_add` and reports the file as `Corrupt`. |
| 3 | **TUI prefill dropped the series directory** (fixed upstream in 9724d45). `proto.Conn.await` discards frames of other types, so a `D` frame that arrived during the wait was lost and GPU/network history was missing at startup. | logic / protocol state | user report, fixed upstream, mirrored here | No. It is a logic bug. The Rust `await_frame` has the same discard semantics; the port's prefill applies D/I/J while waiting, as the fix does. |
| 4 | `cpuPanel` computes `nc - cores.e`, which wraps below zero and panics if a daemon reports more E cores than cores. | integer underflow, from remote input | reading the code during the TUI port | Rust would panic the same way on `usize` underflow. The port avoids the subtraction. |
| 5 | `@intFromFloat` on the `interval`, `cores.e` and threshold info values panics on out-of-range values from a remote daemon. | float-to-int range | reading the code | **Yes**: `as` saturates. |
| 6 | macOS collector leaks CFStrings (in `isVirtual` on each disk scan, `initTemps`, `initIOReport`) and never releases the IOReport subscription. | resource leak | reading the code during the port | **Mostly**: CF objects are wrapped in an RAII guard. A forgotten guard would still leak, so this is not a guarantee. |
| 7 | macOS `last_scan` starts at 0, so the first sample re-runs the interface and disk scan that `init` just did. | logic (wasted ~1 ms) | `bench-sample` profile | No. |
| 8 | Network scan on macOS uses a fixed 64 KiB `sysctl` buffer; if it is too small, every network series silently disappears. | fixed-size buffer | reading the code | Partly: idiomatic Rust uses a `Vec` sized by the first `sysctl` call, so the fixed size would not be written in the first place. |
| 9 | Spec drift: FORMAT.md said temp files are `name.tmp`; the code writes `.tmp-name`. | docs | porting `write_atomic` | n/a. Fixed in [theontho/vitals#1](https://github.com/theontho/vitals/pull/1). |

Zig fixed 1, 2 and 4 to 8 in [ef10977](https://github.com/theontho/vitals/commit/ef10977).

Found in the second round (December 2026). Zig fixed 12, 13 and 14 in
[c4cb885](https://github.com/theontho/vitals/commit/c4cb885) and 10 and 11 in
[9a7fb82](https://github.com/theontho/vitals/commit/9a7fb82); vitals-rs
follows both:

| # | bug | class | found by | would Rust catch it? |
|---|---|---|---|---|
| 10 | `fs.zig` labels a filesystem by the last path component, so two mounts such as `/mnt/a/data` and `/mnt/b/data` get the same series name and duplicate info lines. | logic | porting the collector | No. Both now lengthen clashing labels (`a-data`, `b-data`). |
| 11 | `fs.zig` copies mount points and keys into 96-byte buffers. `addDisk` silently stops past 96 bytes, and `listMac` keeps at most 48 mounts. | fixed-size buffer | porting the collector | Partly: idiomatic Rust uses `String`/`Vec`, so the limits would not be written. Both now count mounts first and keep paths up to 1024 bytes. |
| 12 | macOS: if the SMC `PSTR` key exists but reading it fails, `p.sys` disappears. The battery-based fallback is used only when the key is absent. | logic | porting the collector | No. |
| 13 | At privacy level 1, the "connecting to …" and "still waiting for data from …" loading messages still show the real host name (`loadingMsg` uses `hosts[i].name`, not the masked name). | privacy leak | porting f6546f1 | No. vitals-rs masked them from the start; Zig does now too. |
| 14 | README: "Terminals smaller than 40×24 fall back to classic." The code draws the btop view down to 16×2 (`btop.fits`). | docs | porting the layouts | n/a. |

Found in the third round (catch-up to `main`):

| # | bug | class | found by | would Rust catch it? |
|---|---|---|---|---|
| 15 | `fleet.zig` `onTop` cuts the busiest process's name with `tui.ucut(name, 32)`, which counts **code points**, then copies that many **bytes** into the 32-byte `top_name`. Zig's own daemon caps names at 32 bytes, but any other daemon (a port, or a hostile one over TCP) can send a longer multi-byte name: 20 × `Ä` (40 bytes) kills the installed Zig TUI's fleet view with `panic: index out of bounds: index 40, len 32` (reproduced with a fake daemon); vitals-rs shows the fleet normally. | buffer overflow, from remote input | porting `onTop` (the Rust `String` made the byte/char distinction explicit) | **Yes**: slicing a `String` is bounds-checked and the port uses `ucut` into an owned `String`. |
| 16 | `setStatus` formats into a 128-byte buffer and drops the whole message when it does not fit (`bufPrint(...) catch ""`), so "cannot connect to …" disappears for a long address (the harness's `host-unknown` difference, Z6). | fixed-size buffer | the harness difference, traced while porting | Partly: idiomatic Rust formats into a `String`. |
| 17 | Fleet duplicate detection depends on arrival order: `markDup` checks a host only when its own info arrives, against hosts listed before it, so if the later entry answers first the machine shows twice. | logic / race | 54 of 3162 dump comparisons under load | No. vitals-rs happened to re-check all hosts after each frame. |

### Bugs in the Rust port, and how they were found

See [DEV-NOTES.md](DEV-NOTES.md#bugs-found-while-writing-vitals-rs-and-how).
In short:

- **Three logic bugs that neither language would catch:** a monotonic-clock
  origin, an `f64` `sum()` of an empty iterator giving −0.0, and an HTTP
  request split across `write(2)` calls.
- **One case where Rust's types forced a decision Zig never made:** non-UTF-8
  names. The first decision, rejecting the chunk, was the wrong one.
- **No memory-safety bugs, and no panics on any host.** Both statements hold
  for the Zig version too. In a program this size, written carefully,
  neither language's safety story was tested by an actual memory error.

### Fuzzing

Each fuzzer takes real chunks (raw, 1m and 15m from the mac), applies 1 to
8 random edits, and **recomputes the CRC** so that the decoder, not the
checksum, has to cope. The edits are bit flips, random or boundary bytes,
insertions, deletions, and runs of bytes ≥ 0x80 that make long varints and
huge counts.

| fuzz pass | Zig (ReleaseSafe) | Rust (release, overflow checks on) |
|---|---|---|
| in-process chunk decode, 200 000 mutations (seed 7) | 10 554 decoded, 189 446 rejected, **0 panics** | 12 752 decoded, 187 248 rejected, **0 panics** |
| 3 000 mutated chunks written as a data directory, then `fsck` | identical report from both; **0 crashes** | |
| `export --wall` over that corpus, 4 time ranges | identical output bodies; **0 crashes** | |
| random-bytes column decode (unit tests) | 5 000 iterations, 0 panics | 20 000 iterations, 0 panics |
| random-bytes WAL replay (unit tests) | 50 iterations, 0 panics | 200 iterations, 0 panics |
| **CRC-valid WAL records with overflowing deltas** | **panic: integer overflow** (db.zig:266) | handled (`wrapping_add`) |
| **host-telemetry archive whose delta column overflows i64** | **panic: integer overflow** (`import.parseTable`) | rejected as `Corrupt` (`checked_add`) |
| OOM | none: both cap slots at 2^20 and frame lengths before allocating | none |

The decoded counts differ for two reasons. The mutations come from different
PRNGs. Also, Zig accepts names that are not valid UTF-8, while Rust replaces
the invalid bytes; it no longer rejects the chunk.

Both decoders survived the chunk fuzzing; the codec was designed with
bounds and overflow checks in both. The two panics are in code that reads
*other* inputs: the WAL and the import archives. There the Zig code used
plain `+=` on values from disk. The Rust port uses `wrapping_add` and
`checked_add` at the same two spots. That was not because the compiler
required it (it would have panicked too, with overflow checks on). The port
was a second, adversarial read of the code, and Rust's explicit arithmetic
methods make the question "what if this overflows?" hard to skip.

## C interop

| | Zig | Rust |
|---|---|---|
| declaring C functions | `extern "c" fn` / `extern fn` with Zig types; `@cImport` exists but was not used (framework headers are heavy) | `unsafe extern "C" { … }` with `libc` types; `bindgen` exists but was not used |
| libc | `std.c`, part of std; it changes between releases | the `libc` crate: stable for years, covers Mach, BSD and Linux constants (`RTM_IFINFO2`, `NET_RT_IFLIST2`, `MADV_PAGEOUT`) |
| dlopen/dlsym of NVML and IOReport | `std.DynLib`, or `dlsym` plus `@ptrCast(@alignCast(...))` | `libc::dlsym` plus `transmute` to a typed `extern "C" fn`, wrapped in a size-checked generic helper |
| ownership of C objects (CFRelease, fds) | `defer`/`errdefer` at each call site; easy to forget (the Zig version leaks some CFStrings) | an RAII guard type with `Drop`; release happens on every path, including early returns |
| structs with C layout | `extern struct` | `#[repr(C)] struct` |
| cross-compiling C-linking code | built in: `zig build release` targets x86_64-linux-gnu from the Mac with no setup | needs a target toolchain and linker; Linux binaries were built on gpu-box |
| thread safety of C handles | not tracked | `Nvml` holds raw pointers, so it is `!Send` until you assert otherwise; the macOS collector needed one `unsafe impl Send` |

Zig is better at the *mechanics*: it can compile C, cross-compile anything,
and `@cImport` headers. Rust is better at *lifetimes* across the boundary:
RAII guards plus `!Send` raw pointers caught by the compiler. Line for line,
the hand-written FFI declarations cost about the same.

## Ecosystem and stability

- **Language and std stability.** Rust 1.x has kept backward compatibility
  since 2015, and editions are opt-in. Zig is pre-1.0. The Zig version hit
  about 15 std or build-system breaks going to 0.17: `std.posix` shrank,
  `std.Thread.sleep` and `**` were removed, and readers and writers were
  redone. Code written against the current Zig snapshot will need work
  for 0.18.
- **Packages.** crates.io has mature crates for all of this program's
  needs: serde_json, crossterm/ratatui, nvml-wrapper, core-foundation and
  reqwest. The port uses only libc (lzma-rs until December 2026), to keep the footprint and
  the supply chain small. Zig has fewer packages, and its std ships more
  (`std.json`, `std.compress.xz`, `std.hash.Crc32`). For this program that
  made "zero dependencies" free in Zig and a deliberate choice in Rust.
- **Supply chain.** vitals-rs builds 1 third-party crate. Its
  `Cargo.lock`, checksums and `cargo audit` give the usual Rust tooling.
  Zig has none to audit.
- **Tooling.** cargo test/clippy/fmt and rust-analyzer are polished. clippy
  found real cleanups (index loops, manual `checked_div`). Zig's compiler is
  fast, its error messages for comptime are good, and `zig build` handles
  cross-compiling; there is no clippy equivalent.
- **Build speed.** Both are fast for a program of this size. Zig: about
  15 s for ReleaseSafe on mac. Rust: about 2 s debug, about 13 s for release
  with fat LTO, about 4 s without LTO. Incremental Rust debug builds are
  under half a second.

### Where Zig is better

- Cross-compiling with no setup, and `zig cc`.
- No dependencies are needed for JSON, xz or CRC: std has them.
- `defer` and error unions make C-heavy code shorter than RAII wrappers.
- Slightly smaller binaries (822 KB vs 838 KB on mac, 1.05 MB vs 1.09 MB on
  Linux) without any profile tuning.
- The TUI uses slightly less CPU (0.024% vs 0.032% on gpu-box) and 0.6 MB
  less RSS. That reflects code choices more than the language.
- One language feature covers generics, build scripts and compile-time
  tables (`comptime`).

### Where Rust is better

- Ownership catches use-after-free, leaks of guarded resources and data
  races at compile time. Zig ReleaseSafe does not detect use-after-free
  at all.
- Stability: no toolchain churn, and a large, stable `libc` crate.
- `as` saturates float-to-int conversions, which removed one of Zig's
  remote-input panics.
- Explicit `wrapping_`, `checked_` and `saturating_` arithmetic,
  iterators instead of index loops, `&str` vs `&[u8]` at the boundaries,
  and clippy.

## Feature gap

None known as of Zig `main` (December 2026). The third round ported:

- **Zig fix-ups:** daemon idle eviction (30 s, 64 clients), 1 MiB
  requests and output back-pressure, CLI range checks without a daemon,
  import ordering, the filesystem label rules, whole escape sequences,
  the reconnect status, the retention limit on scrollback, `bad --dump
  size`, the command after options.
- **Processes and sensors:** collectors (Linux `/proc` with kept stat fds
  and an energy estimate; macOS `proc_pid_rusage` with measured energy and
  `nettop` only while sorted by network), the SMC and hwmon sensor lists,
  fans and battery power as series, the daemon's `p` and `n` requests and
  `[api] proc_args`, the TUI boxes in every layout, the fleet's busiest
  process.
- **Mouse and touch:** SGR and legacy reports, clicks on release, drags,
  the wheel, the restore paths (exit, signals, `^Z`, crash, panic),
  `--no-mouse`, narrow pages taller than the window, a scrolling fleet of
  up to 256 hosts, `--keys` and `--scroll` in dumps.

The second round ported (through f6546f1,
then c4cb885, 9a7fb82 and a758771): The second round ported (through f6546f1,
then c4cb885, 9a7fb82 and a758771):

- **Collectors:** filesystem space (`fs.<label>.used/size`, ZFS pools
  summed), the Linux memory split (used/kernel/cache/available), load5 and
  load15, CPU MHz, per-core temperatures, network totals; on macOS the
  memory split, GPU unified memory, SMC whole-system and display power,
  load averages, network totals and filesystems. The series match the Zig
  daemon's on all three hosts.
- **TUI:** the btop-style view as the default (themes from btop.conf,
  truecolor or 256 colours, the merged CPU+GPU box, strip, sidebar and
  ticker layouts), the fleet view, the per-host cache with age labels and
  loading states, auto-reconnect with backoff, skipping `[hosts]` entries
  that are this machine, Linux memory labels, privacy levels.
- **CLI:** `--version`, unknown options rejected, no TUI without a terminal
  unless `--dump`/`--dump-ansi WxH`.

### Rendering parity

`--dump WxH` from both TUIs was compared at 200x55, 160x40, 120x40, 80x30,
60x40, 34x40, 160x12, 100x8 and 120x4. Both clients were started at the
same moment against the same daemon:

| daemon | views | result |
|---|---|---|
| Zig, on mac, gpu-box (NVIDIA) and nas (AMD APU) | btop, classic, jobs, privacy 2 | identical, except values sampled in a different second and the program name in "too small" |
| Rust, on each of the three hosts (the Zig TUI reading a Rust daemon too) | btop | identical at every size |
| both, every host | fleet | the remote boxes are identical; "local" differs only because each TUI's local daemon is its own |

After porting a758771 the mac was compared again at 160x40, 80x40, 60x40,
40x40, 30x40 and 160x12 against both the Zig and the Rust daemon
(Zig built at a758771): identical.

After the catch-up to `main` (process and sensors boxes, mouse, pages),
`--dump` was compared against a fake daemon that also answers the process
and sensor requests: 434 of 434 cases identical on the mac and 3108 of
3162 on gpu-box, where the 54 differences are Zig bug 17 (a race
in fleet duplicate detection). See parity/REPORT.md, "Rust catch-up".

Two things had to change to get there:

- **Number rounding.** Rust's `{:.1}` rounds the exact binary value with
  ties to even, so 1.25 prints as `1.2`. Zig's `{d:.1}` rounds the
  shortest decimal form half up, so 1.25 prints as `1.3` and 1.45 as
  `1.5`. Values from the store are scaled integers, so ties are common:
  the jobs view and some percentages differed in the last digit. vitals-rs
  now formats such numbers through `sys::Z`, which does what Zig does.
- **Host numbering under privacy** follows tab order, so both TUIs must
  read the same `[hosts]` table to agree.

### Friction in the third round

- **Drawing that writes state.** Zig's draw functions take `*App` and
  record click targets, request flags and scroll limits as they go. In
  Rust `btop::draw` and the footer had to take `&mut State`, and a box
  that reads one field while writing another (the process box reads
  `info` and writes `pv` and `hits`) needed the borrows split by hand: the
  loading message is computed before `pv` is borrowed, and the classic
  boxes draw from a shared reborrow before the panels take the mutable
  one. About ten such reorderings; none changed behaviour.
- **Signal handlers.** Zig keeps a global `?*Term` and calls `leave()`
  from the handler. Rust needs an `AtomicPtr<Term>`, handlers that only
  use `libc::write`, and a panic hook for the panic path (Zig's panic
  handler is a plain function override). Comparable effort, more ceremony.
- **The DNS thread.** Zig needs an explicit abandon protocol (a
  heap-allocated result the thread frees if the fleet gave up). In Rust a
  `std::sync::mpsc` channel whose receiver is dropped does the same thing
  with no code: the thread's `send` fails and its data is freed.
- **Per-OS code.** The Linux process and hwmon readers are plain functions
  with tests on every OS; on macOS rustc warns that they are unused, so
  the two modules carry `cfg_attr(not(target_os = "linux"),
  allow(dead_code))`. Zig compiles only what is referenced and never
  complains.
- **Fixed buffers.** Zig's process rows, sensor entries and fleet top-name
  live in fixed arrays (500, 1024, 32 bytes); Rust uses `Vec`/`String`
  with the same caps applied explicitly so the output stays identical.
  That mismatch is where the Zig bug below was found.

### Deliberate differences

- The fleet view and `--host` use port 7778 for addresses without a port
  (Rust's default), not 7777.
- A read error on a connection (I/O or a corrupt frame) counts as a lost
  connection at once. Zig ignores it and relies on silence detection,
  which reconnects up to 10 s later.

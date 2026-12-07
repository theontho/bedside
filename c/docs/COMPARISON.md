# vitals-c compared with vitals (Zig) and vitals-rs (Rust)

vitals-c is a direct port of vitals (Zig) to C17. It was written from 4b59f09
and then brought up to parity with Zig main at 8ac1005 (see "Parity with Zig
main" below). It uses only libc, pthreads and the OS frameworks. This document
records what the port showed about the three implementations.

## Compatibility checks

| check | result |
|---|---|
| `recode` of every Zig chunk on the Mac (6 raw, 2 1m, 1 15m) | byte-identical |
| `rebuild-rollups` from Zig raw chunks, compared with Zig's own 1m/15m files | byte-identical |
| `tests/compare-cli.sh`: 43 commands (fsck, status, export, summary, jobs, with hostile `--since`/`--step`/`--until` values and bad options) on copies of the Zig data of the Mac and gpu-box (with jobs), against Zig main | 40 identical on both hosts; the 3 usage texts differ by design (see below) |
| `tests/compare-dumps.py`: `--dump WxH` of Zig main and C run side by side, masked, 468 cases: btop, classic and jobs views for the local daemon and `--host mac\|gpu-box\|nas`, plus `--fleet`, at 12 sizes from 200x60 down to 16x5 and 100x4, at privacy 0, 1 and 2, against the installed Zig daemons; digits and braille/block graph cells masked, up to 3 tries per case | 468 identical |
| fsck and 4 exports of a 3000-file corrupted corpus (`fuzz-chunks`) | identical output, same exit code |
| WAL handoff (`tests/handoff.sh`): C→Zig→C→Zig and Zig→C→Zig→C on one data dir | no lost samples, identical exports |
| Zig `status`, `export` and TUI `--dump` against the C daemon (socket and TCP) | work |
| C `status`, `export` and `summary` against the Zig daemon | work |

## Parity with Zig main (8ac1005)

Zig changed `src/` in 13 commits after 4b59f09. What vitals-c took from them:

| Zig commit | in vitals-c |
|---|---|
| f6546f1, c4cb885 privacy levels | ported: `--privacy 1\|2`, the `p` key, the footer hint; level 1 masks host names ("host N", tab order) in the btop, classic, fleet and jobs views, the loading messages and the connection status, and hides IP addresses; level 2 also hides CPU and GPU models and interface names and shows disks and volumes as `disk1`, `vol1` |
| a758771 battery in narrow CPU borders | ported (right-hand tags by priority, host cut to the room left, clock last) |
| 9a7fb82 fs labels | ported: same-named mounts take more of their path (`a-data`, `b-data`), then `-2`; 32 filesystems, 512 mounts, 1024-byte paths |
| c4cb885 SMC before battery | ported: the battery's SystemLoad is the fallback for each sample in which PSTR fails |
| ef10977, 77bf9e6, 4a8b5fd, 627a5cd, f5c23e0, e778660 hardening | most were already in vitals-c. Ported where behaviour differed: query names are read before the range check, and `TooLarge` uses the exact frame size; WAL scale 0 reads as 1; the config clamps (`interval` 1..3600, NaN to the low end, retention overflow is `BadConfig`, retention at most 2^62); `--interval` clamped to 1..3600 instead of ignored; `--zoom 5` is an error; `--dump` up to 900x1000; `pickStep` at most a year per bucket; export refuses times outside ±2^62; remote answers must hold every series asked; `dur` saturates at 2^63-1; local times clamped to years 0..9999; `parseDuration` takes 19-digit numbers; lease text kept to 255 bytes on a UTF-8 boundary; labels cut by code points (`ucut`); `gpu.=x` skipped |
| 3ceb4d8 Linux collector | per-core temperatures and whole `/proc` reads were already fixed. Ported: `cleanCpuName` cuts on UTF-8 boundaries (into 48 bytes, as Zig), RAPL `wrapDelta`, NVML names cut on UTF-8 boundaries |
| fa40716 macOS releases | already done in vitals-c |

Remaining differences, all deliberate:

- The usage text lists `--listen` (a vitals-c extension) and not
  `import-host-telemetry` (not ported). Unknown options and commands print it,
  so those 3 `compare-cli.sh` cases differ.
- A bad `--dump` size prints "bad --dump size" and exits 2; Zig prints the
  error name and exits 1.
- Zig's labels cut by code points still advance the disk header line by the
  label's byte length; vitals-c does the same, so the dumps match.

No new Zig bugs turned up in main during this round. Zig main at privacy 2
showed no host, address, interface, CPU, GPU or disk name in any of its
views on the three hosts.

## Safety: Zig bugs found while porting

Each was reproduced against a scratch Zig daemon or a scratch data dir, never
the user's running one. All are Zig safety-checked panics. In ReleaseFast
builds they would be undefined behaviour instead. The C port rejects or
saturates each one.

1. **Remote daemon crash.** A `q` request with `start = INT64_MIN`,
   `end = INT64_MAX` gives "panic: integer overflow" in the daemon, because
   `stop - start` is computed unchecked. Anyone who can reach the socket or the
   TCP port can stop collection. The installed vitals-zig (newer than 4b59f09)
   still has this bug. C answers `E BadRange`. It also rejects queries whose
   response would exceed the 16 MiB frame limit (`E TooLarge`); Zig would try
   to allocate the response.
2. **Client crash from daemon info.** A daemon (or anything pretending to be
   one) that reports `interval=0` makes the Zig client's `summary` panic with
   division by zero. With `interval=1e30` it panics with "integer part of
   floating point value out of bounds" (`@intFromFloat`). C clamps the
   interval to 1..86400.
3. **CRC-valid chunk with an absurd header start.** For example, `start =
   2^63-100`. `export` panics with integer overflow (`cr.start + i*interval`).
   C skips chunks whose start is not within ±2^62.
4. **WAL replay with wild deltas.** This is Zig bug #1 from vitals-rs. A
   CRC-valid `S` record whose zigzag delta overflows `prev +=` makes the
   4b59f09 daemon panic on every start, which is a crash loop. The installed
   newer vitals-zig no longer panics. C wraps, as the format's two's-complement
   semantics intend.
5. **Leaks in the macOS collector.** Zig never releases the IOReport
   subscription, the channel dictionaries, the HID client, or the CFStrings
   created for HID matching. C releases them all; `leaks --atExit` over 100
   samples reports 0 leaks.

The other items on the vitals-rs list were avoided by construction: the import
delta overflow (import is not ported), the E-core count underflow, float→int
casts of remote values (all go through a saturating `f2i`), and the fixed
64 KiB sysctl buffer.

## What C made harder

- **Integer overflow is silent.** Zig and Rust (debug builds) trap on
  overflow. In C every `a + b` on untrusted input needs a deliberate choice:
  wrap (`(int64_t)((uint64_t)a + b)`), saturate (`sat_add`), or reject
  (`SANE_TIME`). UBSan with `-fno-sanitize-recover` is what turns a missed case
  into a test failure. Without it these bugs would be invisible.
- **Bounds.** Every decoder goes through one `rd_t` cursor whose primitives
  return -1 instead of reading past the end, so all bounds checks live in one
  place. Fuzzing found nothing in the decoders under ASan, but that is a
  property of this design, not of C.
- **Ownership.** Strings returned from the protocol decoder point into the
  frame buffer. Results that outlive a frame copy names into an owned buffer
  (`result_to_frame`). This is the class of bug Rust rules out at compile time.
- **Formatting.** Zig's `{d}` float formatting (shortest round-trip, then
  half-up rounding on those digits) has no libc equivalent. `zfmt` reproduces
  it with `%.17g` and a search for the shortest form, so `summary` and `export`
  output matches byte for byte.

## Sanitizer and fuzz results

| run | result |
|---|---|
| unit tests under ASan and UBSan | all pass (66 on macOS, 65 on Linux, at main parity) |
| `fuzz-chunks` 200000 (release) + 50000 (ASan) mutations of real chunks | 0 crashes |
| `fuzz-wal` 20000 CRC-valid mutated WALs (ASan) | 0 crashes |
| at main parity, gpu-box (ASan): `fuzz-wal` 5000, `fuzz-chunks` 20000 mutations of its Zig data | 0 crashes |
| ASan daemon on macOS (58 samples) and gpu-box (5 min, NVML + RAPL + a finished job) | no reports |
| ASan TUI: every `--dump` size/mode, 31 s interactive pty with resizes to 1x1 | no reports |
| hostile fake daemon frames against the ASan TUI (see TUI bugs below) | no reports |
| `leaks --atExit` on the macOS collector over 100 samples | 0 leaks |

## More Zig bugs found by the ports of the collectors and the TUI

These come from code reading, plus fake daemons serving hostile frames. They
were not fixed in the Zig repo.

**Linux collectors**
- `scanCoreTemps` reads `core_id` and `physical_package_id` into the same
  buffer, so per-core temperatures (`t.c.N`) are wrong or missing on Intel CPUs.
- Several files are read into fixed buffers and silently truncated:
  `/proc/stat` (64 KiB, which loses `boot=` on machines with many cores),
  `/proc/self/mounts` (64 KiB), only 48 mounts on macOS, and `/proc/self/maps`.
- Disk, network and job names are cut to 48 or 96 bytes and then compared
  with the full name. Long names never match, so entries pile up on every
  rescan, and labels can be cut in the middle of a UTF-8 character, which
  produces invalid JSON.
- `.vjs` block start times near the i64 maximum (`st + 300`), oversized
  scales, unchecked lease grant times, RAPL wrap when the previous value is
  above the stated maximum, and `io.stat` `+=` can all panic a safe build.
- A failed `/proc/stat` read leaves a stale busy-CPU figure, which keeps being
  counted in job energy. On APUs, `a0.pw` is always empty. NVML process counts
  are trusted even when they exceed the buffer.

**TUI, all crash reproduced against 4b59f09**
- Info values: `interval=1e300`, `boot=-1e300` or `boot=inf`, a negative
  `g0.thr`, `cores.e` larger than `cores`, and the key `gpu.=`.
- Series and frames: a series named `n.rx` (slice out of bounds), `d.u`
  (overflow in the classic disk panel), a result frame whose start is near
  i64 max with `--zoom`, a negative jobs spark value, and a truncated directory
  frame (a segfault, because names are left undefined).
- CLI: `--zoom 7` gives "invalid enum value". With no daemon reachable, the
  dump loop busy-spins.

## Size and cost

| | Zig (main 8ac1005) | C |
|---|---|---|
| source lines | 17,695 (including inline tests) | 17,988 src + 2,292 tests and scripts |
| stripped binary, macOS arm64 | 1.1 MB | 330 KB |
| stripped binary, Linux x86_64 | 1.3 MB | 406 KB |

Daemon cost over 60 s, measured with both installed daemons running side by side:

| host | CPU (C / Zig) | RSS (C / Zig) |
|---|---|---|
| Mac, M1 Pro | 0.25% / 0.28% | 9.9 MB / 20.6 MB |
| gpu-box, NVIDIA | 0.25% / 0.22% | 12.3 MB / 15.1 MB |
| nas, AMD APU + ZFS | 0.10% / 0.10% | 29.0 MB / 32.5 MB |

The TUI at 120x40 over 60 s used 31 ms of CPU and 7.1 MiB in C, and 24 ms and
8.2 MiB in Zig. The two wrote byte-identical terminal output.

## Effort

The port was done in one session by a coordinator and three parallel agents:
storage and CLI, the macOS collector, the Linux collectors with fs and jobs,
and the TUI. Most of the time went to matching output byte for byte: Zig float
formatting, chunk encoder tie-breaking, and TUI layout rules. Very little went
to memory safety, because the single bounds-checked reader together with UBSan
in every test run caught problems early. The sanitizers never fired on the
finished code. Their value was in the tests written against them, which made
the C port hold up against hostile input better than the Zig original's safe
build.

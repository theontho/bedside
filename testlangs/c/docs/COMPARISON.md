# vitals-c compared with vitals (Zig) and vitals-rs (Rust)

vitals-c is a direct port of vitals (Zig) to C17. It was written from 4b59f09,
brought up to parity with Zig main at 8ac1005 (see "Parity with Zig main"
below), then caught up with main at 75c4048 (see "Catch-up to Zig main
75c4048"), and then copied Zig's fix-up round zig-fixes2 (main bbb632a, see
"Copy of zig-fixes2"). It uses only libc, pthreads and the OS frameworks. This document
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

Remaining differences at 8ac1005, all deliberate (the first two are gone at
75c4048: the usage texts are identical and Zig adopted the `--dump` message):

- The usage text listed `--listen` (a vitals-c extension) and not
  `import-host-telemetry` (not ported then). Unknown options and commands
  print it, so those 3 `compare-cli.sh` cases differed.
- A bad `--dump` size prints "bad --dump size" and exits 2; Zig printed the
  error name and exited 1.
- Zig's labels cut by code points still advance the disk header line by the
  label's byte length; vitals-c does the same, so the dumps match.

No new Zig bugs turned up in main during this round. Zig main at privacy 2
showed no host, address, interface, CPU, GPU or disk name in any of its
views on the three hosts.

## Catch-up to Zig main (75c4048)

Zig changed `src/` in 25 commits after 8ac1005. vitals-c now has all of them:

| area | Zig commits | in vitals-c |
|---|---|---|
| process and sensors boxes | 06f8e63, 782ea2c, acf00b5, 4e205dc, d9e0797, a6264f4, bc7cf6f | on-demand process scanner (top N by cpu, mem, disk, net, energy; Linux keeps stat fds and skips io reads of idle processes; macOS lists every pid); every temperature, fan, rail and battery reading, `fan.N`, `t.board`, `batt.w`; the daemon answers `p` and `n` and advertises `procs=` and `sensors=1`; the btop view's process and sensors boxes, the process page (`o`), sort keys `c m d n e`; top process per fleet card |
| mouse, touch, scrolling | b087163, bb957cd | SGR and legacy mouse reports, clicks on tabs, hints and fleet cards, the wheel, touch drags with momentum; pages taller than the window scroll; `--no-mouse` and `mouse = false`; mouse and alternate screen are turned off on every way out (quit, `^Z`, crash signals) |
| TUI fixes | c8ece59, 46fe623, 9586206 | whole CSI/SS3 parsing (F-keys and modified arrows ignored), the "reconnected; waiting for data" status, scroll stops at the longest retention |
| fleet | f5a7f10, 6da1b69 | live only after a live frame; name lookups on a detached thread with the default stack, every address tried; up to 256 hosts in a scrolled grid with "+N not shown" |
| daemon and CLI | e44e6f4, 5b04630, a2690c3, 52ac1f3, 1857c89 | idle clients closed after 30 s and evicted, 1 MiB requests, back-pressure; the command may follow options; file-mode `BadRange`; `J` replies that are not objects are `Corrupt`; SIGPIPE ignored |
| collectors | 0d0eb43, 317076f, a8c297f, d384d12 | full disk lists, long udev records, label suffixes, `data-3`; RAPL tokens read in place; NVML not loaded without the driver; NaN temperatures skipped |
| import | 685bd71 | `import-host-telemetry` ported, with an xz/LZMA2 decoder (below) |
| integer flags | (several) | `std.fmt.parseInt` rules for every integer flag (`+5`, `1_000`, `-0`) |

Checks for this round, against a ReleaseSafe build of main 75c4048:

| check | result |
|---|---|
| unit tests under ASan and UBSan | 120 pass on macOS, 119 on Linux (gcc 16) |
| `--dump` sweep against a fake daemon serving recorded `p`/`n` answers: 14 sizes × privacy 0/1/2 and classic, plus 17 `--keys` sequences (sort keys, `o`, arrows, PgDn, End, wheel, shift-arrow, `p`, `b`, `s`) and `--scroll 1/5/100` at 6 sizes | Mac (Mac fixture and panels) 176 of 176 identical; lin-big-omarchy: Mac fixture 176 of 176, gpu-box fixture with Linux panels 175 of 176 (the one difference is a clock cut to `05:19:1` that the mask does not catch) |
| fleet and `--host` sweep: three fake daemons and one dead host, `--fleet` at 8 sizes × privacy 0/1/2, 5 key sequences, `--host gpu-box\|nas\|dead` | 88 of 88 identical on the Mac and on Linux |
| pty: mouse modes | `?1000h ?1002h ?1006h` on start, all three off after `q`, none with `--no-mouse`; same bytes as Zig |
| `import-host-telemetry` against Zig: the real host-telemetry archives of both hosts, a synthetic state dir with edge cases (other hosts, torn CSV, out-of-order rows, `n`/`~max` columns, cut and non-xz archives, days covered by raw files), the same again into the result, and 2231 fuzzed xz streams as archives | identical stdout, stderr, exit code and every chunk file, on both hosts |
| xz differential: 2331 streams (seeds from python `lzma` and `xz --block-size` at every check type, odd lc/lp/pb, concatenated streams, plus the libFuzzer corpus) through `xz_decode` and Zig's `std.compress.xz` | 2331 of 2331 identical (text or error name) |
| libFuzzer under ASan+UBSan on lin-big-omarchy, 4 workers: xz decode + table parse (1.8 M runs), table parse and name mapping (26 M), `procs_parse`/`sensors_parse` (18 M), `parse_key` over key bursts (23 M) | one UBSan report in the first xz run (`memchr` on the NULL buffer of an empty xz stream, fixed and replayed); none after |

The C decoder follows Zig's `std.compress.xz` (0.17) step by step. It does not
verify block checks either, because Zig does not. A Zig-only error name such as
`ReadFailed` is what both print for any error inside the stream.

Friction this round:

- **gcc -Werror.** The Mac builds with clang; gcc 16 on Linux adds
  `-Wformat-truncation` and `-Wmaybe-uninitialized` findings in code and tests
  that clang accepts. Every fixed-size `snprintf` path now checks its result.
- **Byte-for-byte xz.** Matching Zig meant copying its decoder's gaps and its
  reader plumbing (`allocRemaining` turns `EndOfStream` from the check field
  into a quiet end), not just decoding LZMA2 correctly.
- **The parity target moved.** It is main now, not a branch. A ReleaseSafe build
  of main was the reference, because the installed `vitals-zig` was older than
  the merge.

### Zig bugs found in this round

1. **`import-host-telemetry` needs memory quadratic in the rows of a live CSV.**
   `parseTable` grows every column by allocating a new slice one row longer
   and copying, in an arena that frees nothing, so a CSV of n rows and c
   columns allocates about 4·c·n² bytes. The Mac's 9,065-row CSV peaked at
   11 GB RSS (C: 13 MB). lin-big-omarchy's 47,000-row, ~100-column CSV
   passed 38 GB in two minutes and would have needed several hundred GB.
   C imports it in 0.95 s and 42 MB.
2. **Zig's xz decoder does not verify block checks.** `std.compress.xz`
   reads the CRC32, CRC64 or SHA-256 after each block and discards it (a TODO
   in the standard library), so a corrupted archive imports silently.
3. **A truncated archive imports as if complete.** When a stream ends inside a
   block's check field, `allocRemaining` treats the `EndOfStream` as a normal
   end and drops that block's text without an error. The import prints
   "N rows" for whatever blocks came before. For a single-block .htz cut in its
   last bytes, it prints "0 rows" and exits 0.

## Copy of zig-fixes2 (main bbb632a)

Zig fixed eight bugs the ports had found (parity/REPORT.md, "Fixes on branch
zig-fixes2"). vitals-c copies each of them:

| rule | in vitals-c |
|---|---|
| 1. fleet top process name | `ucut` to 32 characters, then `utf8_prefix` to 32 bytes. This fixed a real overrun: 32 multi-byte characters were copied into the 33-byte `top_name` |
| 2. status line | `status_msg` holds 512 bytes; a longer message is cut to 509 bytes on a UTF-8 boundary plus "…" (`fmt_cut`, as `sys.fmtCut`). It used to be dropped at 128 bytes. The fleet footer shows the whole status (it copied at most 255 bytes) |
| 3. "REQUESTER LEASE", "GROUP N" | `fmt_cut` into 256 and 32 bytes. The privacy-2 sensor label no longer cuts the group name at 23 bytes |
| 4. fleet duplicates | `fleet_mark_dups` re-checks every host after each info frame; a hidden host drops its connection, pending connect and lookup |
| 5. process and sensor requests | `app_draw` clears `want_procs`/`want_sensors` before each frame, so the sort keys `c m d n e` do nothing in the classic view |
| 6. process header below 35 columns | the name title is at x = 0 and the other titles line up with the row values |
| 7. xz | `src/xz.c` verifies the container as Zig's `xzText` does: block header CRC32, reserved bits and declared sizes; CRC32, CRC64 or SHA-256 of each block (its own CRC64 and SHA-256); the index (count, unpadded and uncompressed sizes, padding, CRC32); and the footer. Any failure or cut is `ReadFailed`. It used to copy std's skipped checks and its quiet end inside a check field |
| 8. CSV memory | no change needed: the columns already double |

The Zig regression tests are ported (`tests/test_import.c`, the
"zig-fixes2" section of `tests/test_tui.c`). The new xz test fails with the
old decoder: 208 bit flips decoded the wrong text, and 56 cuts decoded.

| check | result |
|---|---|
| unit tests, ASan + UBSan | 128 on the Mac, 127 on lin-big-omarchy: all pass; `make check` clean on Linux |
| `parity/run.sh --quick vitals-zig build/vitals-c` (Mac) | identical / ok in every row; `flags` identical (`host-unknown` shows the cut status) |
| `--dump` with long `--host` socket paths (10 to 600 characters) at 80x24 to 900x20, btop, classic and jobs | 60/60 byte-identical |
| process box header lines vs vitals-zig (live daemon): widths 22–36, 38, 40, 50, 60 at 60 rows × privacy 0/1/2 and `--keys m`/`d` | 95/95 identical |
| `--dump` vs vitals-zig, digits and graph cells masked (live daemons): 17 sizes incl. 22–40 columns × 10 modes; fleets with each daemon listed twice (socket and TCP), privacy 0/1/2, 6 sizes | host views 117 of 170, fleets 12 of 18 identical; the rest differ only in history graph cells (below) |
| `import-host-telemetry` vs vitals-zig: `testlangs/cpp/tests/compare-import.py` (200 cases on the Mac, 100 on lin-big-omarchy); every prefix and byte flip of the five Zig test archives (1,129 cases) | identical output, exit codes and chunk files |
| libFuzzer, xz decode + table parse, ASan + UBSan, lin-big-omarchy, 4 workers × 600 s | 10.2 M runs, no reports |
| xz differential against Zig main's `xzText` (ReleaseSafe), lin-big-omarchy: seeds, the fuzz corpus, and every prefix and 3 bit flips per byte of each seed up to 400 bytes | 34,910 of 34,910 identical (text or error name) |

`--dump` against the long-running Zig daemons is not byte-identical, with or
without this round: the old and new vitals-c give the same output (except the
narrow process header), but both differ from vitals-zig in a few history
graph cells and the values derived from them. vitals-zig against itself
matches, and the parity harness's fresh daemons match. This is left for a
later round.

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
delta overflow (rejected as `Corrupt`, as Zig now does), the E-core count underflow, float→int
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

| | Zig (main 75c4048) | C |
|---|---|---|
| source lines | 23,117 (including inline tests) | 23,923 src + 4,006 tests and scripts |
| stripped binary, macOS arm64 | 1.4 MB | 416 KB |
| stripped binary, Linux x86_64 | 1.8 MB | 508 KB |

(At 8ac1005: 17,695 Zig lines and 17,988 C lines; 1.1 MB and 330 KB on macOS,
1.3 MB and 406 KB on Linux.)

Daemon cost over 60 s, measured with both installed daemons running side by side:

| host | CPU (C / Zig) | RSS (C / Zig) |
|---|---|---|
| Mac, M1 Pro | 0.25% / 0.28% | 9.9 MB / 20.6 MB |
| gpu-box, NVIDIA | 0.25% / 0.22% | 12.3 MB / 15.1 MB |
| nas, AMD APU + ZFS | 0.10% / 0.10% | 29.0 MB / 32.5 MB |

At 75c4048, over 120 s against the installed `vitals-zig` daemons, before and
after installing this round's vitals-c (idle daemons; the scanner runs only
while a client asks for `p`):

| host | before: CPU (C / Zig) | before: RSS (C / Zig) | after: CPU (C / Zig) | after: RSS (C / Zig) |
|---|---|---|---|---|
| Mac, M1 Pro | 0.20% / 0.21% | 8.2 MB / 10.6 MB | 0.16% / 0.16% | 10.5 MB / 20.8 MB |
| lin-big-omarchy | 0.14% / 0.16% | 11.6 MB / 18.9 MB | 0.18% / 0.52%* | 12.3 MB / 19.3 MB |
| lin-omarchy | 0.08% / 0.08% | 5.9 MB / 6.5 MB | 0.08% / 0.10% | 5.1 MB / 6.5 MB |

`*` other agents were querying the Zig daemon during that window.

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

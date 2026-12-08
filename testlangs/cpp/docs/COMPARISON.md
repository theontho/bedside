# vitals-cpp compared with vitals (Zig), vitals-rs, vitals-odin and vitals-c

vitals-cpp is a port of vitals (Zig) to C++23. It tracks Zig main at
75c4048: the hardening merge, the zig-fixes behaviours, the sensors and
process panels (zig-panels), mouse, touch and scrolling (zig-mouse), and
`import-host-telemetry`. It uses only libc, the
C++ standard library and the OS frameworks. This document records what the
port showed about the implementations.

## Compatibility checks

### zig-fixes2 copied (bbb632a, 7 December 2026)

vitals-cpp copies the Zig fixes of branch zig-fixes2: the status line keeps
up to 512 bytes and cuts a longer message on a UTF-8 boundary with "…"
(it dropped messages of 128+ bytes), and so do the jobs view's "REQUESTER
LEASE" line (256 bytes) and the privacy-2 sensor labels (32 bytes); fleet
duplicates are re-checked over every host after each info frame (the
earlier entry wins whatever answers first, and a hidden host drops its
pending connect or lookup); process and sensor requests stop whenever the
btop boxes are not drawn (classic, jobs, fleet, `o`, too small), so the sort
keys do nothing in the classic view; the process header below 35 columns
is laid out as the rows; and `import-host-telemetry` verifies the xz
container (below). The fleet's top-process cut was already Zig's new rule.

| check | result |
|---|---|
| unit tests (ASan + UBSan), with the Zig tests ported (xz checks with every prefix and bit flip, `fmtCut`, status cut, process requests, header widths 22–60, top-process name, duplicates in 4 arrival orders) | 133 on the Mac, all pass; all pass on lin-big-omarchy (GCC 16) |
| `tests/compare-dump.sh` against the Zig daemon: 17 sizes (1x1, 20x5, 22–40 columns by 40–60 rows with the process box, up to 200x60) × 10 modes (btop, classic, privacy 1/2, jobs, `--scroll`, `--keys m`/`o`/`b`) | 170/170 byte-identical |
| `--dump` with a fleet config listing the same daemons twice (socket and TCP, and two sockets), privacy 0 and 2; long `--socket` paths (ASCII and 300 × "é") in btop, classic and jobs; 5 sizes up to 600x20 | 30/30 byte-identical |
| `tests/compare-import.py` (Mac 150 cases, lin-big-omarchy 100) and every prefix and bit flip of six small archives (each check type, multi-block CRC64 and SHA-256), 4,070 files | identical output, exit code and chunk files |
| `parity/run.sh --quick vitals-zig vitals-cpp` | identical or ok in every row, `flags` included (`host-unknown`) |
| `make check`; `fuzz-xz -n 200000` and 20,000 on the real archive (ASan + UBSan, lin-big-omarchy) | 0 crashes |

### Catch-up to main (75c4048, 7 December 2026)

Against the installed `vitals-zig` (current main) on the Mac:

| check | result |
|---|---|
| `parity/run.sh --quick vitals-zig vitals-cpp` (cli, flags, dumps against fake and real daemons, daemon info keys and series, hostile daemon and client, stall, no-daemon, keys) | identical or ok in every row (table in `parity/REPORT.md`) |
| `tests/compare-dump.sh` against the Zig daemon: 12 sizes from 1x1 to 250x70, including the narrow 39x60 and 60x100 pages, × 27 host-view modes (btop, classic, jobs, privacy 1/2, zoom, `--no-mouse`, `--keys` with sort keys, `o`, arrows, PgUp/PgDn/End and SGR wheel and click reports, `--scroll` 1 to 1000) and 7 fleet modes (wheel, arrows, `--scroll`, privacy) | 408/408 byte-identical (the fleet modes with both binaries on the same config: the C++ config points the fleet at the C++ daemons) |
| `tests/compare-import.py`: random host-telemetry directories (python lzma and xz CLI with every check type, multi-block, two streams, lc/lp/pb variants, stored chunks; 40% of archives mutated or truncated; torn CSV; out-of-order rows) imported by both | 300/300 identical in output, exit code and every chunk file; the Mac's real host-telemetry archive too |
| pty check: mouse modes 1000/1002/1006 on, `--no-mouse`, `q`, SIGTERM, ^Z then SIGCONT | the same escape sequences in the same order as Zig, and the terminal modes restored exactly |

### Earlier checks

These comparisons were against a release build of Zig main (8ac1005).

| check | result |
|---|---|
| `recode` of every Zig chunk on the Mac (raw, 1m, 15m: 11 files) | byte-identical |
| `rebuild-rollups` from Zig raw chunks, compared with Zig's own 1m/15m files | byte-identical (3 of 3) |
| `tests/compare-cli.sh`: 33 commands (fsck, status, export, summary, jobs, bad options, hostile `--interval`/`--step`/`--since`/`--zoom`) on a copy of Zig data | Mac, gpu-box and nas: 31 identical. The 2 usage-text cases differ only by the extra `--listen` line (see below). On the Mac one `summary --json` run differed only in `end`, because the clock ticked between the two runs |
| `tests/compare-dump.sh`: TUI `--dump` at 15 sizes from 1x1 to 250x70 × 13 modes (btop, classic, fleet, jobs, privacy 1 and 2, zoom 1–4) plus `--dump-ansi`, both binaries against the same live daemon | 221/221 byte-identical on the Mac, gpu-box (NVIDIA, jobs) and nas (AMD APU, ZFS) |
| Series, scales and info text from the collectors | same as Zig on all three hosts: Mac 65 series, gpu-box 92, nas 86 |
| A finished agent-coord job on gpu-box | same `jobs` summary line as Zig, apart from 0.99 vs 1.00 `cores_max`, which is sampling noise |
| WAL handoff (`tests/handoff.sh`): C++→Zig→C++→Zig and Zig→C++→Zig→C++ on one data dir | no lost samples (2 s gaps only), identical exports |
| Zig `status`, `export` and TUI against the C++ daemon (socket and TCP 7781) | work |
| C++ `status`, `export`, `summary` and TUI against Zig daemons (socket and TCP 7777) | work |
| Hostile queries (`start=INT64_MIN,end=INT64_MAX`; spans too large to answer) | `E BadRange`, the same as Zig main |
| Parity harness (`parity/` on branch parity-audit, `--quick`, Mac): cli, flags, dumps against a fake daemon (btop, classic, jobs, fleet), daemon info keys and series, dumps against real daemons, hostile daemon (85 runs), hostile client (41 probes), stall and recover, no-daemon local mode, keys | identical to Zig main everywhere except: the `--listen` usage line (2 flag cases); `q-n65535`, where C++ answers and Zig closes the connection (Zig bug 7 below); and one "fail" shared with Zig and every other port (100 idle clients lock new clients out, as the protocol has no idle timeout). The hostile daemon crashes Zig twice (the TUI SIGPIPE bug) and C++ none; the F1/F2/shift-arrow key checks fail for Zig and C++ alike |

**`--listen` usage line.** The usage text has one extra line for `--listen`.
It is a daemon flag that Zig does not have. The C port added it so a second
daemon can serve its own TCP port without editing the shared config.

**`import-host-telemetry`.** The xz/LZMA2 decoder (`src/xz.cpp`, about
650 lines) decodes LZMA2 as Zig 0.17's `std.compress.lzma2` does (not as
liblzma), and walks the container as the Zig reference's `xzText` does since
zig-fixes2, so damaged archives fail exactly as in Zig: block header CRC32,
reserved bits and declared sizes, each block's CRC32/CRC64/SHA-256, the
index (record count and sizes, padding, CRC32) and the footer are verified,
any cut is an error, and every error after the stream header is reported as
`ReadFailed`. Until zig-fixes2 it copied std's skipped checks on purpose.

## Safety

### Zig bugs found that are not in the other ports' lists

Each was confirmed by reading Zig main (8ac1005); none was triggered on a
real host.

1. **RAPL helper reply parsing** (`collect_linux.zig`:237). The two "max"
   tokens are consumed only `if (r.max[i] == 0)`. When the package max is
   already known but the core max is not, the core max is read from the
   package token. It does not trigger on gpu-box, where both
   `max_energy_range_uj` files are world-readable.
2. **fs device lists are cut silently** (`fs.zig`). `addDisk` joins device
   names in a 96-byte buffer and drops disks after about 12, so
   `fs.<label>.dev` is incomplete on large pools. In addition, udev records
   are read into 4 KiB and `ID_FS_LABEL` into 128 bytes, so long pool labels
   are lost.
3. **Duplicate fs series.** When a label is close to the 80-byte limit, the
   `-N` suffix that makes it unique does not fit and is dropped (both in
   `uniqueLabels` and in `refresh`). Two filesystems then write the same
   `fs.<label>.*` series.
4. **Mount paths over 1024 bytes** are cut before `statfs`, so the wrong path
   is measured.
5. **macOS: a NaN temperature reaches a float→int cast** (`collect_macos.zig`:865).
   The range check `v <= 0 or v > 150` lets NaN through, and
   `@intFromFloat(@round(NaN))` panics in a safe build and is undefined
   behaviour in a release build.
6. **macOS: process counts stop at 8192.** `procs` and the `ag.*` agent
   counts come from a fixed `[8192]c_int` pid buffer.
7. **Valid queries answered with a closed connection.** `checkQuery`
   (`daemon.zig`:482) accepts any answer up to the 16 MiB frame limit, but
   `flushClient` drops a client with more than 8 MiB of unsent output
   (`max_out`). A query whose answer is 8 to 16 MiB therefore gets neither a
   result nor an `E` frame; the parity harness's `q-n65535` probe shows it.
   vitals-cpp allows 8 MiB plus one full frame of unsent output, so it answers.
8. **macOS: minor leaks.** The `mach_host_self()` port is never released,
   and SystemConfiguration is reopened every 60 s without being closed.

The CPU-name cut to 32 bytes on Intel Macs is Zig's intended behaviour in
main (now UTF-8-safe), so vitals-cpp copies it.

Found while porting the catch-up features (7 December 2026):

9. **Fleet top-process name can overflow** (`fleet.zig` `onTop`). The name
   is cut to 32 code points (`ucut(name, 32)`) and then copied into
   `top_name: [32]u8`. A process name of 32 multibyte characters is up to
   128 bytes, which overruns the copy (a panic in a safe build). vitals-cpp
   cuts at 32 bytes on a UTF-8 boundary, which gives the same text for
   ASCII names.
10. **xz block checks are not verified** (Zig std `xz/Decompress.zig`). A
    corrupt archive whose LZMA2 data still decodes imports wrong values
    silently, and a truncated archive can import only part of a day without
    an error. vitals-cpp copied this to keep the output identical; Zig
    verifies the checks since zig-fixes2, and so does vitals-cpp.

### Zig bugs from the earlier lists that vitals-cpp avoids

vitals-cpp avoids every bug in `testlangs/c/docs/COMPARISON.md`,
`docs/DEV-NOTES.md` and `testlangs/odin/docs/COMPARISON.md`. Most of them are also
fixed in Zig main. The ones still worth naming:

- **Hostile input:** hostile queries, remote float→int casts, `interval` 0
  or 1e30, CRC-valid chunks with absurd starts, wild WAL deltas (they wrap,
  as the format intends), `--zoom` ≥ 5, truncated directory frames, `gpu.=`
  and `n.rx` keys, and negative or huge jobs spark values.
- **Linux collector:** the `scanCoreTemps` shared buffer, fixed buffers for
  `/proc/stat`, mounts and maps, names cut inside UTF-8 sequences, RAPL wrap
  underflow, `io.stat +=` overflow (it saturates now), the stale busy-CPU
  figure, and NVML process counts trusted beyond the buffer.

Each case is either a unit test or a hostile-frame check; the comments in
the sources mark where the Zig behaviour differed.

### Sanitizer and fuzz results

| run | result |
|---|---|
| unit tests under ASan + UBSan (69 on macOS, 63 on Linux) | all pass on the Mac, gpu-box and nas |
| ASan daemon on the Mac (29 samples) and gpu-box (303 samples, with NVML, the RAPL helper and a finished agent-coord job) | no reports |
| ASan TUI `--dump` at 5 sizes × 6 modes against the ASan daemon | no reports |
| `leaks --atExit` on the macOS collector, 100 samples | 0 leaks (Zig 783f5bc: 88 leaks; Zig main: 0) |
| `fuzz-wal -n 20000` (ASan + UBSan, gpu-box): CRC-valid mutated WALs replayed | 20,000 recovered, 0 crashes |
| `fuzz-parsers -n 1000000` (ASan + UBSan): mutated protocol frames (`RFrame::decode`), config text and JSON | 141,451 frames, 146,549 configs and 28,402 JSON documents accepted; 0 crashes |
| `fuzz-chunks -n 50000` (ASan + UBSan): mutated real Zig chunks from gpu-box with the CRC recomputed, so the decoder sees the damage | 7,419 decoded, 42,581 rejected, 0 crashes |
| `fuzz-xz -n 500000` × 4 seeds (ASan + UBSan, GCC 16, lin-big-omarchy): mutated and truncated xz archives (16 seeds: every check type, multi-block, lc/lp/pb variants, stored chunks, real host-telemetry archives) through the decoder and the archive parser | 2,000,000 inputs, 32,164 decoded, 31,251 parsed, 0 crashes |
| unit tests under ASan + UBSan after the catch-up | 126 on macOS (clang), 120 on Linux (GCC 16): all pass |

The sanitizers never fired on finished code. The compiler caught one
dangling reference before the sanitizers had a chance: the first version of
the test framework's `CHECK_EQ` macro bound `const auto&` to a temporary
`std::optional`, and clang's `-Wdangling-gsl` rejected it under `-Werror`.

## What C++ made easier and harder

Compared with C (the closest port):

- **RAII removes the cleanup paths.** `Fd`, `CF<T>`, `IOObj`, `IOConn`,
  `DlLib` and `ScopeExit` replace every `goto out` and manual
  `CFRelease`/`close`. The macOS collector, which leaked in Zig 783f5bc and
  needed careful manual releases in C, is leak-free by construction. The one
  rule RAII cannot enforce is **member order**: dlopen'd libraries must be
  declared before the CF objects their functions created, so those objects
  are released while the code that frees them is still loaded. That order is
  written down as a comment, and nothing checks it.
- **`std::expected` and `std::optional`** make "this can fail" visible in the
  signature. Bounds-checked decoding lives in one `Reader` whose methods
  return `std::optional`, as in the C port's `rd_t`. Values can't be used by
  mistake after a failed read, because they are only reachable through the
  optional.
- **Integer overflow is still silent.** As in C, every arithmetic step on
  untrusted input needs a deliberate `sat_add`/`wrap_add`/`sane_time`/`f2i`,
  and UBSan with `-fno-sanitize-recover` is what turns a missed case into a
  test failure. C++23 offers nothing like Zig's checked arithmetic or Rust's
  debug-build traps.
- **Formatting.** `std::format` covers integers and padding. For floats,
  `std::to_chars` (shortest round-trip) replaced the C port's
  `%.17g`-and-search loop for Zig's `{d}`, and the half-up rounding on those
  digits is a small function (`zfmt`).
- **Smaller frictions:**
  - Function pointers from `dlsym` need a `memcpy`, because there is no
    portable cast.
  - `struct statfs` must be spelled with `struct`, because a function has
    the same name.
  - GCC rejects `double{uint8_t}` as narrowing where clang accepted it, so
    both compilers are part of the build check.
  - `make_unique` cannot reach a private constructor.
  - Short ASCII CFStrings are tagged pointers, so retain-count tests need
    long strings.
- **Catch-up friction (panels, mouse, import):**
  - `-Wextra` includes `-Wmissing-field-initializers` in clang, so partial
    aggregate initialisation (`Key{Kind::Byte}`, `Hint{...}`) fails under
    `-Werror`; small constructors or helper lambdas replace Zig's default
    field values.
  - GCC 16 rejects `std::span(vec).first(n)` as a constructor argument
    (class template argument deduction in that position) where clang
    accepts it; spelling `std::span<const T>` fixes it. Building with both
    compilers keeps catching these.
  - The importer's table holds `std::string_view`s into the decompressed
    text, as Zig's slices do. The first unit test passed a temporary string
    and ASan caught the use after free; `parse_table(std::string&&) =
    delete` now makes that a compile error. Zig's arena allocator avoids
    the question.
  - Copying Zig's error behaviour (error names, `parseInt` accepting `_`
    and `+`, the order in which a malformed archive fails) took more care
    than the decoding itself. `std::expected<T, std::string_view>` carrying
    the Zig error name kept that simple.
  - Turning mouse reporting off on every exit path was easy with RAII (the
    `RawTerm` destructor) plus the signal paths. Resolving host names off
    the UI thread needed a detached thread and a `shared_ptr` handoff,
    because `getaddrinfo` cannot be cancelled and the fleet may drop a
    host while its lookup is still running.
- **Build speed** is the main cost compared with C: a clean release build
  takes 10.6 s at -j4, and a change to `util.hpp` rebuilds everything. Header-dependency tracking
  (`-MMD`) keeps one-file edits near one second.

## Size and cost

| | Zig main | C | C++ |
|---|---|---|---|
| source lines | 16,704 at 783f5bc, including inline tests | 17,656 src + 2,003 tests and scripts | 16,518 src + 1,911 tests and scripts |
| stripped binary, macOS arm64 | 1.1 MB | 330 KB | 745 KB |
| stripped binary, Linux x86_64 | 1.3 MB | 406 KB | 1.2 MB (libstdc++ dynamic) |

Build times on the Mac (M1 Pro, `make -j4` under an agent-coord lease, with
the machine at load ~10):

| | release (-O2) | debug (-O0 -g) |
|---|---|---|
| clean build | 10.6 s | 6.4 s |
| one-line edit in `store.cpp` | 1.4 s | 0.9 s |
| one-line edit in `util.hpp` (every file rebuilds) | 10.1 s | — |

Daemon cost over 60 s, with the installed daemons running side by side:

| host | CPU (C++ / Zig / C) | RSS (C++ / Zig / C) |
|---|---|---|
| Mac, M1 Pro (interval 2 s) | 0.20% / 0.20% / 0.20% | 14.0 MB / 28.1 MB / 11.8 MB |
| gpu-box, NVIDIA | 0.12% / 0.12% / 0.12% | 14.9 MB / 21.1 MB / 12.2 MB |
| nas, AMD APU + ZFS | 0.08% / 0.10% / 0.10% | 12.8 MB / 17.2 MB / 29.5 MB |

Mac CPU figures come from `ps` (10 ms resolution); Linux figures come from
`/proc/PID/stat` ticks.

After the catch-up (panels, mouse, importer), installed daemons side by
side, CPU over the same 300 s window, RSS at its end (7 December 2026):

| host | CPU (C++ / Zig) | RSS (C++ / Zig) | before the catch-up, CPU / RSS (C++ / Zig) |
|---|---|---|---|
| Mac, M1 Pro (interval 2 s) | 0.16% / 0.16% | 8.5 MB / 9.6 MB | 0.22% / 0.24%, 10.0 MB / 17.1 MB (lifetime averages) |
| lin-big-omarchy (busy with other builds) | 0.26% / 0.26% | 14.9 MB / 18.8 MB | 0.19% / 0.18%, 14.4 MB / 15.6 MB |
| lin-omarchy | 0.09% / 0.09% | 7.3 MB / 7.1 MB | not measured |

The process and sensors collectors run only while a client asks for them,
so an idle daemon costs what it did before.

## Effort

The port was done in one session. A coordinator wrote the foundation:
`util`, `series`, the interface headers, the Makefile and the test runner.
Four parallel agents then took one area each:

1. storage, CLI and daemon
2. the macOS collector
3. the Linux collectors, fs and the job tracker
4. the TUI

The agents were paused partway to free RAM on the Mac. The coordinator then
merged Zig main, committed the remaining work, ran every comparison and
installed the daemons.

Rough tool-call counts:
- coordinator: about 120
- storage, CLI and daemon: 125 or more
- macOS collector: 56
- Linux collectors: about 90
- TUI: unknown, because it was stopped before reporting

Wall time was about 2.5 hours from the first file to the installed daemons,
not counting the pause.

The catch-up to main (zig-fixes, panels, mouse and scrolling, the
importer) was one agent in one session, without sub-agents: about 420 tool
calls and about 1.5 hours of wall time, much of it waiting for agent-coord
leases on machines shared with the other ports' catch-ups. The TUI work
(panels and mouse) was the largest part; the xz decoder took little time
once Zig's decoder had been read, and the differential import test found
no differences on its first run.

As in the C port, most of the time went to byte-for-byte output: float
formatting, encoder tie-breaking and TUI layout rules. Very little went to
memory safety. The work there was in choosing saturate, wrap or reject at
each arithmetic step on untrusted data, which C++ does not help with.

# vitals-objc compared with vitals (Zig), vitals-rs, vitals-odin and vitals-c

vitals-objc ports vitals (Zig) to Objective-C with ARC and Foundation. The
parity target is Zig main, including the fix-ups, the sensors and process
boxes, mouse and touch input and `import-host-telemetry` (see "Catching up
with main" below). It follows vitals-c's structure, which already fixed the Zig
safety bugs listed in `testlangs/c/docs/COMPARISON.md`.

- The object graph is made of ARC classes: the registry, the database, the
  daemon and its clients, results, collectors, the job tracker and TUI views.
- Byte-level hot paths are plain C inside the `.m` files: the `VTCursor`
  reader, Simple-8b, the column codec and the TUI cell grid.

macOS uses the system runtime and Foundation. Linux uses GNUstep Base on
libobjc2, both built from source in the user's home directory (see below).

## Compatibility checks

| check | result |
|---|---|
| `recode` of every Zig chunk on the Mac (7 raw, 2 1m, 1 15m) | byte-identical |
| `rebuild-rollups` from Zig raw chunks, compared with Zig's own 1m/15m files | byte-identical |
| `testlangs/c/tests/compare-cli.sh`: 14 commands (fsck, status, export, summary, jobs) on a copy of Zig data | identical; `summary --json` differs only in `start`/`end`, because the two runs were 1 s apart |
| fsck and 4 exports of a 3000-file corrupted corpus (`fuzz-chunks`) | identical output, same exit code |
| WAL handoff (`testlangs/c/tests/handoff.sh`, 15 s per turn): objc→Zig→objc→Zig and Zig→objc→Zig→objc | no lost samples, identical exports |
| Zig `status`, `summary`, `jobs`, `export` and TUI `--dump` against the objc daemons (socket, and TCP :7785 on all three hosts) | work |
| objc `export`, `jobs` and `jobs --json` against the Zig daemons on all three hosts | byte-identical to Zig's own output |
| Linux series lists, scales, order and `info` lines (gpu-box: 92 series; nas: 86 series with APU and ZFS) | identical to Zig |
| an agent-coord job's `.jsonl` summary line (gpu-box) | byte-identical to the one vitals-zig recorded |
| TUI `--dump WxH`, compared with vitals-zig | see "TUI" below |

`summary` cannot be compared against a live remote daemon. In both
implementations it ignores `--until`, so two runs a second apart see
different windows.

### Parity harness (`parity/` on the parity-audit branch), Mac, `--quick`

| check | vitals-zig | vitals-objc |
|---|---|---|
| cli, flags (29 cases), flags-notty, `daemon --interval 0` | reference | identical (once the fixes below were in) |
| dump-fake btop, classic, jobs, fleet | reference | identical |
| daemon start, info keys, series, live stream | ok | identical |
| dumps against the real Zig and objc daemons | reference | identical |
| hostile-daemon (85 runs) | crashes 2 (SIGPIPE, Z1) | ok |
| hostile-client (41 probes) | 100 idle connections lock everyone out (Z2); one crash | the same idle lockout, no crash |
| stall 20 s then recover, sampling with no daemon | ok | ok |
| keys F1/F2/shift-arrow | fail | fail (the same behaviour, kept on purpose) |

Re-run after the catch-up (`parity/run.sh --quick vitals-zig vitals-objc`,
Mac, reference = installed vitals-zig from main): every check identical or
ok, including hostile-client (the idle lockout is fixed in both) and the F1,
F2 and shift-arrow keys (escape sequences are now parsed whole in both).

The harness found four objc differences, now fixed:

- the usage text had an extra `--listen` line and lacked the
  `import-host-telemetry` line;
- `--dump` parse errors used one generic message instead of Zig's error
  names;
- a missing `--config` file printed strerror instead of `NotFound`;
- a query for 65,535 names (11 MB answer) was dropped.

The last one is worth a note. Zig and objc both cap a client's pending
output at 8 MiB. Zig serves the 11 MB answer only by accident: its flush
loop moves the whole remaining buffer after every partial write, which
gives the reader time to drain the socket before the cap is checked. objc
now allows one full 16 MiB frame on top of the 8 MiB backlog.

## Linux: GNUstep built in the user's home directory (option a)

Neither libobjc2 nor GNUstep is packaged on the hosts, and nothing may be
installed system-wide. Option (a) worked: I built libobjc2 2.2.1, gnustep-make
2.9.2 and gnustep-base 1.31.1 with clang 23 into `~/.local/opt/gnustep` on
gpu-box. It took four build attempts, well inside the 45-minute timebox,
and the last, clean run took about 5 minutes of machine time
(`nice -n 10`, 2 jobs). The obstacles were:

1. `GNUstep.sh` fails under `set -u` (it reads `$ZSH_VERSION`).
2. clang 23 makes `-Wincompatible-pointer-types` and `-Wint-conversion`
   errors by default. That breaks gnustep-base's configure test for
   `-fconstant-string-class`, and then parts of the build. Passing
   `-Wno-error=…` in CFLAGS/OBJCFLAGS fixes both.
3. `NSBackgroundActivityScheduler.h` declares a `__block` instance variable,
   which current clang rejects. Deleting the qualifier with a one-line `sed`
   fixes it.
4. For a small daemon, the build was configured without TLS, libxml2, ICU,
   libdispatch and zeroconf. As a result there is no GCD on Linux, so the
   daemon uses a `poll(2)` loop on both platforms (one `@autoreleasepool` per
   iteration) rather than `NSRunLoop` and dispatch sources.

The binary's rpath is `$ORIGIN/../lib/vitals-objc`. On nas, which has no
GNUstep, deployment was two stripped files in `~/.local/lib/vitals-objc/`:
`libgnustep-base.so.1.31.1` (5.3 MB) and `libobjc.so.4.6` (0.2 MB). Their
remaining dependencies (libffi, gmp, curl, zlib, libstdc++) were already on
both Arch hosts. The build tree takes 131 MB, the install 19 MB and cmake
174 MB, all under `~/.local`.

Options (b), libobjc2 alone with our own root classes, and (c), macOS only,
were not needed.

## Safety

The C port's fixes carry over:

- queries answer `E BadRange` and `E TooLarge`;
- remote `interval` values are clamped to 1..86400;
- chunk starts outside ±2^62 are skipped;
- WAL deltas wrap;
- every float-to-int conversion goes through a saturating `vt_f2i`;
- every decoder reads through one bounds-checked `VTCursor`;
- the macOS IOReport, HID and CF objects are released (0 leaks over 120
  samples);
- the Linux fixes listed in the C document, with no fixed-size buffers and
  full-length name comparisons.

A raw-socket probe of the objc daemon sent `q` with `start = INT64_MIN,
end = INT64_MAX`, `q` with a 1-second step over 31 years, a truncated `k`, an
unknown request and a zero-length frame. The daemon answered `E BadRange`,
`E BadRange`, `E Corrupt` and `E UnknownRequest`, then closed the connection
on the bad frame. It kept running.

Sanitizer and fuzz results, all under ASan and UBSan with
`-fno-sanitize-recover`:

- `make test` passes on macOS and on gpu-box. It covers the codec, chunks,
  rollups, the WAL, frames, config and JSON, plus the Linux parsers fuzzed
  with 20,000 inputs and the hostile `state.json`/`live.state` tests.
- `fuzz-chunks -n 3000` (ASan) and `-n 100000` (release): 0 crashes.
- `fuzz-wal -n 3000`, which replays mutated WALs with valid CRCs: 0 crashes,
  all recovered.
- A daemon run under ASan, then probed and stopped with SIGTERM: clean.

### Zig bugs not in the earlier lists

- **Filesystem labels.** With three filesystems mounted at the same path, the
  third got the label `data-2-3` instead of `data-3`. Zig main fixed this,
  and the objc port now follows it (`data`, `data-2`, `data-3`).
- **NVML paging.** When it pages out NVML's init memory, Zig reads only the
  first 64 KiB of `/proc/self/maps` and takes the path as the sixth
  space-separated field, so paths containing spaces are cut. The impact is
  low.
- The daemon's `avg us/sample` figure is about 8 ms on a loaded gpu-box for
  both Zig and objc, while `bench-sample` measures 0.8 ms. The difference is
  time spent waiting on a machine at load 20–80, not a defect in either
  implementation.

## Catching up with main (branch objc-catchup, 7 December 2026)

The port started from Zig main 783f5bc. The catch-up brought it to current
main in five pieces, again following vitals-c's catch-up commits:

- the zig-fixes behaviours: idle clients closed after 30 s and evicted when
  all 64 slots are taken, 1 MiB requests, output back-pressure, `checkQuery`
  for the daemon-less CLI, `Corrupt` jobs replies, out-of-order import rows,
  filesystem label rules, the command after options and the `--dump` size
  message;
- process and sensors collectors on both platforms (`VTProcs.m`,
  `VTSensors.m`, SMC fans and battery power on the Mac, hwmon on Linux), the
  `p`/`P` and `n`/`N` requests and `[api] proc_args`;
- the process and sensors boxes in every btop layout, sort keys, `o`, the
  narrow host page, and the fleet's top process, 256 hosts, resolver thread
  and card-row scrolling;
- SGR and legacy mouse input with split reads and the 50 ms lone-ESC hold,
  clicks on release over the same target, wheel and drag scrolling, `^Z` and
  `SIGCONT`, and the mouse turned off on every exit path;
- `import-host-telemetry` with its own xz/LZMA2 decoder (`VTXz.m`).

| check | result |
|---|---|
| unit tests (ASan + UBSan), Mac | 109 tests, 0 failures |
| unit tests (ASan + UBSan), lin-big-omarchy (GNUstep) | 117 tests, 0 failures |
| `tests/compare-dump.py` against the same Zig daemon, Mac: 18 sizes × 26 modes (btop with panels, classic, jobs, fleet, zoom, privacy 1/2, ANSI, sort keys, `o`, `--keys` with SGR wheel/click/drag reports, `--scroll`, `--no-mouse`) | 468 of 468 byte-identical |
| the same on lin-big-omarchy (Linux process and sensor boxes) | 468 of 468 byte-identical |
| `tests/compare-import.py` 300 random import directories (valid, multi-block, two-stream, mutated `.htz`, torn `.csv`) | 300 of 300 identical in output, exit code and every chunk file (203 of them with decode or import errors) |
| pty check: mouse on/off around `q`, a click, `SIGTERM`, `SIGINT`, `SIGHUP`, `^Z` + `SIGCONT`, `SIGSEGV`, `SIGABRT`, and `--no-mouse` | the same as vitals-zig on the Mac and on lin-big-omarchy: mouse off before the alternate screen is left, termios restored, `^Z` restores the terminal and `SIGCONT` takes it back |
| `status` info keys of the new daemons on lin-big-omarchy and lin-omarchy, compared with the Zig daemons there | identical (`procs=`, `sensors=1`) |
| vitals-zig TUI against the objc daemon | process and sensors boxes filled |

Daemon cost of the installed daemons over 110 s, before (main 783f5bc port)
and after the catch-up, against the installed vitals-zig on the same host:

| host | objc before | objc after | Zig |
|---|---|---|---|
| Mac, M1 Pro | 0.17% CPU, 11.6 MB | 0.15% CPU, 11.2 MB | 0.16% CPU, 13.2–20.8 MB |
| lin-big-omarchy (NVIDIA) | 0.19% CPU, 23.8 MB | 0.21% CPU, 28.8 MB | 0.18–0.22% CPU, 20.0 MB |
| lin-omarchy (AMD APU) | 0.10% CPU, 13.9 MB | 0.09% CPU, 19.0 MB | 0.09% CPU, 6.4 MB |

CPU is unchanged: like Zig, the daemon scans processes only while a client
asks for them, and the hwmon files stay open between reads. On Linux the
RSS grew by 5 MB once, at startup, and then stays flat (sampled for several
minutes). It is anonymous heap; where it is allocated was not tracked down. Zig's RSS on the
Mac moved between 13 and 21 MB between runs, so the Mac numbers are noisy.

## zig-fixes2 copied (bbb632a, 7 December 2026)

The port copies the Zig fixes of branch zig-fixes2:

- the status line keeps up to 512 bytes and cuts a longer message on a
  UTF-8 boundary with "…" (`cut_text`/`fmtcut`; it dropped messages of 128+
  bytes); so do the jobs view's "REQUESTER LEASE" line (256 bytes) and the
  privacy-2 sensor labels (32 bytes; the group name was cut at 23 bytes
  without a boundary check before). The fleet footer now shows the whole
  status (it copied at most 255 bytes);
- the fleet's top-process name is cut to 32 characters and then to 32
  bytes on a character boundary. Before, 32 characters of a multibyte name
  (up to 128 bytes) were copied into the 33-byte `top_name`: Zig's RC1, a
  buffer overrun here (a hostile daemon's `P` answer could trigger it);
- `markDups` re-checks every host after each info frame (the earlier entry
  wins whatever answers first), and a hidden host drops its pending connect
  and lookup;
- `draw` clears `want_procs`/`want_sensors` every frame, so classic, jobs,
  fleet, `o` and too-small screens send no process or sensor requests, and
  the sort keys do nothing in the classic view;
- the process header below 35 columns is laid out as the rows;
- `VTXz.m` now walks the container as Zig's `xzText` does (it copied std's
  skipped checks on purpose): block header CRC32, reserved bits and sizes,
  each block's CRC32/CRC64/SHA-256 (own CRC64 and SHA-256), the index
  records, padding and CRC32, and the footer; any failure or cut is
  `ReadFailed`.

| check | result |
|---|---|
| unit tests (ASan + UBSan), with the Zig tests ported | Mac 117, lin-big-omarchy 125: all pass |
| `--dump` against the Zig daemon: 17 sizes (incl. 22–40 columns with the process box) × 10 modes; duplicate-host fleets; long socket paths, up to 600 columns | 200 of 200 byte-identical |
| import vs vitals-zig: `testlangs/cpp/tests/compare-import.py` 200 cases; every prefix and bit flip of six archives (4,070 files) | identical |
| xz fuzz under ASan + UBSan (lin-big-omarchy, a scratch harness over `xz_decode`: four seeds with each check type and three blocks, and the real host-telemetry archive) | 303,000 inputs, no reports |
| `parity/run.sh --quick vitals-zig vitals-objc` | identical or ok in every row, `flags` included (`host-unknown`) |

### Friction met while porting these features

- **C was the right source, not Zig.** The new code is mostly byte buffers,
  fixed-size tables and integer state machines (the mouse decoder, the xz
  decoder, the box planner). Translating vitals-c's C was mechanical, because
  Objective-C is a superset of C: `VTXz.m`, `VTPanels.m` and most of the
  btop planner are C with the C port's helpers renamed. Rewriting them as
  classes would have cost message sends in hot loops and bought nothing.
- **Two worlds meet at every boundary.** The C code passes `char *` and
  lengths; the objc core passes `NSData` and `NSString`. Each crossing
  (process names into the panel view, config values into the importer,
  daemon replies into `pview_t`) needed a small adapter, and each adapter is
  a place where `NSString`'s UTF-16 view and the bytes on the wire can
  disagree. Process names and sensor labels stay bytes end to end.
- **Signal-safe terminal restore.** The mouse-off sequence has to be written
  from signal handlers, a crash handler and an uncaught-exception handler.
  None of these may send Objective-C messages, so the terminal state moved
  out of the `VTTerminal` object into C globals that `VTTermLeaveNow()` reads
  with plain `write(2)`. The object is now a thin wrapper over that state.
  Objective-C exceptions are one more exit path than C has; an
  `NSSetUncaughtExceptionHandler` covers it.
- **Threads.** The fleet's resolver thread is a plain `pthread` with C11
  atomics, as in vitals-c. A GCD queue would be shorter on the Mac, but
  GNUstep's libdispatch is not part of the user-level build here, so the code
  stays portable.
- **Tests.** The C port's tests reach into structs (`f->hosts[0]`,
  `s.clients[i]->fd`). In objc these became `@public` ivars or readwrite
  properties on the internal classes, which widens their interfaces for the
  tests' sake. Test macros still need extra parentheses around message sends
  with commas.
- **Small API mismatches cost the most time.** The objc helpers differ from
  C's in small ways (`ucut` takes two arguments, `fill` returns -1 rather than
  0 on error, an unknown key must not count as a change). Each produced a
  dump difference or a hang that took longer to find than the code took to
  port.

Effort: one agent, no sub-agents, about 1 h 25 min of wall time (04:58 to
06:25 PST) and about 380 tool calls, most of the waiting in agent-coord
queues behind other ports' sweeps. The C catch-up commits made the port
largely mechanical; the time went to the test port, the Linux link error
(GNUstep ivar offset symbols named by type encoding: an ivar of a struct
pointer type that one file sees complete and another incomplete does not
link) and the verification runs.

## What Objective-C made easier and harder

**Easier**
- **IOKit and CoreFoundation on macOS.** These are the native language.
  `CFBridgingRelease` and `__bridge` hand CF objects to ARC, so the IOReport
  and HID objects that Zig leaks are released automatically.
- **Plumbing.** `NSJSONSerialization` (agent-coord `state.json`, the smart
  plug), `NSDictionary` indexes for series names and `NSMutableData` buffers
  replace hand-written C helpers. `NSJSONSerialization` also turns hostile
  JSON into an error rather than a crash.
- **Ownership.** ARC removes nearly every `free` in vitals-c. Ownership bugs of
  the kind the C port documents (decoder strings pointing into frame buffers)
  are impossible when names are `NSData` copies.

**Harder**
- **Strings are not bytes.**
  - `NSString` cannot hold invalid UTF-8, but series names, mount points and
    job keys are arbitrary bytes on disk and on the wire. They are kept as
    `NSData`. Anything shown falls back to Latin-1, which changes the bytes
    if they are turned back into a path.
  - `stringWithFormat:@"%s"` decodes with the system C-string encoding, not
    UTF-8, and `%-20@` does not pad. All column-aligned output therefore goes
    through C `snprintf` into a stack buffer.
- **Zig formatting.** Zig's `{d}` float formatting has no Foundation
  equivalent (`NSNumberFormatter` rounds differently), so the C port's
  `zfmt` came over unchanged.
- **Integers.** Overflow is as silent as in C. `NSUInteger` and `NSInteger`
  mix badly with `int64_t` and `size_t`. UBSan catches what review misses.
- **Message-send cost.** In the codec and the TUI cell grid each element
  would cost a dynamic dispatch, so those stay plain C arrays. The Linux
  collector uses `@public` instance variables on small internal classes to
  avoid property sends in the 1 Hz loop.
- **Autorelease pools.** A long-lived `poll` loop without an
  `@autoreleasepool` per iteration grows without bound. Under ARC the leak is
  silent until RSS is checked.
- **One global class namespace.** Two files that both define `VTJobRow`
  compile, and fail only at link time on Linux. Internal classes need
  prefixes.
- **Macros.** The comma in `[obj msg:a, b]` splits C macro arguments, so test
  macros need extra parentheses.
- **Warnings.**
  - Apple SDK headers under `-Wall -Wextra -Werror` need
    `-Wno-nullability-completeness` and its two siblings.
  - GNUstep headers trip `-Wstrict-prototypes` and need `-isystem`.
- **GNUstep and Apple Foundation differ.** For example,
  `NSJSONReadingFragmentsAllowed` is Apple-only, while
  `NSJSONReadingAllowFragments` exists on both. There is no `NSRunLoop`
  integration with dispatch on Linux. A class must not use the `+load`
  selector for an ordinary factory method, because the runtime calls `+load`
  at startup.

## Tool support

clang has first-class support on both platforms. The same compiler flags,
ASan, UBSan and `-Werror` work on macOS and Linux. `leaks --atExit` covers ARC
and CF objects on the Mac. On Linux, GNUstep ships no debugger integration
and no `leaks`, but ASan works with libobjc2 (the tests ran with
`detect_leaks=0`, because the runtime keeps class tables live until exit).

## Size and cost

| | Zig | C | Objective-C |
|---|---|---|---|
| source lines (cloc, code only) | 15,638 incl. inline tests (main) | 17,656 + 2,003 tests | 15,449 src + 1,982 tests |
| stripped binary, macOS arm64 | 1.1 MB | 330 KB | 450 KB |
| stripped binary, Linux x86_64 | 1.3 MB | 393 KB | 772 KB + 5.5 MB GNUstep libs |

On the Mac (M1 Pro) the build is `make -j10`, measured while six other port
agents kept the load average at 50–75:

| build | Objective-C |
|---|---|
| clean release (`-O2`) | 3.8 s |
| clean debug (`-O0 -g`) | 2.0 s |
| one-line edit in a `.m`, release | 0.7 s |
| one-line edit in a `.m`, debug | 0.3 s |
| edit in `VTCommon.h`, which every file includes, release | 4.7 s |
| `build/` after release and debug builds | 3.9 MB |

The Linux release build on gpu-box takes 7 s with `nice -n 10 make -j2`.

Daemon cost over the same 60 s on each host, objc vs Zig:

| host | CPU (objc / Zig) | RSS (objc / Zig) |
|---|---|---|
| Mac, M1 Pro (both scratch daemons, no clients) | 0.12% / 0.12% | 10.9 MB / 12.8 MB |
| Mac, M1 Pro (installed daemons; Zig also serves clients) | 0.27% / 0.22% | 11.8 MB / 27.6 MB |
| gpu-box, NVIDIA (installed daemons) | 0.15% / 0.15% | 25.6 MB / 22.5 MB |
| gpu-box, again after the main merge | 0.20% / 0.30% | 27.9 MB / 21.5 MB |
| nas, AMD APU + ZFS (installed daemons; Zig also serves TUI clients) | 0.08% / 0.45% | 41.7 MB / 33.2 MB |

On Linux, RSS is a few MB higher than Zig's, because the 5 MB gnustep-base
library and its class tables are mapped.

## TUI

`--dump WxH` was compared with vitals-zig (main) using fake daemons that
replay frames recorded from all three hosts. The comparison covered
10 sizes from 20x5 to 300x80 and 18 modes:

- live, zoom 1 to 4, and the jobs view;
- classic style, also at zoom 1 and 3, and at 80 columns;
- privacy 1 and 2, including classic at privacy 2;
- ANSI output, split view, and a btop theme file;
- fleet, also at privacy 1.

| run | result |
|---|---|
| Mac, all three recorded hosts, 540 dumps | 540 byte-identical |
| nas (Linux, GNUstep build), the same 540 dumps | 540 byte-identical |
| gpu-box | not repeated: its agent-coord queue was full (training jobs); the same binary as nas |
| `--dump` against the live objc daemons on gpu-box and nas, 120x40 | identical to vitals-zig |

Bad arguments behave like Zig main:

- `--zoom` above 4 prints "vitals: --zoom takes 0 to 4" and exits 2.
- A `--dump` size above 900x1000, or one that does not parse, prints
  `error: BadSize` and exits 1.

The hostile-daemon runs under ASan were clean: 350 dumps against fake
daemons serving truncated, oversized and NaN-laden frames.

TUI cost at 120x40 over 60 s on the Mac: objc 32 ms CPU and 8.2 MiB RSS,
Zig 25 ms and 7.9 MiB. The two wrote identical bytes to the terminal.

## Effort

A coordinator and three parallel agents did the port in one session:

- the coordinator: storage, protocol, daemon and CLI;
- the macOS collector;
- the Linux collectors with filesystems and job tracking;
- the TUI.

Because the C port exists, the storage work was largely transliteration.
Most of the coordinator's time went to the GNUstep build, matching Zig's
output byte for byte, and integration. The agents' time went to matching
Zig's TUI layout rules and comparing collector output on real hosts.

Tool calls: about 300 by the coordinator after the session was compacted,
58 for the macOS collector, 153 for the Linux collectors and 199 for the TUI.
Wall time was about two hours of active work, not counting a pause ordered by
the supervisor to free RAM. The GNUstep build took four attempts. The last,
successful run took about 5 minutes of machine time on gpu-box.

ARC versus manual retain/release was not measured. It would need a second,
non-ARC build of every class, which is not cheap. The daemon's hot paths are
plain C, so ARC traffic happens only on the per-tick object graph.

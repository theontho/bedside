# vitals-py (Python) compared with vitals (Zig) and the other ports

vitals-py is a full port of vitals. It was first written against Zig main
8ac1005 (with the hardening merge 8b786d5) and then caught up to Zig main
bbb632a, including zig-fixes2 (see "Catch-up to main" below); the parity
target is now main. It
covers:

- the daemon and collectors for macOS and Linux;
- the store and WAL;
- the CLI reports and `import-host-telemetry`;
- the TUI: btop and classic styles, plus the fleet and jobs views, zoom,
  the host cache and privacy levels;
- the process and sensors boxes, mouse, touch and scrolling.

It uses only the Python standard library. Like the other ports it was written
by Claude in one session, by reading the Zig source, so treat the effort
figures as indicative.

Hosts:

- **Mac:** an M1 Pro running Python 3.15.2 (Homebrew).
- **gpu-box:** a Ryzen 5600X with an RTX 3090, Arch, Python 3.14.8. It was
  heavily loaded by other agents' jobs during the measurements (load about 24).
- **nas:** a Ryzen 5 PRO APU with ZFS, Python 3.14.8.

## Catch-up to main (7 December 2026)

Branch `python-catchup`, from main fdc513f, with main bbb632a (zig-fixes2)
merged in during the work. Ported from the Zig changes since 8ac1005:

- **zig-fixes.** Daemon idle timeout (30 s) and eviction of the longest-idle
  unsubscribed client at 64; 1 MiB requests; 8 MiB back-pressure. The CLI
  checks queries in file mode and for CSV export. A bad jobs reply is
  `Corrupt`. The fs label rules (80 bytes, numbered duplicates, path and pool
  limits). The TUI: whole CSI/SS3 parsing, the reconnect status, the
  scroll-back bound at the longest retention, fleet "reconnected · waiting…",
  every address tried and DNS off the UI thread. A bad `--dump` size exits 2,
  and the command may follow options.
- **Process and sensors panels.** `procs.py` and `sensors.py`; daemon `p`/`n`
  requests and the `procs=`/`sensors=1` info keys; `[api] proc_args`; series
  `fan.N`, `batt.w` and `t.board`. The TUI boxes appear in every btop layout,
  with keys c/m/d/n/e, ↑↓ PgUp/PgDn and `o`, the privacy rules, and the fleet's
  top process.
- **Mouse, touch and scrolling.** SGR 1000/1002/1006 reporting is turned on
  only on a tty and only when wanted (`--no-mouse`, `mouse = false`). It is
  turned off on every exit, on signals (TERM, INT, HUP, QUIT) and on ^Z, and
  turned back on at SIGCONT. Mouse reports are parsed in SGR and legacy form,
  also across split reads, with a 50 ms hold for a lone ESC. Clicks act on
  release. The fleet scrolls by card rows (up to 256 hosts). The narrow host
  page scrolls. `--scroll N` and `--keys` work in dumps.

- **zig-fixes2** (the list "Behaviour the ports should copy" in
  `parity/REPORT.md`). A status line of up to 512 bytes, cut with "…"
  (`util.fmt_cut`, also for the jobs requester line and privacy-2 sensor
  labels). Fleet duplicates re-checked over all hosts after every info
  frame. No `p`/`n` requests outside the btop boxes (`App.draw` clears the
  wants). The process header without the pid column laid out as the rows.
  `import-host-telemetry` naming xz faults as Zig does: the stream header
  first (EndOfStream, NotXzStream, WrongChecksum), then ReadFailed for any
  cut, bad check, index or footer, unknown check type, or filter chain
  other than LZMA2 alone. liblzma verifies the checks, index and footer
  itself; only the filter chain and check type need a look of our own.
  The fleet top-process cut was already right, and CSV columns already
  grew by appending.

Nothing in the Zig diff was left out. Two parts of Zig had no Python
equivalent:

- **The crash handler** (SEGV, BUS, ILL, FPE, ABRT restore the terminal, then
  re-raise). A Python signal handler runs between bytecodes, not in signal
  context, so it cannot run during a fatal signal. Python's equivalent of a
  panic is an uncaught exception, and `run()` leaves the terminal in a
  `finally` block. A fault inside `ctypes` would still leave mouse reporting
  on.
- **The detached lookup thread with an atomic state.** A Python lookup
  thread writes its answer and sets an `Event`. A lookup the fleet no longer
  wants is dropped and freed by the garbage collector, so the three-state
  handshake is not needed.

### Checks

Against the installed vitals-zig built from main bbb632a, on the Mac and on
gpu-box (lin-big-omarchy):

- unit tests: 53 tests under `python3 -X dev -W error` on both; `mypy --strict`
  is clean for darwin and linux;
- `parity/run.sh --quick vitals-zig <python-catchup>`: every row identical
  or ok on both hosts (tables in `parity/REPORT.md`);
- a `--dump` sweep against fake daemons that answer `p`/`n`, over 20 sizes,
  25 key sets, `--scroll`, privacy, classic, `--no-mouse` and a 30-host
  fleet: 1,520 of 1,520 identical on each host;
- a pty check of the mouse modes (`q`, ^Z/fg, SIGTERM, ^C, `--no-mouse`,
  `mouse = false`): reporting on only when wanted and off at every exit,
  termios restored, the same as vitals-zig;
- `import-host-telemetry` over 155 crafted xz archives: the same output as
  Zig.

### Cost of the panels

Daemon CPU (share of one core), 40 s per phase. "panels" means one
subscribed client plus `p` every 2 s and `n` every 5 s:

| host (processes) | vitals-zig | vitals-py | vitals-py RSS |
|---|---|---|---|
| gpu-box (2,167), idle / panels | 0.23% / 1.23% | 0.28% / 2.00% | 32 MB |
| gpu-box (3,657), idle / panels | 0.25% / 2.29% | 0.33% / 3.24% | 35 MB |
| mac (~900), idle / panels | 0.18% / 0.29% | 0.10% / 1.14% | 28 MB |

Idle (no client), Python stays under 0.5% of a core. With the boxes open,
the cost is the process scan, which is mostly kernel time on Linux. A
`/proc` scan of about 2,200 processes takes 18.7 ms of CPU, roughly 1.4–1.6×
Zig. On macOS the `proc_pid_rusage` calls through ctypes are about 1.7 µs
per process; Zig makes the same calls without the ctypes layer. The Mac
figures were taken with a load average near 7 from other jobs. With the
boxes open, neither implementation stays under 0.5% of a core at these
process counts. At gpu-box's usual 566 processes (measured before the last
two optimisations), the panels phase was 0.70% for Python and 0.52% for
Zig; the scan alone is now 0.25–0.33%.

### Friction met while porting

- **`select.select` and `FD_SETSIZE`.** The Linux process scan keeps one
  `stat` fd open per process (as Zig does), up to the fd budget of about
  15,800. `select.select` raises `ValueError` for any fd number of 1024 or
  more. Every wait in the client, the daemon helpers and the fleet now uses
  `select.poll`.
- **No tagged unions.** Zig's `Act` (key, host, nav, procs) and `Key` unions
  became tuples that compare by value. They are less self-checking: mypy
  sees `tuple[Any, ...]`.
- **`ctypes` copies.** `create_string_buffer(256 KiB).raw[:n]` copies the
  whole 256 KiB buffer before slicing. That happened for every process row's
  command line on macOS. `ctypes.string_at(buf, n)` copies only `n` bytes.
- **Hot loops.** The `/proc` scan is mostly kernel time (generating
  `/proc/PID/stat` costs about 3.4 µs per process on gpu-box, in either
  language). Python adds about 3 µs per process for the loop itself. The
  parse is inlined, and `/proc/PID/io` is read only for processes that used
  CPU since the last scan.
- **Testing on a macOS pty.** Closing a tty waits until its output has been
  read, so the pty check must keep reading while the TUI exits. And
  `tcgetattr` fails once the session leader is gone, so a shell wrapper
  records `stty -g` before and after.
- **Fleet dumps with duplicate hosts depended on arrival order** in both
  implementations until zig-fixes2. The first sweep used 30 hosts over 4
  sockets and differed in 18 cases, with neither side wrong.
- **A module-level flag outlived its view.** `btop.bare` (sides off below
  40 columns) is a global in both implementations, but Zig's fleet draws
  its cards with its own frame function. Python's fleet reused `btop.frame`,
  so `f` from a narrow host view drew bare cards. Only `--dump --keys f` at
  16–34 columns found it.
- **The reference moved during the work.** zig-fixes2 was merged and
  `vitals-zig` was reinstalled at 06:12, partway through a sweep. Sweeps
  and harness runs were redone against the new build.
- **Shared scratch space.** Another agent's dump sweep ran in the same
  session scratch tree, and the fake daemons of one of mine died at about
  the time it started. A sweep now stops when a fake daemon exits, starts
  them in their own session, and counts a "no daemon" fallback as a
  difference.
- **A slow query path, already on main.** A pipelined 1.5 MiB burst
  (39,321 queries) took the Python daemon 4.2 s to read, against the
  harness's 5 s socket timeout. One harness run failed on it
  (`hostile-client-answers`, "timed out"). `add_raw_slots` walked the whole
  live ring for every query; it now visits only the slots in range, and the
  burst takes 1.2 s (Zig: 0.1 s).

## Compatibility checks

| check | result |
|---|---|
| `--dump` sweep (sizes 1x1 to 250x80, btop, classic, fleet, jobs, privacy 1 and 2, zoom 1 to 4, ANSI on and off), Zig vs Python against the same Zig daemon | 221 of 221 identical on each of the Mac, gpu-box and nas |
| Zig `status`, `summary`, `export` and TUI `--dump` against the vitals-py daemon, compared with vitals-py's own | byte-identical |
| WAL handoff: a copy of vitals-py's live data dir opened by a Zig daemon, then back by a vitals-py daemon | all rows survive in both directions; `export` from both clients identical |
| `import-host-telemetry` of the same synthetic archives (raw CSV, 1m and 15m) | log output and every chunk file byte-identical |
| `fsck` of chunks written by either | OK in both |

The comparison script retries a case once when the two runs land on
different daemon samples. The remaining diffs all went away on retry.

## Safety

### New Zig bug found

**`import-host-telemetry` panics on rows that are not in time order.**
In `testlangs/zig/src/import.zig`:

- `importRaw` computes `@intCast(@divFloor(times[row] - h, iv))` into a
  `usize`. A row whose time falls before the hour being filled is negative
  there, so the cast panics with "integer does not fit in destination type".
- The rollup path has the same bug: `span` is `times[rows-1] - start` and the
  bucket index is `times[r] - start`, so the panic follows when the last row is
  earlier than the first.

Reproduce with a `raw/*.csv` of `#cols t,cpu/10`, `3700,5`, `100,6`,
`7300,7`, or a `1m/*.csv` of `1000,5`, `100,6`. Both crash the reference build
of 8ac1005. vitals-py skips such rows and imports the rest. The existing lists
in the Rust and C comparisons cover the delta-overflow panic in `parseTable`,
not this one.

**Fleet top-process name (found again during the catch-up; fixed in
zig-fixes2 as RC1).** `onTop` cut the name to 32 code points, then copied
that many bytes into a 32-byte buffer. A daemon sending 40 × "é" crashed
the fleet ("index out of bounds: index 64, len 32", reproduced against the
installed build of fdc513f with a fake daemon). vitals-py cut to 32 bytes on
a character boundary from the start.

No other new Zig bugs turned up. The Zig behaviours that look like bugs but
are reproduced on purpose for byte-identical output are:

- text that overflows a fixed `bufPrint` buffer is dropped or becomes `?`
  (since zig-fixes2, the status line, the jobs requester line and privacy-2
  sensor labels are cut with "…" instead);
- `clamp` with NaN gives the upper bound;
- labels are cut by code points but advanced by bytes.

### What Python rules out, and what it does not

- **No memory corruption** outside `ctypes`. An out-of-range index or a bad
  cast raises an exception instead of corrupting memory or panicking. So every
  Zig panic on the hostile-input lists (the Rust, C and Odin comparisons) turns
  into a Python exception, unless the code saturates or rejects first as the Zig
  hardening merge does. The daemon catches exceptions per request and per
  sample tick, so a bad client or a bad reading cannot stop collection.
  Errors during startup are still fatal, as the NVML bug below shows.
- **Integers never overflow.** Where Zig wraps (WAL deltas, the codec) or
  saturates (`satI64`, `clampUsize`), Python has to mask or clamp explicitly.
  Otherwise a value that Zig would truncate silently grows into a bigint, and
  the chunk bytes differ. These spots were found by comparing bytes, not by
  crashes.
- **Float division by zero raises** `ZeroDivisionError`, where Zig gives inf
  or NaN. The TUI frame fuzzer found it: a hostile daemon reporting
  `mem.total=0` crashed the TUI. `graph.fdiv` now gives IEEE results at every
  division whose denominator comes from the network or from disk.
- **Variables are scoped to the whole function.** The worst bug of the port
  came from this. `mypy --strict` rejects a name that is re-bound with another
  type, so the loop variables were renamed. One rename (`f` to `fl` in the NVML
  `/proc/self/maps` scan) missed a use. Because `f` was still bound to the
  file object from the `with` block above, neither mypy nor the Mac tests
  noticed. The daemon then crash-looped at start on the NVIDIA host
  (`IndexError`, restarted by systemd every 5 s) until the deployment check
  caught it. In Zig or Rust that would not have compiled.
- **`ctypes` is unchecked.** IOKit, IOReport, IOHID, the SMC, Mach and NVML
  are all called through hand-written prototypes. A wrong `argtypes` or a
  missing `CFRelease` is as dangerous as in C, and no sanitizer covers it. The
  collector releases every CF object it creates, as the C port does.
- **`json` is more lenient than `std.json`.** It accepts NaN and Infinity,
  duplicate keys and lone surrogate escapes. The jobs view rejects all of them
  (via `object_pairs_hook` and `parse_constant`, plus a surrogate scan), so the
  same daemon replies show the same thing in both TUIs.

### Test and fuzz results

| run | result |
|---|---|
| `unittest` under `python3 -X dev -W error` (Mac and both Linux hosts) | 16 tests pass, no warnings |
| fuzzing with `FUZZ_N=5000` per target under `-X dev`: CRC-valid mutated chunks and WALs, mutated query results and TUI frames, jobs JSON, import tables | no exceptions besides the expected rejections. Before the fix the TUI target found the `ZeroDivisionError` above. |
| daemon under `-X dev`, then every client command against it (`status`, `summary`, `export`, `jobs`, `fsck`, every `--dump` mode) | no warnings or `ResourceWarning`s; clean shutdown |
| `mypy --strict` | clean: 40 files on darwin, 35 on linux |

## What Python made harder

- **Zig float formatting.** `{d}` prints the shortest round-trip digits and
  then rounds them half-up to the requested precision. Python's `repr` gives
  the same shortest digits, so `zfmt` rounds that string with `Decimal`, which
  needs a 1000-digit context for huge values. There is no `f32` type, so
  `f32()` rounds through `struct.pack('<f')`. `zfmt32` searches for the
  shortest decimal that survives that round trip, because the jobs spark and
  the TUI history are `f32` in Zig.
- **NaN semantics.** Zig's `@max`, `@min` and `std.math.clamp` differ from
  Python's `max`, `min` and comparisons when one side is NaN. Hostile frames
  make that reachable, so `fmax`, `fmin` and `fclamp` copy Zig's rules.
- **Bytes vs strings.** Zig works on UTF-8 bytes. Python strings carry
  invalid input as surrogate escapes, so width and cut functions (`ulen`,
  `ucut`) count them the way Zig counts bytes.
- **Speed.**
  - A sample costs 1.1 to 1.6 ms of CPU, against 0.6 to 1.0 ms in Zig.
  - Building a TUI frame is about 10 times slower.
  - Startup is about 40 ms of interpreter and imports before any work.

  None of this matters at a 1 to 2 s interval. The hot paths (the chunk codec,
  `Screen.flush`, and graph gradients with a 1/200-quantized color cache)
  needed care to keep idle CPU under 0.3%.

## What Python made easier

- No build. Install is a copy plus `compileall`, about 0.3 s on every host.
  The same files run on macOS and Linux.
- Tracebacks pointed straight at each mismatch in the dump comparisons. Most
  of the time went to matching Zig's formatting and layout rules, not to
  debugging crashes.
- `/proc` and `/sys` parsing, TOML-subset config and the reports are much
  shorter than in Zig: about 12,800 lines against 15,600.

## Size and cost

| | Zig (8ac1005) | Python |
|---|---|---|
| source lines (cloc, code only) | 15,638 (including inline tests) | 12,780 package + 283 tests + 27 install script |
| what is installed | 1.1 MB binary (macOS arm64), 1.3 MB (Linux x86_64) | 498 KB of source, 1.6 MB with bytecode, plus the interpreter |
| interpreter | none | Mac: Python.framework 3.15, 86 MB. Linux: `/usr/lib/python3.14`, 133 to 339 MB, plus a 6.3 MB `libpython3.14.so` (already part of the base system) |
| build / install | about 15 s ReleaseSafe build | about 0.3 s `install.sh` (0.34 s Mac, 0.29 s on each Linux host) |
| startup, `--version` / `status` (Mac, hyperfine) | 6.3 / 7.0 ms | 41.5 / 51.5 ms |
| TUI to first full frame (Mac, pty, against the Zig daemon) | 20 ms | 74 ms (110 ms against its own daemon) |

For comparison, the stripped binaries of the other ports range from 330 KB
(C, macOS) to 8.5 MB (Swift on Linux, with its runtime linked in statically).
Python has the smallest installed artifact of all of them, but it is the only
one that needs a 90 to 340 MB runtime.

Daemon cost over the same 60 s, with the vitals-py and vitals-zig daemons
running side by side. On Linux it is read from `/proc/PID/stat` (10 ms ticks,
so ±0.017%); on the Mac, from `ps` TIME.

| host | CPU (Python / Zig) | RSS (Python / Zig) |
|---|---|---|
| Mac, M1 Pro (2 s interval) | 0.25% / 0.17% | 21.0 MB / 16.7 MB |
| gpu-box, NVIDIA + RAPL + jobs (1 s) | 0.27% / 0.18% | 29.8 MB / 19.4 MB |
| nas, AMD APU + ZFS (1 s) | 0.17% / 0.13% | 47.1 MB / 16.4 MB |

`bench-sample` per sample:

| host | Python | Zig |
|---|---|---|
| Mac | 1.6 ms | 1.0 ms |
| gpu-box | 1.2 ms | 0.6 ms |
| nas | 1.06 ms | 0.8 ms |

Idle daemon CPU stays at 0.17 to 0.27% of a core, well under 1%. Most of
the RSS is the interpreter and module state.

The TUI at 160x50 over 30 s, measured with `VITALS_STATS` against the same
Zig daemon:

| | CPU | max RSS | frames | bytes written |
|---|---|---|---|---|
| Python | 142 ms (0.48% of a core) | 23.9 MB | 16 | 48.5 KB |
| Zig | 12 ms (0.04% of a core) | 8.0 MB | 16 | 44.6 KB |

The two runs were one after the other, so they drew different samples
and the byte counts differ. For the same data, the frames are identical
(see the `--dump` sweep).

## Effort

The port was done in one Claude Code session by a single agent, with no
sub-agents. It took about 2 h 50 min of wall time (22:00 to 00:50) and about
370 tool calls, including deployment and measurement on three hosts. The time
went roughly as follows:

- about 40%: matching the TUI (btop, fleet and jobs views) byte for byte;
- about 20%: the store, codec, WAL and float formatting;
- about 20%: the collectors (ctypes bindings for the macOS frameworks and
  NVML);
- the rest: tests, fuzzing, mypy and the services.

`mypy --strict` took one pass of fixes, mostly type annotations on ctypes
results and renames of re-bound variables. One of those renames caused the
NVML crash described above.

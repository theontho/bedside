# vitals-py (Python) compared with vitals (Zig) and the other ports

vitals-py is a full port of vitals at Zig main 8ac1005, including the
hardening merge 8b786d5. It covers:

- the daemon and collectors for macOS and Linux;
- the store and WAL;
- the CLI reports and `import-host-telemetry`;
- the TUI: btop and classic styles, plus the fleet and jobs views, zoom,
  the host cache and privacy levels.

It uses only the Python standard library. Like the other ports it was written
by Claude in one session, by reading the Zig source, so treat the effort
figures as indicative.

Hosts:

- **Mac:** an M1 Pro running Python 3.15.2 (Homebrew).
- **gpu-box:** a Ryzen 5600X with an RTX 3090, Arch, Python 3.14.8. It was
  heavily loaded by other agents' jobs during the measurements (load about 24).
- **nas:** a Ryzen 5 PRO APU with ZFS, Python 3.14.8.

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
In `src/import.zig`:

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

No other new Zig bugs turned up. The Zig behaviours that look like bugs but
are reproduced on purpose for byte-identical output are:

- text that overflows a fixed `bufPrint` buffer is dropped or becomes `?`;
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

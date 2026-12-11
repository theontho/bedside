# vitals-cs compared with vitals (Zig) and the other ports

vitals-cs is a full port of the Zig program (testlangs/zig, Zig 0.17.1) to
C# 14 on .NET 10: the storage format, wire protocol, CLI, config, daemon,
collectors (macOS and Linux), reports, `import-host-telemetry`, and the TUI
(btop and classic views, fleet, process and sensors boxes, mouse, history
zoom, jobs view). It uses only the base class library; native code is
reached through source-generated P/Invoke (`[LibraryImport]`),
`NativeLibrary` and unmanaged function pointers. The shipped build is
NativeAOT.

## Compatibility checks

| check | result |
|---|---|
| Zig float formatting (`{d}`, `{d:.0}`..`{d:.3}`, f32) on 4000 values printed by Zig 0.17.1 | identical (unit test with Zig's output as test data); Ryu port with Zig's integer fast path |
| collector series names, order and scales vs `vitals-zig bench-sample` | identical on the Mac (M1 Pro, 66-68 series depending on attached devices) and gpu-box (92 with RAPL) |
| collector info lines and the sensors list (`N`) vs the Zig daemon | identical apart from live readings |
| jobs `.vjs` blocks written by the Zig daemon, decoded and re-encoded | byte-identical |
| `summary`, `jobs`, `export`, files mode and daemon mode, 45 cases on a copy of real data | identical (only `end` of `summary --json` and relative `--since` drift between runs) |
| `import-host-telemetry`, 260 random corpora (mutated xz archives and CSV, the cpp port's `compare-import.py`) | output and every chunk file identical |
| xz decoder: 800 truncations and bit flips of 15 archives | same result and error name as Zig in all 800 |
| TUI `--dump`/`--dump-ansi` against fake daemons: btop (16 sizes 16x2..200x55, zoom 1-4, privacy 0-2, three hosts, btop.conf themes), classic, jobs, fleet (144 cases) | byte-identical |
| `parity/run.sh` (full, not `--quick`) on the Mac and gpu-box | see below |

## Parity harness

`parity/run.sh vitals-zig vitals-cs` (full run, NativeAOT binary), on the
Mac (M1 Pro, macOS 27) and gpu-box (Ryzen 5600X, RTX 3090), each with the
same 6-hour data fixture for the CLI checks:

| check | Mac | gpu-box |
|---|---|---|
| cli, flags, flags-notty, flags-daemon-interval0 | identical | identical |
| dump-fake-btop / classic / jobs / fleet, dump-real-history | identical | identical |
| daemon-start, daemon-info-keys, daemon-series, daemon-live | identical / ok | identical / ok |
| dump-real-daemon-vitals-zig, dump-real-daemon-vitals-cs | differs 1/12 (live process rows, see below) | differs 1/12 (same) |
| hostile-daemon (125 cases) | ok | ok |
| hostile-client (41 cases), hostile-client-answers | ok, identical | ok, identical |
| hostile-auth | reference only (Zig has no auth: "differs 18/22" for Zig itself) | same |
| stall-recover, nodaemon-dump, nodaemon-pty | ok / identical | ok / identical |
| keys: shift-right, F1, F2 | ok | ok |

The one `dump-real-daemon` case that differs is the 160x50 btop dump, whose
process box lists the live daemons themselves: the harness rewrites the
binary's own name to `vitals`, so `vitals-zig daemon` reads `vitals daemon`
in Zig's dump and stays `vitals-zig daemon` in this one (and the other way
round). Even `summary --since 1d --json` was identical in these runs.

On gpu-box, `daemon-info-keys` and `daemon-series` need the setcap
`vitals-rapl` helper next to the binary (as for Zig); without it the daemon
reports `note.rapl=…` and has no `p.pkg`/`p.core`, as Zig does without it.

Fuzzing (NativeAOT build, both hosts): `fuzz-chunks -n 200000` (27,489
decoded, 172,511 rejected, 0 crashes; 25 s on gpu-box) and `fuzz-wal -n 20000`
(20,000 recovered, 0 crashes).

## Safety: overflow, and Zig bugs not copied

`CheckForOverflowUnderflow` is on for the whole build, because Zig's
ReleaseSafe panics on integer overflow and on lossy `@intCast`. Checked
arithmetic and checked casts throw `OverflowException`, which the daemon's
request handler turns into an `E` frame (Zig would crash the daemon) and
which elsewhere ends the program like a panic. Zig's wrapping operators
(`+%`, `-%`, `*%`, `@truncate`) are written as `unchecked(...)`, and its
saturating ones (`+|`, `-|`, `*|`) as small helpers in `Z`. Bounds checks
on arrays and spans stand in for Zig's slice checks. The cost was one class
of build-time surprise: a `(byte)(crc ^ b)` in a CRC table loop throws until
it is marked `unchecked`.

Zig errors are a `ZErr` exception carrying the Zig error name, so messages
such as `error: Corrupt`, `E BadRange` and `ReadFailed` are the same text.

Places where Zig ReleaseSafe would crash and vitals-cs does not (each has a
unit test):

- `export` with `--until 9223372036854775807` and a negative `--since`: Zig
  computes `end - start` before its range check and panics; vitals-cs
  checks the ±2^62 range first (`BadArgs`).
- `import-host-telemetry`: a `#rows` count larger than the text, or delta
  sums that overflow, are `Corrupt` (Zig panics or runs out of memory);
  bucket spans over 2^22 in one segment are rejected (as Go), where Zig
  allocates gigabytes.
- jobs `readJobSeries`: a CRC-valid block starting near 2^61 overflows Zig's
  u32 step cast; block times are accepted only in [0, 2^40] (as Go).
  Float-to-integer conversions of recorded job values saturate.
- btop `cpuBox`: a battery text too long for its 24-byte buffer makes Zig
  slice `bt[0..len-1]` of an empty string; the tag is skipped.
- process box: the "min" unit of huge CPU times saturates instead of an
  `@intFromFloat` panic.
- The daemon serves a request frame of exactly 1 MiB, the documented
  maximum; Zig closes the connection because its check counts the 4-byte
  header.
- macOS: IOReport's subscription dictionary and the thermal notify token
  are released (Zig leaks them).

Zig behaviour kept on purpose, because output depends on it: fixed-size
`bufPrint` buffers (a value that does not fit prints as `""`, `"?"`, `"-"` or
`0` exactly where Zig's does), the 32-byte CPU name, `jobOfPid`'s substring
match, std.json's strictness (duplicate keys and lone surrogates fail the
whole parse; System.Text.Json would accept them), Zig's NaN rules for float
`@min`/`@max` (the non-NaN operand wins; `Math.Max` returns NaN), and Zig's
positive NaN (`double.NaN` has the sign bit set and Zig prints that as
`-nan`).

## Runtime settings

All measured with the final NativeAOT and JIT builds. Idle daemon: scratch
`--data`/`--socket`, no client, 60 s warm-up then a 300 s window, all
configurations side by side with the Zig daemon. GC knobs were varied with
`DOTNET_*` environment variables on the same binary.

Mac (M1 Pro, 2 s interval, load average 15-40 from other agents):

| configuration | CPU | RSS |
|---|---|---|
| Zig | 0.210% | 15.8 MiB |
| NativeAOT, chosen (workstation, non-concurrent GC) | 0.210% | 16.9 MiB |
| NativeAOT, concurrent GC (the .NET default) | 0.203% | 17.1 MiB |
| NativeAOT, `GCConserveMemory=7`, `GCHeapHardLimit=32 MiB` | 0.203% | 17.0 MiB |
| JIT, chosen | 0.243% | 52.5 MiB |
| JIT, .NET defaults (concurrent GC, TieredPGO) | 0.247% | 52.3 MiB |
| JIT, TieredPGO off | 0.223% | 51.1 MiB |

gpu-box (Ryzen 5600X, 1 s interval):

| configuration | CPU | RSS |
|---|---|---|
| Zig | 0.140% | 14.5 MiB |
| NativeAOT, chosen | 0.160% | 32.2 MiB |
| NativeAOT, concurrent GC | 0.160% | 32.2 MiB |
| NativeAOT, `GCConserveMemory=7`, `GCHeapHardLimit=32 MiB` | 0.163% | 32.3 MiB |
| NativeAOT, chosen + `DOTNET_GCgen0size=100000` (1 MiB) | 0.13% | 18.8 MiB |
| JIT, chosen | 0.203% | 71.0 MiB |
| JIT, .NET defaults | 0.220% | 71.0 MiB |
| JIT, TieredPGO off | 0.193% | 64.0 MiB |

The daemon's live heap is small and it allocates little per sample, so the
GC mode, `GCConserveMemory` and a heap hard limit (even 8 MiB) change nothing
measurable. What matters on Linux is the gen0 budget: .NET sizes it from the
L3 cache (32 MiB on the 5600X), and the idle daemon fills and keeps ~14 MiB
of 4 MiB GC regions committed before its first gen0 collection. A 1 MiB gen0
(`DOTNET_GCgen0size=100000`) brings it to 18.8 MiB with no CPU cost; 256 KiB
gives nothing more. `GCgen0size` has no public runtimeconfig name, and
NativeAOT ignores it (and `System.GC.Gen0Size`) as a
`RuntimeHostConfigurationOption`, so it is set in the service files. Server
GC is not available in a NativeAOT build that links the workstation GC
(`DOTNET_gcServer=1` is ignored), which is what a daemon wants anyway. The
non-concurrent GC is kept because it saves a thread and is never worse here.

TUI start-up on the Mac (hyperfine, 15 runs, against a scratch Zig daemon):

| | Zig | NativeAOT | JIT |
|---|---|---|---|
| `--version` | 7.4 ms | 7.6 ms | 36.2 ms |
| `status` (daemon query and data dir scan) | 7.6 ms | 9.5 ms | 50.8 ms |
| `--dump 120x40 --fleet` (connect, one frame) | 10.3 ms | 8.8 ms | 72.2 ms |
| peak RSS of that dump | 5.4 MiB | 7.7 MiB | 40.3 MiB |

NativeAOT passes the whole parity run and matches Zig's start-up and the
Mac's idle footprint, so it is the default. The JIT build costs 30-60 ms of
start-up and 35-40 MiB of RSS more for nothing in return here; it is only
convenient for `dotnet run` during development.

## What C# made easier, and what it made harder

Easier:

- P/Invoke is good. `[LibraryImport]` generates marshalling at compile time
  (AOT-safe), `NativeLibrary.TryLoad`/`TryGetExport` plus `delegate*
  unmanaged` function pointers made NVML, IOReport and IOHID dlopen-style
  loading short, and `fixed` buffers in structs map C structs (SMC's 80-byte
  `SMCKeyData`, `proc_bsdshortinfo`) one to one.
- `checked` arithmetic matches ReleaseSafe with one compiler switch, and
  `Int128`/`UInt128` covered Zig's i128 averages and parse accumulators.
- `Span<T>`, `stackalloc` and `BinaryPrimitives` kept the codec and the wire
  protocol allocation-free without unsafe code.
- `SHA256.HashData` (xz SHA-256 checks), `Dns.GetHostAddresses`,
  `PosixSignalRegistration`, `Random` with a seed, LINQ's stable `OrderBy`.
- NativeAOT gives a 2.5-2.8 MB self-contained binary that starts as fast as
  Zig's, with no runtime to install.

Harder:

- Strings are UTF-16. vitals is byte-oriented (Zig pads by bytes, cuts by
  bytes, prints series names as raw bytes), so the port keeps every string as
  one char per byte (UTF-8 read as Latin-1, helpers in `B.cs`) and converts
  only at the OS edges. It works and keeps output byte-exact, but non-ASCII
  literals need `B.U("…")`, and it is easy to call a BCL string API that
  would be culture- or UTF-16-aware (`InvariantGlobalization` and ordinal
  comparisons everywhere).
- Float formatting: Zig's `{d}` is Ryu shortest plus its own rules; .NET's
  "R"/"G17" differ in exponents and rounding, so the port carries a Ryu port
  (`ZigFmt.cs`) with Zig's integer fast path and `{d:.N}` rounding.
- Variadic C functions. On Apple arm64 variadic arguments are passed on the
  stack, so a plain P/Invoke of `open(path, O_CREAT, mode)`, `fcntl(fd,
  F_SETFL, O_NONBLOCK)` or `ioctl(fd, TIOCGWINSZ, &ws)` silently passes
  garbage. The wrappers in `Libc.cs` pad the call so the variadic argument
  lands in the first stack slot. This cost an hour before it was understood
  (file modes and non-blocking sockets were wrong only on the Mac).
- No fork. Forking a multithreaded .NET process is unsafe, so `nettop` and
  the RAPL helper are started with `posix_spawn` (same fds and environment as
  Zig's fork/exec).
- Signals: `PosixSignalRegistration` runs handlers on a runtime thread, can
  not catch SIGSEGV/SIGBUS, and .NET handles SIGTSTP itself, so ^Z restores
  the terminal, stops with SIGSTOP and retakes it on SIGCONT. A crash signal
  cannot restore the terminal (as in Go); ordinary exceptions do
  (`Tui.EmergencyRestore`).
- Names: a member cannot share the name of its enclosing type or a nested
  type, so mechanical names from Zig clashed (`Grid_`, `Kind_`, `Plan_`,
  `ProcessUtil_`, `Tree_`) and a method `Jobs` in `Report` hides the `Jobs`
  class (`global::Vitals.Jobs`).
- The codec `Reader` is a struct for speed, so it is passed by `ref`
  everywhere; positional patterns on nullable tuples need explicit types;
  `"\x1b"`-style escapes take up to four hex digits (`"\x01b"` is one char).
- Toolchain friction: the Homebrew SDK's apphost cannot find the runtime
  without `DOTNET_ROOT` (the parity harness's clean environment hit this with
  the JIT build: exit 131); Homebrew's SDK adds `-lssl -lcrypto -lbrotli` to
  NativeAOT links (needs `LIBRARY_PATH=/opt/homebrew/lib` and
  `-dead_strip_dylibs` to avoid shipping a dependency on Homebrew OpenSSL);
  NativeAOT downloads the ILCompiler package from nuget.org; an XML comment
  in a csproj cannot contain `--`; analyzer rule CA2014 (`stackalloc` in a
  loop) is an error under `TreatWarningsAsErrors`.
- No xz and no CRC in the BCL without packages: `Xz.cs` (about 450 lines, a
  port of Zig 0.17's std lzma/lzma2 decoder, so it accepts and rejects what
  Zig does) and hand-written CRC32 (slicing-by-8, as every port without a
  standard-library CRC-32) and CRC64.
- std.json is stricter than System.Text.Json (duplicate keys, lone
  surrogates), so jobs state and report JSON use small strict parsers.

## Size and cost

| | Zig | C# |
|---|---|---|
| source lines (cloc, code only) | 21,565 incl. tests | 22,524 in `src/` + 4,813 in `tests/` (62 files) |
| release binary, macOS arm64 | 1.4 MB (1,447,864 bytes) | 2.5 MB NativeAOT (2,530,840 bytes); JIT: 0.5 MB dll + the 70 MB shared runtime |
| release binary, Linux x86_64 | | 2.8 MB NativeAOT (2,829,880 bytes; links only libc and libm) |
| clean release build, Mac | 28.7 s (`zig build -Drelease`) | NativeAOT 13.5 s, JIT 8.7 s |
| rebuild after a one-line edit, Mac | | NativeAOT 11.1 s, JIT 3.9 s |
| clean NativeAOT build, gpu-box | | 13 s (including restore) |
| unit tests | | 188, 17-24 s (`dotnet run --project tests`) |

Build times on the M1 Pro were taken at load average 12-15 from other
agents.

## Tests

`dotnet run --project tests` (a self-contained console runner, no test
packages) runs 188 tests, all passing on the Mac and on gpu-box: every Zig
test in the ported modules plus tests for the traps above. Coverage includes
the 4000-value Zig float table; codec varints, zigzag, Simple-8b, every
column mode, 400 random columns and 20,000 garbage decodes; chunk round
trips, CRC, rollups, batches, 15m merges, scale 0 and absurd chunk starts;
WAL recovery with a torn tail, garbage WALs, overflowing deltas and absurd
headers; the daemon's idle-client eviction, the 1 MiB request and the 8 MiB
backlog; config saturation; the xz decoder against 256 archives made by the
`xz` tool; parsers for /proc, cgroups, hwmon and NVML; fake cgroup trees for
the jobs tracker; and TUI drawing with hostile names and values.

## Where the time went

About 5 hours of wall-clock time, with seven helper agents working in
parallel on separate modules after the foundation was in place (roughly 15
agent-hours in total):

- foundation (byte strings, Zig float formatting, libc layer, codec, store,
  WAL, protocol, config, daemon, CLI dispatch, dev commands) and the
  naming/conventions document that let the agents work independently: ~3 h;
- macOS collectors and process scanner 1.5 h; Linux collectors, NVML, RAPL
  and gpu-box setup 2.5 h; jobs tracker 1.5 h; reports, import and the xz
  decoder 3 h; TUI core 1.75 h; btop view and terminal 2.5 h; fleet, panels
  and jobs view 1.5 h (each including its own byte-for-byte comparisons
  against Zig);
- integration, the variadic-call bug, parity on both hosts, fuzzing, runtime
  measurements (the gen0 finding took the longest) and these docs: ~2 h.

Most of the agents' time went into reproducing Zig's fixed-buffer overflow
behaviour and std.json's strictness exactly, not into the main logic.

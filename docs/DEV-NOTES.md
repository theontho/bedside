# Development notes

Measurements and lessons from building vitals with Zig 0.17.1. The hosts are
named generically: **gpu-box** is a Ryzen 5 5600X (12 threads) with an RTX
3090, running Linux and kept heavily loaded by batch jobs during every
measurement. **nas** is a small Linux box. **mac** is an M1 Pro laptop on
macOS.

## Build

| | mac (M1 Pro) | gpu-box (niced, under load) |
|---|---|---|
| clean debug build (`zig build`, empty `.zig-cache`) | 6.9 s | 4.3 s |
| incremental rebuild after touching `tui.zig` | 3.3 s | — |
| clean ReleaseSafe build (`-Drelease`) | 13.7 s | 24.0 s |
| cross-compile `x86_64-linux-gnu` ReleaseSafe | 10.9 s | — |
| clean `zig build test` (compile + run) | 6.9 s | ≈2 s compile, 0.9 s run |

ReleaseSafe binaries are about 1 MB (`vitals`) and 250 KB (`vitals-rapl`).
`zig build release` builds the helper in ReleaseSmall. The compiler's own peak RSS for the test build is 160 to
330 MB. The CI on GitHub Actions (ubuntu-latest and macos-latest) takes
about 3 minutes per push, including a 8-second daemon smoke test.

## Code size

10 852 lines of Zig in `src/` (comments and tests included), plus about 600
lines of docs.

| area | files | lines |
|---|---|---|
| Linux collector: /proc, /sys, NVML, AMD gpu_metrics, RAPL helper | `collect_linux`, `parse`, `nvml`, `rapl_helper` | 1716 |
| macOS collector: Mach, IOKit, IOReport, IOHID, SystemConfiguration | `collect_macos`, `darwin` | 1072 |
| storage: codec, chunks, rollups, WAL, query | `codec`, `store`, `db`, `series` | 1924 |
| daemon and wire protocol, smart plug | `daemon`, `proto`, `plug` | 905 |
| per-job tracking and energy | `jobs`, `energy` | 1181 |
| TUI | `tui`, `jobsview`, `term` | 1910 |
| CLI reports, import, config, OS helpers | `report`, `status`, `import`, `main`, `config`, `sys`, `collect` | 2144 |

## Tests

There are 33 unit tests (`zig build test`). They cover:

- parsers for /proc and /sys text, using sanitized fixtures;
- codec round trips, including random data, all-missing columns and
  extreme values;
- chunk writing and reading, rollups and the WAL, including recovery from a
  torn tail;
- query bucketing; the protocol frame codec; the config parser;
- job blocks and agent-coord state parsing;
- the energy estimate, smart-plug JSON parsing, and host-telemetry parsing
  and name mapping;
- macOS temperature sensor classification.

The tests use a temp directory and never touch the real state.

Beyond the unit tests, the following were exercised on the real hosts:

- foreground daemons with temp data directories on gpu-box, nas and mac;
- the TUI against the local daemon, against a remote daemon over TCP and in
  standalone mode;
- `summary`, `jobs`, `export`, `status` and `fsck` against live daemons and
  against files;
- `import-host-telemetry` against a copy of two days of real archives on
  gpu-box.

Development commands, not documented in the usage text:

| command | does |
|---|---|
| `vitals chunk-stats FILE.vch` | bytes and bits per value for each series |
| `vitals bench-sample -n N` | times the collector, broken down by subsystem on macOS |
| `vitals bench-jobs` | times one job-tracker tick |
| `vitals bench-procs [-n N] [--sleep-ms MS]` | CPU per process scan and per 70-row `p` answer |
| `vitals --dump WxH [--zoom N] [--jobs]` | renders one TUI frame to stdout. CI uses it. |

## Footprint (measured)

CPU is the share of one core, from process CPU time over at least 15
minutes. RSS is from `ps`.

| | interval | CPU | RSS | per-sample cost |
|---|---|---|---|---|
| daemon, gpu-box | 1 s | 0.07 to 0.09% | 12.1 to 12.8 MB, 4.5 MB of it anonymous | 452 µs |
| daemon, gpu-box, with agent-coord job tracking | 1 s, jobs 2 s | 0.13% | 12.7 to 13.4 MB | about 1 ms per job tick |
| daemon, nas | 1 s | — | — | 674 µs |
| daemon, mac | 2 s | 0.17% | 11.3 MB | 2.5 ms, of which IOReport is 1.7 ms amortized |
| daemon, mac, with agent-coord job tracking | 2 s, jobs 2 s | +0.034 points (3 or 10 leases; 0 with none) | | 0.55 to 0.65 ms per job tick, of which the KERN_PROC_ALL snapshot is about 0.5 ms |
| TUI on the daemon, gpu-box | 1 s | 0.03% | 3.1 MB | |
| TUI standalone, gpu-box | 1 s | 0.27% | 29.8 MB | |

The per-sample costs on gpu-box and nas are the time to read and parse the
sources and append to the WAL. All rows are within the targets (Linux daemon
under 0.3% and 10 MB of anonymous memory, mac daemon under 0.3% and 15 MB,
TUI under 1% and 10 MB), with one exception: the standalone TUI on a machine
with an NVIDIA GPU loads NVML itself.

Where the memory goes on gpu-box:

- `nvmlInit` touches about 18 MB of anonymous memory next to
  libnvidia-ml and never reads it again. After init the daemon finds those
  mappings in `/proc/self/maps` and asks the kernel to page them out
  (`madvise(MADV_PAGEOUT)`, Linux 5.4+; a no-op without swap or zram). The
  amount is reported as the `nvml_paged_kib` info key. The standalone TUI
  does the same but measured 29.8 MB; the difference from the daemon was not
  investigated further (it is a fallback mode, and on the daemon the TUI
  uses 3.1 MB).
- What remains resident is mostly libc, libnvidia-ml text and one hour of
  open raw columns: 74 series × 3600 × 4 bytes is about 1 MB.

### btop view and the December collectors

Measured after the btop view, the new collectors (load5/15, CPU MHz,
per-core temperatures, boot time, net totals, swap as a disk, Linux memory
split) and the per-host TUI cache landed. TUI rows are a 160×50 pty for
120 s on the local daemon, release builds; daemon rows are process CPU
time over 600 s.

| | classic TUI | btop TUI | daemon CPU | daemon RSS |
|---|---|---|---|---|
| gpu-box (1 s) | 0.045%, 5.7 MB | 0.054%, 5.7 MB | 0.15% | 14.0 MB (5.4 MB anonymous) |
| nas (1 s) | 0.042%, 5.5 MB | 0.049%, 5.6 MB | 0.10% | 32.1 MB (24.7 MB anonymous, see below) |
| mac (2 s) | 0.021%, 8.3 MB | 0.023%, 8.4 MB | 0.21% | 12.5 MB |

The btop view costs about 10 to 20% more TUI CPU than classic (more cells
change per frame: braille graphs, per-cell gradient colours) and writes
1.4 to 2× the bytes; both stay far under the 1% target. Gradient colours
are quantized to 1/200 steps and the frame is diffed per cell, so a frame
is one SGR per colour change. `vitals bench-sample` puts the mac collector
at about 0.63 ms CPU per sample (IOReport 0.2 ms, battery 0.2 ms); on
gpu-box the new collectors were within noise of the previous build (0.9
to 1.2 ms vs 1.4 ms per sample under load). CPU MHz is read every 5 s
from `scaling_cur_freq`, per-core temperatures only where coretemp labels
them, totals and boot time are one parse of files already read.

The nas daemon's 24.7 MB anonymous memory is one 18.9 MB mapping made by
`libcuda` during `nvmlInit`: the NVIDIA libraries are installed but there
is no NVIDIA GPU, init fails, and the page-out done after a successful
init (see above) never runs. Not changed here.

The TUI keeps up to 10 hosts' state for `[cache] ttl` (default 15 min):
a directory, values and about 2.4 KB per graphed series per host (60 to
90 series), so a few hundred KB for three hosts. No daemon-side cache was
added: the daemon appends every sampled series to the store each
interval, so nothing it samples is "ephemeral"; info keys are re-sent on
connect and jobs persist on their own.

### Process panel cost

While a client shows the process box, the daemon scans every process
every 2 s (the TUI asks at that rate; the 10 s request window keeps the
scan going). Measured on gpu-box with about 2,200 processes (1,500 of them
idle children of a test program) and a btop TUI sorted by CPU: 1.0 to 1.4%
of a core, against 0.2 to 0.25% idle. Where it goes (`/proc/<pid>/io`
read and write counts, utime/stime, `perf -e cpu-clock:u`, and a C model
of the scan):

- 85% is kernel time. Generating `/proc/<pid>/stat` costs 3 to 9 us per
  process with cold caches (more when the box is loaded), whatever the
  reader does; listing `/proc` costs another 0.8 to 2 us per process.
  Every process must be read on every scan for the rates and the ranking
  to be right, so this is the floor at a 2 s period: about 0.4 to 0.5% of
  a core at 2,200 processes on gpu-box.
- The second `pread` per file (made only to see end of file) was 0.3 to
  0.8 us each; `openat` + `close` of `/proc/<pid>/io` for processes that
  ran was about 1.7 us each.
- User space (field parsing, hash maps, sorting) is about 15%.
- A 70-row answer costs 1.5 to 2 ms, mostly `/proc/<pid>/status` (for the
  user) at 10 to 20 us per row.

Branch zig-procs-cost reads each generated file with one `pread`, keeps
`/proc/<pid>/io` open like `stat` for processes that ran (a first reading
keeps none), parses `stat` without a tokenizer and splits the energy
estimate without hash lookups. Read syscalls per 2 s on gpu-box went from
7,039 to 3,980 (2,980 and 3,284 processes); CPU fell 4 to 8% (table in
parity/REPORT.md). The answers are byte-identical: old and new scanners
over the same mutating fake `/proc` give the same `P` payloads.

Branch zig-fixes3 halves the scan rate on hosts with many processes,
since the per-process kernel cost cannot be cut further: the daemon scans
every 2 s up to about 1,000 processes and every 4 s above (constants in
src/procs.zig: 4 s when a scan sees more than 1,100, 2 s again below
900, decided from the last scan so it does not flap). A first scan
without rates is followed by one 2 s later, so opening the box shows
rates as soon as before. Rates were already per second of the time
between scans; the Linux energy split now takes the mean package power
over that window instead of the last sample. The `P` header says
`interval=` and the TUI asks no more often than that, which also halves
the cost of building answers (`/proc/<pid>/status` per row). gpu-box
(2,200 to 2,500 processes, loaded, 120 s side by side): panels-open daemon
CPU fell from 1.32-1.33% of a core to 0.82-0.86%; above the idle 0.23 to
0.24% the panel's cost fell by about 45% (what is left includes serving
the TUI's live frames every second, which the period does not change).
nas (420 processes), the Mac (900) and gpu-box itself at 550 processes
are unchanged (table in parity/REPORT.md).

On macOS the scan is one `proc_pid_rusage` per pid (4.6 us each at 884
pids, about a third of them other users' and unreadable) and a 70-row
answer is 1.5 ms; nothing was changed. Sorting by network runs
`/usr/bin/nettop` once per 5 s: 15 to 17 ms of CPU in nettop per run
(about 0.35% of a core), 0.3 ms in the daemon for the fork. `posix_spawn`
saves nothing measurable; a long-running `nettop -L 0` costs far more
(about 1 s of CPU per sample), and no other source gives per-process
bytes without nettop's private entitlement.

### macOS job tracking cost

agent-coord leases on macOS are process trees (docs/FORMAT.md, "Job
files"). Per 2 s tick with jobs (thread CPU, `vitals bench-jobs`, M1 Pro,
about 1,040 processes): the `sysctl KERN_PROC_ALL` snapshot is 0.5 to 0.55
ms with cold caches (0.06 ms back to back), shared by all leases; walking
and reading the trees (`proc_pid_rusage`, about 1 us per process) is 0.03
ms for 3 small trees and 0.07 ms for 10; state.json is only `stat`ed
unless it changed. Alternatives measured cold: `proc_listchildpids` costs
0.12 ms for the first call and about 0.01 ms for each further tree node,
cheaper for one small tree but not for 10 leases or a build with 100
processes; `KERN_PROC_UID` saves little (746 of 1,037 processes were the
user's). The whole daemon over 300 s, side by side: jobs off 0.153% of a
core, on with no leases 0.150%, with 3 or 10 leases 0.187% (+0.034 points;
the snapshot is skipped when no lease has a pid). Linux's cgroup tracking
costs about +0.04. Per-process GPU time from IOAccelerator `AppUsage`
costs about 1.4 ms per read of 80 clients; it is not used (undocumented,
and lost when a client closes its Metal device).

## Storage size

Measured from sealed chunks with `vitals chunk-stats` (gpu-box under load):

| | gpu-box (Linux, 1 s, 74 series) | mac (2 s, 50 series) |
|---|---|---|
| sealed raw hour (measured) | 123 236 B for 3203 of 3600 slots | 36 001 B for 1132 of 1800 slots |
| raw per full hour (scaled) | ≈139 KB | ≈57 KB |
| **raw per day** | **≈3.3 MB** | **≈1.4 MB** |
| 1m tier per day (4 columns × 1440 buckets) | ≈360 KB | ≈280 KB |
| 15m tier per day (estimate: about 1/15 of 1m) | ≈25 KB | ≈20 KB |
| first year on disk (30 d raw + 1 y of 1m + 1 y of 15m) | ≈240 MB | ≈150 MB |
| steady state (30 d raw + 2 y of 1m + 10 y of 15m) | ≈450 MB | ≈320 MB |

The Mac numbers come from a partial first hour, because the test daemon started
mid-hour; they are scaled by the fraction of slots present. Most columns on
gpu-box end up in frame-of-reference mode (2): at 1 Hz on a loaded host,
consecutive deltas are as wide as the values' range.

Where the bytes go (gpu-box, `chunk-stats`):

- Disk and network rates, `mem.used`/`mem.avail`, `g0.pw`, `g0.sm`, `cpu`,
  `forks`, `load1` and the per-core `c.N` series are noisy at 1 Hz. They take
  8 to 15 bits per value and make up most of the chunk; the largest single
  series is an NVMe write rate at 15 bits per value.
- Temperatures, memory, GPU memory and power limits are nearly constant.
  They take under 1 bit per value; many are a single constant column.
- Missing stretches cost only the presence runs.

**The 1 MB/day/host target is not reached by the raw tier on a busy 1 Hz
host; the 1-minute and 15-minute tiers are far below it.** What was tried and measured on real chunks:

| option | effect on raw size | decision |
|---|---|---|
| deflate (`std.compress.flate`) over each encoded chunk | about 15% smaller | not used: the residual is noise, so a general compressor finds little; it adds a codec to the format spec and CPU at seal time |
| zstd | std 0.17 has only a decoder; an encoder would be a C dependency or a port | not used, for the same reason and to keep zero dependencies |
| quantize noisy series further (for example `c.N` to 2 %, rates to 2 significant digits, already done for rates) | about 2.25 MB/day | partly done; going further loses resolution that the TUI zoom shows |
| sample every 2 s | about half | configurable (`interval = 2`), not the default on Linux |

For comparison, host-telemetry's xz-compressed archives on the same host
use about 2.5 MB/day for about 64 metrics at 1 Hz (no per-core series). The size is dominated by the information content of
the noisy series, not by the container format.

Retention keeps the yearly total bounded: 30 days of raw data, plus
1-minute rollups for two years, plus 15-minute rollups. The projection is in
the table.

## Bugs and crashes, and how they were found

- **Stale job scope averaged 97.8 cores.** A job's cgroup had used CPU for
  hours before vitals started watching it, and the whole lifetime was
  divided by the observed time. Found by reading the `jobs` output on
  gpu-box against agent-coord's reservation. Fix: average only the CPU seen
  since discovery.
- **The job tracker took 0.25% of a core.** Found with the `bench-jobs`
  profile. agent-coord's `state.json` was parsed every 10 s, and two NVML
  per-process calls (1.4 and 1.6 ms) ran on every tick. Fix: re-read the
  state every 60 s, or immediately when an unknown scope appears, and query
  NVML processes every 10 s. Now 0.13%.
- **The macOS daemon took about 5.4 ms per sample, almost all in IOReport.**
  Found with the `bench-sample` breakdown. Filtering channels does not help;
  the cost is inside the driver. Fix: sample energy every 4 s and average.
  IOReport's counters update coarsely, so windows shorter than about 1 s
  read 0 W. That looked like a bug at first.
- **A full IOHID temperature scan took 75 ms.** Fix: select a subset of
  sensors once, then read those every 10 s.
- **A mounted disk image was counted as a disk on macOS.** Found in the TUI
  disk list. Fix: skip IOBlockStorageDriver devices whose protocol is
  "Virtual Interface".
- **The macOS TUI did not show Tailscale traffic.** The utun name differs
  per machine. Fix: classify interfaces by kind, using SystemConfiguration,
  rather than by name.
- **The WAL log flooded the test output** and looked like failing tests.
  Fix: a quiet logger in tests.
- **A wrong constant in the month-boundary test** (`monthStart`). Found by
  the test itself on the first run; the expected value was wrong.
- **With job tracking off, the daemon answered the jobs request with an
  empty body**, and the TUI's jobs view showed a parse error. Fix: always
  return `{"live":[],"done":[]}`.
- **A TCP listener that failed to bind was never retried**, so a daemon
  started at boot before Tailscale had its address stayed off the tailnet.
  Found by the reviewer of the first real install. Fix: failed listen
  addresses are retried every 30 s (tested with a port held busy for 12 s).
- **Found by the ports while catching up (fixed on zig-fixes2):**
  - the fleet's top-process name was cut to 32 *characters* and copied into
    a 32-*byte* buffer, so a daemon sending a long multi-byte name crashed
    the fleet view (`index out of bounds: index 40, len 32`). Now 32
    characters, then at most 32 bytes on a character boundary;
  - status messages over 128 bytes became empty (`bufPrint … catch ""`), so
    "cannot connect to …" vanished for a long address. The buffer holds
    512 bytes and a longer message is cut on a character boundary with "…"
    (`sys.fmtCut`, also used for the jobs view's requester and lease and
    the privacy-2 sensor labels);
  - fleet duplicates were checked only when a host's own info arrived,
    against hosts listed before it: if the later entry answered first, the
    machine showed twice. All hosts are re-checked after each info frame;
    the earlier entry always wins;
  - process and sensor requests continued after leaving the btop view
    (classic, too small) because only the btop view reset them; every draw
    resets them now. Sort keys pressed in the classic view no longer change
    the hidden process list's sort;
  - below 35 columns (no pid column) the process header drew its titles
    from x = 0 and wrote "Program" over them; it now follows the rows;
  - `import-host-telemetry`: std's xz decoder skips block checks and takes
    an archive cut inside a check field as a clean end (the block is lost
    with no error). The import now verifies every check, the index and the
    footer, and any cut is an error. CSV rows were appended by copying each
    column (quadratic memory in the arena: 11 GB for 9,065 rows); columns
    now grow as lists.
- **Development-environment problems, not bugs in vitals:**
  - the TUI was stopped by SIGTTOU when run in a background process group
    over ssh (use `timeout --foreground` with `ssh -tt`);
  - copying over a running binary failed with "text file busy";
  - an interactive `cp -i` alias hung a background copy.

There were no crashes (panics or segfaults) on the test hosts.

## Zig 0.17 / std API churn encountered

- `std.posix` no longer wraps most syscalls (`write`, `close`, `socket`, …);
  vitals links libc everywhere and calls `std.c`.
- `std.c.Stat` is `void` on linux-gnu, so mtimes come from
  `std.os.linux.statx` (`sys.mtimeNs`).
- `std.Thread.sleep` and `std.c.usleep` are gone; `usleep` is declared
  `extern`.
- `main` takes `std.process.Init` / `Init.Minimal`.
- `std.builtin.OptimizeMode` became `Optimize` with `.debug/.safe/.fast/.small`.
  The old capitalized names are deprecated declarations, not enum fields, so
  `.Debug` fails to compile.
- `-Doptimize=` was removed from `standardOptimizeOption`. Use `--release[=mode]`
  or `-Drelease`, which builds the preferred mode (ReleaseSafe here).
- `b.args` passthrough for `zig build run -- args` was removed.
- The array repetition operator `**` was removed; use `@splat`.
- `std.compress.zstd` decompresses only. `std.compress.flate` has a
  compressor, and `std.compress.xz` a decompressor that does not verify
  block checks (CRC32/CRC64/SHA-256 are TODOs) and ends cleanly on an
  archive cut inside a check field. `import-host-telemetry` therefore reads
  the xz container itself and uses only `std.compress.lzma2` from std.
- `@ptrCast` of a `dlsym` result needs `@alignCast`.
- "Pointless discard" (`_ = x;` for a used `x`) and "local variable is never
  mutated" are errors, not warnings.
- `std.Io.Reader` / `Writer` replace the old reader and writer interfaces;
  readers are built with `Reader.fixed(bytes)` and drained with
  `allocRemaining`.
- `zig init` writes a minimal stub only (use `-m`).

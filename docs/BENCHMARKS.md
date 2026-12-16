# bedside: optimization benchmarks and btop comparison

> A snapshot from December 2026, before 0.4.0. bedside was still called
> `vitals` (and `bedside-rapl` `vitals-rapl`), and it still tracked batch
> jobs and coding agents: the `jobs` and `agents` code, the `agents` command
> and the `bench-jobs` and `bench-agents` tools named below were removed in
> 0.4.0.

Measurements from 8 December 2026 on the same three machines used in
[SHOOTOUT.md](SHOOTOUT.md):

| name | hardware | OS | daemon interval |
|---|---|---|---|
| **Mac (M1 Pro)** | Apple M1 Pro, 10 cores (8P + 2E), 32 GB | macOS | 2 s |
| **gpu-box** | AMD Ryzen 5 5600X (6C/12T), 64 GB, NVIDIA RTX 3090; `vitals-rapl` helper | Linux | 1 s |
| **nas** | AMD Ryzen 3 PRO 5350GE (4C/8T), 32 GB, integrated Radeon, ZFS | Linux | 1 s |

All outputs in the CLI/storage rounds (`export`, `summary`, `fsck`, `agents`)
were verified byte-identical (or cost-identical to `$0.01`) against the
baseline before recording timings.

## 1. `vitals` vs `btop` (commit `8f5d149`)

Measured with [tools/bench-btop.py](../tools/bench-btop.py): both programs
run in a `160×48` `TERM=xterm-256color` / `COLORTERM=truecolor` PTY at
matching update intervals (`btop -u 2000` on Mac, `btop -u 1000` on Linux;
`vitals` draws all seven boxes including power and sensors). Each run warms up
for 5 s, then measures 25 s of steady-state CPU (share of one core), memory
(`phys_footprint` on macOS via `proc_pid_rusage`, `PSS` on Linux via
`/proc/PID/smaps_rollup`), and PTY bytes/s. Startup is the median of 5 runs
from `exec` to the first settled full frame.

### Steady-state CPU, memory and terminal output

| host (interval) | process | CPU (% of 1 core) | RSS | Private / PSS | PTY output |
|---|---|---:|---:|---:|---:|
| **Mac (M1 Pro)** (2 s) | `vitals` TUI | **0.09%** | 8.9 MB | **4.1 MB** (phys) | **7.9 KB/s** |
| | `vitals` daemon\* | 0.80% | 25.0 MB | 15.0 MB (phys) | — |
| | **`vitals` total (daemon + TUI)** | **0.89%** | 33.9 MB | 19.1 MB (phys) | **7.9 KB/s** |
| | `btop 1.4.8` (`-u 2000`) | 1.37% | 15.2 MB | **8.4 MB** (phys) | 14.2 KB/s |
| **gpu-box** (1 s) | `vitals` TUI | **0.04%** | 5.5 MB | **2.3 MB** (PSS) | **11.7 KB/s** |
| | `vitals` daemon + `vitals-rapl` | 0.44% | 26.7 MB | 19.8 MB (PSS) | — |
| | **`vitals` total (daemon + rapl + TUI)** | **0.48%** | 32.2 MB | **22.1 MB** (PSS) | **11.7 KB/s** |
| | `btop 1.4.7` (`-u 1000`, GPU on) | 1.24% | 32.3 MB | 32.3 MB (PSS) | 30.0 KB/s |
| **nas** (1 s) | `vitals` TUI | **0.04%** | 5.6 MB | **2.7 MB** (PSS) | **12.0 KB/s** |
| | `vitals` daemon | 0.44% | 11.7 MB | 8.9 MB (PSS) | — |
| | **`vitals` total (daemon + TUI)** | **0.48%** | 17.3 MB | **11.6 MB** (PSS) | **12.0 KB/s** |
| | `btop 1.4.7` (`-u 1000`) | 1.08% | 31.3 MB | 31.3 MB (PSS) | 29.5 KB/s |

\* On Mac, another live `vitals` TUI was already connected to the daemon
during the run (`0.78%` baseline daemon CPU serving live procs/sensors plus
2 s storage and coding-agent tracking); attaching the benchmark TUI added
`+0.02%` daemon CPU (`0.78% → 0.80%`). Linux idle daemon baselines with no
TUI attached: `0.27%` CPU / `18.6 MB` PSS on gpu-box (`+1.75 MB` for
`vitals-rapl`), `0.40%` CPU / `7.9 MB` PSS on nas.

### Startup latency (median of 5 runs)

| host | `vitals` (first byte / full frame) | `btop` (first byte / full frame) | speedup |
|---|---:|---:|---:|
| **Mac (M1 Pro)** | 17.7 ms / **30.4 ms** | 25.2 ms / 303.0 ms | **10.0×** |
| **gpu-box** | 2.6 ms / **6.2 ms** | 3.6 ms / 86.4 ms | **13.9×** |
| **nas** | 4.1 ms / **10.0 ms** | 5.7 ms / 54.0 ms | **5.4×** |

Summary:

- **CPU:** `vitals` total (daemon + TUI) uses **1.5×–2.6× less CPU** than
  `btop` while also recording compressed history, job cgroups/trees, coding
  agent logs, power and sensors. The TUI process itself uses **15×–31× less
  CPU** than `btop`, and extra concurrent TUIs share the daemon's scan.
- **Memory:** on Linux, `vitals` daemon + TUI combined uses **31%–63% less
  PSS** than `btop` (`11.6–22.1 MB` vs `31.3–32.3 MB`), with the TUI alone at
  `2.3–2.7 MB` PSS. On macOS, the TUI uses half of `btop`'s physical footprint
  (`4.1 MB` vs `8.4 MB`), while the daemon holds the ring, WAL and agent state
  (`15.0 MB`).
- **Startup & terminal I/O:** first full frame is **5.4×–13.9× faster**, and
  row-diffing cuts PTY bandwidth by **1.8×–2.6×**.

## 2. Optimization progression (`babf819` → `c116683` → `6dfa376`)

Three optimization rounds were landed on `main` while keeping zero new
dependencies, `overflow-checks = true`, and MSRV `1.88`:

- **Round 1 (`c116683`):** codec/CRC32 slicing-by-8, fast hash maps, buffered
  report/show formatting, Linux/macOS collector fast paths, daemon/TUI
  zero-allocation loops.
- **Round 2 (`6dfa376`):** `FileQuerySession` monotonic chunk cursor for
  multi-month stores, L3-resident time-sliced `export`/`summary` with compact
  4-byte `i32` slab + row-presence bitmap + 2-digit table formatting,
  pre-resolved `energy::WallPlan`, runtime-detected x86_64 `PCLMULQDQ`+`SSE4.1`
  hardware CRC32, single-IPC slow battery read on macOS, single-shot `pread`
  for small Linux sysfs/procfs files.
- **Round 3 (`6dfa376` / `8f5d149`):** continuous daemon and TUI internals —
  cgroup `.slice` stamp caching + single-shot `pread` + GPU PID cgroup cache
  in `jobs`, directory-mtime fast-path in `agents::discover`, zero-alloc
  `opendir`/`openat` + shared `kids` tree in `agents::procs`, single-buffer
  `write_ctx_json` in `agents::save`, single-shot `pread` + staggered-TTL
  `ProcMeta` cache in `procs::Scanner`, inline `MaxSrc`, borrowed `GpuRow`,
  and pre-sorted sensors in the TUI.

### CLI & storage workloads (interleaved medians, byte-identical output)

**gpu-box** (37 h 1 s store, ~50 MB CSV):

| workload | `babf819` | Round 1 (`c116683`) | Round 2 (`6dfa376`) | total speedup |
|---|---:|---:|---:|---:|
| `export --csv` (49.3 MB) | 2076.8 ms (22 MB/s) | 439.3 ms (107 MB/s) | **170.1 ms** (276.5 MB/s) | **12.2×** |
| `export --wall --csv` (50.1 MB) | 2175.0 ms (21 MB/s) | 471.6 ms (101 MB/s) | **189.6 ms** (252.1 MB/s) | **11.5×** |
| `summary` | 1402.8 ms | 149.4 ms | **76.1 ms** | **18.4×** |
| `summary --json` | 1389.1 ms | 148.9 ms | **76.2 ms** | **18.2×** |
| `fsck` | 33.1 ms | 17.6 ms | **15.6 ms** | **2.1×** |
| `bench-sample` (30 samples) | 501 µs/sample | 486 µs/sample | **463 µs/sample** | **1.08×** |

**Mac (M1 Pro)** (27 h 2 s store, ~12 MB CSV):

| workload | `babf819` | Round 1 (`c116683`) | Round 2 (`6dfa376`) | total speedup |
|---|---:|---:|---:|---:|
| `export --csv` (11.8 MB) | 485.7 ms (23 MB/s) | 60.8 ms (185 MB/s) | **48.4 ms** (231.8 MB/s) | **10.0×** |
| `export --wall --csv` (12.0 MB) | 505.1 ms (23 MB/s) | 64.9 ms (176 MB/s) | **53.7 ms** (212.9 MB/s) | **9.4×** |
| `summary` | 389.5 ms | 38.4 ms | **30.8 ms** | **12.6×** |
| `summary --json` | 387.2 ms | 37.8 ms | **30.3 ms** | **12.8×** |
| `bench-sample` | 495 µs/sample | 495 µs/sample | **456 µs/sample** | **1.09×** |

### Continuous daemon internals (`c116683` → `8f5d149`)

**gpu-box** (2,915 coding-agent logs, 7.8 GB history, live job tracking):

| workload | `c116683` | `8f5d149` | improvement |
|---|---:|---:|---:|
| `bench-jobs` `discover` (every 2 s) | 175 µs/tick | **25 µs/tick** | **7.0× faster** |
| `bench-agents` idle pass avg (every 5 s) | 535 µs CPU | **415 µs CPU** (0.0083% of 1 core) | **−22%** |
| `bench-agents` idle pass max (30 s discover spike) | 3,385 µs CPU | **2,649 µs CPU** | **−22%** |
| `bench-agents` live `g` request | 5,811 µs CPU | **5,132 µs CPU** | **−12%** |
| `bench-agents` backfill (7.8 GB, 308 day rows) | 13.84 s wall | **12.92 s wall** | **−7%** |

**Mac (M1 Pro)** (1,301 coding-agent logs, 2.7 GB history):

| workload | `c116683` | `8f5d149` | improvement |
|---|---:|---:|---:|
| `bench-agents` live `g` request | 2,116 µs CPU | **1,875 µs CPU** | **−11%** |

## 3. Round 4 (`#240`): daemon hot paths, TUI startup, and macOS collector

Measured on **Mac (M1 Pro)** (`--release`, interleaved medians, zero new
dependencies, `overflow-checks = true`, MSRV `1.88`):

- **Round 4 Part 1 (jobs, agents, TUI — PR #257):** macOS `kqueue`
  `EVFILT_VNODE` watcher and `FileStamp` for idle `leases`, `KERN_PROC_ALL`
  `p_comm` reads in `ProcTable::visit_comm`, O(1) prefix-type dispatch +
  zero-alloc SWAR `json::parse_filtered` + unzeroed `Tail` buffer reuse +
  `autofs`-safe `git_root_cached` in `agents`, and single-pass `ipv4_addrs` /
  no throwaway settle draws / batched `PROCS`+`SENSORS` in TUI startup.
- **Round 4 Part 2 (macOS collector):** `IFMIB_IFDATA` / `IFMIB_IFALLDATA`
  replacing `NET_RT_IFLIST2` (23.5× faster per-interface query and true 64-bit
  byte counters without 4 GiB wraparound), `notify_check` shared-memory guard
  before `notify_get_state` (+ `notify_cancel` on Drop), pre-resolved
  `sysctlnametomib` OIDs for memory pressure and swap, 5 s cadence for SMC
  display backlight (`PDBR`/`PBwo`), targeted `IORegistryEntryCreateCFProperty`
  in `read_battery_slow` (7.1× faster than copying the full
  `AppleSmartBattery` dictionary), skipping redundant CPU/GPU IOHID reads when
  AppleSMC supplies die sensors, `KERN_PROC_ALL` `visit_comm` in `scan_procs`
  (6.8× faster), single-`getfsstat` macOS `Fs` refresh, and zero-alloc
  `OnceLock` `CFString` keys + `CFArray` iteration across `parse_ioacc_dict`
  and `appenergy`.

### Part 1: `jobs`, `agents`, and TUI startup (Mac M1 Pro)

| workload | baseline (`main`) | Round 4 Part 1 | improvement |
|---|---:|---:|---:|
| `bench-jobs` idle `leases` (0 jobs) | 28–48 µs/tick | **6–9 µs/tick** | **3.1–5.3× faster** |
| `bench-jobs` idle total (0 jobs) | 29–51 µs/tick | **8–12 µs/tick** | **2.4–4.2× faster** |
| `bench-agents` cold backfill wall (5.93 GB / 1,717 logs) | 13.73 s | **5.19–5.37 s** | **2.6× faster** |
| `bench-agents` cold backfill CPU (5.93 GB / 1,717 logs) | 7.09 s | **3.63–3.66 s** | **1.95× faster** |
| `bench-agents` idle pass avg / max (20 passes) | 79 µs / 618 µs | **43–47 µs / 177–210 µs** | **1.8× avg / 3.0× tail** |
| `bench-agents` live `g` request CPU (11 sessions) | 1,955 µs | **840–1,001 µs** | **~2.0× faster** |
| TUI startup `first_byte` / `first_frame` (160×48, 7-run median) | 9.2 ms / 23.9 ms | **8.5 ms / 20.2 ms** | **−3.7 ms (−15.5%)** |

### Part 2: macOS collector `bench-sample` (Mac M1 Pro, interleaved medians)

| workload / phase | before (`56dab2b`) | after (Round 4 Part 2) | improvement |
|---|---:|---:|---:|
| `bench-sample -n 50 --sleep-ms 0` wall (7 pairs) | 538 µs/sample | **248 µs/sample** | **2.17× faster (−53.9%)** |
| `bench-sample -n 50 --sleep-ms 0` CPU (7 pairs) | 95 µs/sample | **51 µs/sample** | **1.86× faster (−46.3%)** |
| &nbsp;&nbsp;↳ `net` / `thermal` / `mem` / `battery` (hot) | 19 / 5 / 6 / 39 µs | **1 / 0 / 3 / 20 µs** | **19× / zero-IPC / 2.0× / 1.95×** |
| `bench-sample -n 20` (100 ms sleep) CPU (5 pairs) | 435 µs/sample | **344 µs/sample** | **1.26× faster (−20.9%)** |
| &nbsp;&nbsp;↳ `net` / `thermal` / `battery` (100 ms) | 64 / 27 / 117 µs | **12 / 2 / 89 µs** | **5.3× / 13.5× / 1.31×** |
| `bench-sample -n 10 --sleep-ms 1000` (1 Hz) wall (5 pairs) | 13,022 µs/sample | **12,060 µs/sample** | **−7.4%** |
| `bench-sample -n 10 --sleep-ms 1000` (1 Hz) CPU total (5 pairs) | 2,608 µs/sample | **2,299 µs/sample** | **1.13× faster (−11.8%)** |
| `bench-sample -n 10 --sleep-ms 1000` (1 Hz) CPU non-IOReport\* | 1,517 µs/sample | **1,142 µs/sample** | **1.33× faster (−24.7%)** |
| &nbsp;&nbsp;↳ `net` / `thermal` / `temps` (10 s slow tick) | 144 / 58 / 458 µs | **30 / 7 / 248 µs** | **4.8× / 8.3× / 1.85×** |
| `read_battery_slow` (every 10 s, P-core microbench) | 263.7 µs | **37.0 µs** | **7.1× faster** |
| `scan_procs` (every 30 s, 792 PIDs, P-core microbench) | 451.5 µs | **66.8 µs** | **6.8× faster** |

\* At 1 Hz, `IOReport` accounts for ~1,032–1,133 µs/sample avg (firing every
3.9 s); even a single-channel `Energy Model` subscription has a ~903 µs P-core
floor inside Apple's `AppleARMIODevice` driver, so the 9-channel filter is
already at the kernel floor.

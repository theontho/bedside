# vitals: the eleven-implementation shootout

vitals exists in eleven implementations that share one on-disk format, one
wire protocol, one CLI and one TUI: the Zig original (`src/`) and ports to
Rust, C, C++, Odin, Go, Nim, Swift, Objective-C, Python and TypeScript (Bun).
By December 2026 every port had caught up with Zig `main` (the history is in
[parity/REPORT.md](../parity/REPORT.md)), so they can be compared on the
same work. One language will be kept; this document collects the numbers
that decision needs.

The raw numbers behind every table are in [shootout/](shootout/) and the
scripts that produced them in [tools/shootout/](../tools/shootout/).

**Status of this document:** sections 4 to 6 (build, correctness and
safety, developer experience) are complete. Sections 1 to 3 (idle cost,
daemon + TUI cost, latency) and the overall ranking are being measured and
will be added next.

## Machines

| name | hardware | OS | daemon interval |
|---|---|---|---|
| **Mac (M1 Pro)** | Apple M1 Pro, 10 cores (8 performance + 2 efficiency), 32 GB | macOS 27.2 | 2 s |
| **gpu-box** | AMD Ryzen 5 5600X (6 cores, 12 threads), 64 GB, NVIDIA RTX 3090; RAPL helper installed | Arch-based Linux, kernel 7.2 | 1 s |
| **nas** | AMD Ryzen 3 PRO 5350GE APU (4 cores, 8 threads), 32 GB, ZFS | Arch-based Linux, kernel 7.2 | 1 s |

All three are working machines shared with other people's and agents'
jobs, not benchmark rigs. Every timed window records the load average, the
process count and the busiest other processes, and the runtime comparisons
run all eleven implementations side by side so they see the same
conditions. Heavy jobs went through the machines' job coordinator
(`agent-coord`): builds and parity runs with 4 cores and 4 GB reserved,
timed windows with the whole machine reserved.

Each port is installed as `~/.local/bin/vitals-<impl>` with its own daemon
(a LaunchAgent on the Mac, a systemd user unit with `Nice=5` on Linux), its
own data directory and socket, so each TUI and CLI talks to its own daemon.

## 1. Idle daemon cost

**Measured under load.** All eleven installed daemons, no clients (the
user's TUI walls were closed for the window), sampled every 10 s by pid
(`tools/shootout/sample.py`) for the same 15 minutes on all three hosts,
12:08:52 to 12:23:52 on 7 December 2026. CPU is process CPU time over the
window as a percentage of one core, with the lowest and highest of three
5-minute sub-windows in brackets when they differ; RSS is the mean and
maximum of the samples. The Mac samples every 2 s, Linux every 1 s. On
gpu-box each daemon also runs a `vitals-rapl` helper, which used 0.002 to
0.004% more and is not included. Data: [shootout/idle.csv](shootout/idle.csv),
raw samples in [shootout/raw/idle/](shootout/raw/idle/).

| host | load average (1 min): mean (min-max) | processes | what else was running |
|---|---|---|---|
| Mac (M1 Pro) | 8.9 (6.8-13.1) | 944-977 | another project's test suite (about 1.2 cores), a backup agent, the parity harness (4-core lease) |
| gpu-box | 5.4 (1.6-14.7) | 563-863 | other users' batch jobs (about 1.4 cores), a file indexer, the parity harness (4-core lease) |
| nas | 10.7 (5.5-15.2) | 416-449 | other users' jobs (Node and Python, about 1.4 cores) |

| port | Mac (M1 Pro): CPU % | Mac (M1 Pro): RSS MB mean / max | gpu-box: CPU % | gpu-box: RSS MB mean / max | nas: CPU % | nas: RSS MB mean / max |
|---|---|---|---|---|---|---|
| Zig | 0.180 | 12.8 / 14.8 | 0.182 (0.177-0.187) | 17.2 / 17.2 | 0.091 (0.087-0.097) | 7.8 / 7.8 |
| Rust | 0.171 (0.167-0.177) | 11.2 / 11.5 | 0.182 (0.177-0.187) | 15.3 / 15.3 | 0.092 (0.090-0.097) | 6.0 / 6.0 |
| C | 0.177 | 9.9 / 12.2 | 0.191 (0.187-0.200) | 14.0 / 14.0 | 0.094 (0.093-0.097) | 5.2 / 5.2 |
| C++ | 0.176 (0.173-0.177) | 10.4 / 11.2 | 0.184 (0.180-0.190) | 15.6 / 15.6 | 0.090 (0.087-0.093) | 8.1 / 8.1 |
| Odin | 0.169 (0.167-0.173) | 10.3 / 11.8 | 0.177 (0.170-0.183) | 17.2 / 17.2 | 0.088 (0.087-0.090) | 9.4 / 9.4 |
| Go | 0.211 (0.207-0.217) | 19.5 / 19.8 | 0.223 (0.220-0.227) | 29.6 / 30.4 | 0.140 (0.137-0.143) | 17.1 / 18.3 |
| Nim | 0.181 (0.180-0.183) | 11.0 / 13.8 | 0.182 (0.177-0.187) | 18.0 / 18.0 | 0.094 (0.093-0.097) | 10.7 / 10.7 |
| Swift | 0.189 (0.187-0.190) | 11.3 / 11.7 | 0.199 (0.197-0.200) | 20.2 / 20.2 | 0.097 (0.093-0.100) | 9.0 / 9.3 |
| Objective-C | 0.179 (0.177-0.180) | 10.4 / 11.6 | 0.203 (0.200-0.207) | 28.2 / 28.3 | 0.103 | 19.7 / 19.7 |
| Python | 0.248 (0.247-0.250) | 26.6 / 28.4 | 0.272 (0.267-0.283) | 37.2 / 37.2 | 0.168 (0.160-0.173) | 25.2 / 25.3 |
| TypeScript | 0.246 (0.233-0.267) | 113.7 / 119.9 | 0.454 (0.393-0.520) | 125.8 / 151.7 | 0.317 (0.240-0.410) | 77.3 / 100.8 |

Reading:

- **The eight compiled ports without a garbage collector cost the same**:
  0.17 to 0.20% of a core on the Mac and gpu-box and 0.09 to 0.10% on nas,
  within 0.03 points of each other. At this level the cost is the kernel
  and OS calls of sampling (IOReport and the SMC on the Mac, `/proc`, NVML
  and RAPL on Linux), which every port makes the same way.
- **Go** costs 20 to 55% more CPU and about twice the memory of the
  smallest ports (runtime, GC and goroutine stacks: 17 to 30 MB).
- **Python** costs 0.17 to 0.27%, 40 to 85% above the compiled ports, and
  25 to 37 MB.
- **TypeScript (Bun)** is the outlier: 0.25 to 0.45% of a core with the
  widest spread (JavaScriptCore's garbage collector runs in bursts) and 77
  to 126 MB resident, about 10 times the compiled ports.
- **Memory**: C, Rust and C++ are the smallest on Linux (5 to 16 MB); on the
  Mac all compiled ports are 10 to 13 MB. Objective-C on Linux carries
  GNUstep Base (20 to 28 MB). Every daemon is far below the project's
  targets (under 0.3% of a core and 15 MB on the Mac) except Python's and
  TypeScript's memory and TypeScript's CPU on Linux.

### Idle with many processes (gpu-box)

**Measured under load.** The same idle measurement on gpu-box alone, for 15
minutes from 12:42:48, with 1,700 idle `sleep` processes added (started by
`idle-window.sh` and killed by pid at the end). The parity harness and
other users' jobs were also running, at about 2.5 cores, and they raised
the count further. The window had a mean of 2,817 processes (2,290 to
4,778) and a load average of 9.2 (5.0 to 16.4). For about one minute, a
20-run crash reproduction of the Objective-C finding in section 5 also ran
on the machine. Data: [shootout/procs.csv](shootout/procs.csv).

| port | gpu-box: CPU % | gpu-box: RSS MB mean / max |
|---|---|---|
| Zig | 0.237 (0.233-0.243) | 17.5 / 17.5 |
| Rust | 0.239 (0.227-0.247) | 15.7 / 15.7 |
| C | 0.247 (0.237-0.253) | 14.5 / 14.5 |
| C++ | 0.241 (0.223-0.253) | 15.4 / 15.4 |
| Odin | 0.237 (0.220-0.250) | 18.5 / 18.5 |
| Go | 0.317 (0.303-0.327) | 29.7 / 31.0 |
| Nim | 0.242 (0.223-0.253) | 19.0 / 19.0 |
| Swift | 0.257 (0.233-0.277) | 20.5 / 20.5 |
| Objective-C | 0.266 (0.243-0.293) | 29.7 / 29.7 |
| Python | 0.348 (0.317-0.363) | 37.2 / 37.2 |
| TypeScript | 0.677 (0.587-0.723) | 121.8 / 146.4 |

Reading:

- With about 2,800 processes instead of about 600, every daemon costs
  0.05 to 0.06 points more (Go 0.09, TypeScript 0.22). Zig's code shows
  why: even with no client, the daemon walks `/proc` every few seconds to
  count processes and agent jobs (`scanProcs` in
  `src/collect_linux.zig`). The ports do the same, and the extra cost is
  that walk.
- The order between ports does not change. Memory does not grow with the
  process count.

## 2. Daemon + TUI cost

**Measured under load.** Each port's own TUI ran against its own daemon in a
detached tmux session of 160x48 (`tools/shootout/tui-window.sh`), all
eleven at once on each host, for the same 10 minutes on all three hosts
(12:25:28 to 12:35:28, after a 60 s warm-up). At 160x48 the btop view shows
the process box (sorted by CPU) and the sensors box; the final screen of
every TUI on every host was captured and had both. Sampling as in section 1,
with five 2-minute sub-windows for the spread. Data:
[shootout/tui.csv](shootout/tui.csv), raw samples in
[shootout/raw/tui/](shootout/raw/tui/).

| host | load average (1 min): mean (min-max) | processes | what else was running |
|---|---|---|---|
| Mac (M1 Pro) | 11.3 (4.0-24.8) | 975-1,003 | another project's test suite, Spotlight and media analysis, a backup agent, the parity harness |
| gpu-box | 4.4 (2.0-8.0) | 599-3,103 | other users' batch jobs (about 1.7 cores; the process count rose from about 600 to 3,100 for part of the window), the parity harness |
| nas | 8.9 (3.6-24.6) | 431-469 | other users' jobs (Python and Node, about 1 core) |

**The TUIs:**

| port | Mac (M1 Pro): CPU % | Mac (M1 Pro): RSS MB mean / max | gpu-box: CPU % | gpu-box: RSS MB mean / max | nas: CPU % | nas: RSS MB mean / max |
|---|---|---|---|---|---|---|
| Zig | 0.080 (0.075-0.083) | 7.9 / 9.0 | 0.052 (0.042-0.058) | 6.2 / 6.2 | 0.063 (0.058-0.067) | 6.1 / 6.1 |
| Rust | 0.090 (0.083-0.100) | 8.1 / 9.0 | 0.068 (0.058-0.075) | 5.1 / 5.1 | 0.082 (0.067-0.092) | 4.9 / 4.9 |
| C | 0.163 (0.158-0.175) | 7.0 / 7.6 | 0.107 (0.100-0.117) | 4.2 / 4.2 | 0.128 (0.125-0.133) | 4.2 / 4.2 |
| C++ | 0.075 (0.067-0.083) | 8.1 / 9.1 | 0.070 (0.067-0.075) | 7.4 / 7.4 | 0.087 (0.083-0.092) | 6.8 / 6.8 |
| Odin | 0.083 (0.075-0.092) | 8.8 / 9.2 | 0.067 (0.058-0.075) | 7.5 / 7.5 | 0.078 (0.067-0.083) | 6.7 / 6.7 |
| Go | 0.120 (0.117-0.133) | 17.1 / 17.2 | 0.088 (0.083-0.092) | 15.9 / 16.9 | 0.115 (0.108-0.125) | 12.4 / 12.8 |
| Nim | 0.117 (0.108-0.125) | 7.8 / 8.3 | 0.085 (0.083-0.092) | 5.9 / 5.9 | 0.098 (0.092-0.108) | 5.8 / 5.8 |
| Swift | 0.155 (0.150-0.167) | 9.4 / 10.3 | 0.098 (0.083-0.108) | 10.5 / 10.5 | 0.118 (0.108-0.125) | 10.2 / 10.2 |
| Objective-C | 0.168 (0.167-0.175) | 7.3 / 8.8 | 0.132 (0.125-0.142) | 18.3 / 18.3 | 0.155 (0.150-0.167) | 18.0 / 18.0 |
| Python | 1.062 (0.975-1.183) | 24.2 / 26.3 | 0.920 (0.858-1.042) | 21.9 / 22.1 | 1.217 (1.108-1.383) | 21.7 / 21.7 |
| TypeScript | 0.550 (0.458-0.650) | 129.8 / 158.0 | 0.572 (0.408-0.667) | 84.5 / 122.5 | 0.622 (0.367-0.750) | 89.0 / 122.6 |

**The daemons while each serves its own TUI** (process scans every 2 s, or
4 s above about 1,100 processes, plus the sensors list and live frames):

| port | Mac (M1 Pro): CPU % | Mac (M1 Pro): RSS MB mean / max | gpu-box: CPU % | gpu-box: RSS MB mean / max | nas: CPU % | nas: RSS MB mean / max |
|---|---|---|---|---|---|---|
| Zig | 0.545 (0.492-0.608) | 13.5 / 13.7 | 0.547 (0.417-0.692) | 17.5 / 17.5 | 0.290 (0.275-0.317) | 8.4 / 8.4 |
| Rust | 0.572 (0.533-0.642) | 12.4 / 12.4 | 0.610 (0.467-0.750) | 16.1 / 16.1 | 0.337 (0.308-0.375) | 6.5 / 6.5 |
| C | 0.642 (0.583-0.725) | 9.9 / 10.5 | 0.600 (0.467-0.742) | 14.5 / 14.5 | 0.332 (0.308-0.358) | 6.1 / 6.1 |
| C++ | 0.565 (0.525-0.625) | 11.4 / 11.4 | 0.585 (0.450-0.717) | 15.5 / 15.7 | 0.318 (0.292-0.350) | 8.4 / 8.4 |
| Odin | 0.553 (0.517-0.617) | 11.3 / 11.3 | 0.580 (0.450-0.717) | 18.1 / 18.9 | 0.313 (0.300-0.333) | 9.9 / 9.9 |
| Go | 0.590 (0.517-0.675) | 20.3 / 20.4 | 0.855 (0.625-1.083) | 29.7 / 31.1 | 0.583 (0.508-0.683) | 15.1 / 16.6 |
| Nim | 0.565 (0.517-0.625) | 11.8 / 11.8 | 0.620 (0.458-0.767) | 18.7 / 19.0 | 0.343 (0.325-0.375) | 10.6 / 10.6 |
| Swift | 0.618 (0.550-0.733) | 12.2 / 13.4 | 0.648 (0.500-0.792) | 20.7 / 20.7 | 0.370 (0.342-0.417) | 10.7 / 10.7 |
| Objective-C | 0.640 (0.600-0.717) | 10.5 / 11.2 | 0.612 (0.475-0.742) | 30.0 / 30.1 | 0.355 (0.325-0.400) | 20.6 / 20.6 |
| Python | 1.072 (0.983-1.192) | 26.9 / 28.3 | 0.935 (0.683-1.192) | 37.2 / 37.2 | 0.580 (0.542-0.642) | 25.2 / 25.2 |
| TypeScript | 0.795 (0.667-1.008) | 114.8 / 120.1 | 1.003 (0.908-1.133) | 111.1 / 156.6 | 0.840 (0.625-1.183) | 82.0 / 109.8 |

Reading:

- **TUIs.** Zig, C++, Odin and Rust draw the same frames for 0.05 to 0.09%
  of a core; Nim, Go, Swift, C and Objective-C for 0.09 to 0.17%. All are
  5 to 18 MB. Python's TUI costs about 1% of a core (10 to 20 times the
  compiled ports: building each frame in the interpreter), and
  TypeScript's about 0.6% with 85 to 130 MB resident.
- **Daemons with a client.** Serving the process and sensors boxes costs
  0.2 to 0.45 points more than idle for every compiled port (0.55 to 0.65%
  on the Mac and gpu-box, 0.29 to 0.37% on nas): the per-process kernel
  work of the scan, which every port does the same way. Go is level with
  them on the Mac but 40 to 80% higher on Linux; Python and TypeScript
  cost 1.5 to 2 times as much. gpu-box's spread is wide for everyone
  because its process count swung between 600 and 3,100 during the window.
- Every combination stays under the project's 1% TUI target except
  Python's TUI (about 1%), and Python's and TypeScript's daemons under a
  client reach 1% of a core.

### Fleet view (Mac only)

**Measured under load** (lighter: load average 4.5, 2.4 to 7.1, about
1,007 processes; a backup agent and the parity harness were running). Each
port's TUI with `--fleet`, 160x48, for 5 minutes (12:36:28 to 12:41:28),
all eleven side by side. Every TUI showed all three hosts (the Mac,
gpu-box and nas), so each TUI held three daemon connections: its own
daemon on the Mac and that port's daemons on the two Linux hosts. Only the
Mac processes were measured; the remote daemons' extra cost is not
included. Data: [shootout/fleet.csv](shootout/fleet.csv).

| port | TUI CPU % | TUI RSS MB mean / max | daemon CPU % | daemon RSS MB mean / max |
|---|---|---|---|---|
| Zig | 0.083 | 9.0 / 9.0 | 0.430 (0.417-0.433) | 14.1 / 14.1 |
| Rust | 0.103 (0.100-0.117) | 8.8 / 8.8 | 0.433 (0.417-0.450) | 12.8 / 12.8 |
| C | 0.120 (0.100-0.133) | 8.0 / 8.0 | 0.430 (0.400-0.450) | 10.7 / 10.7 |
| C++ | 0.097 (0.083-0.100) | 9.1 / 9.1 | 0.437 (0.400-0.467) | 11.7 / 11.7 |
| Odin | 0.103 (0.100-0.117) | 9.7 / 9.7 | 0.433 (0.417-0.450) | 11.7 / 11.7 |
| Go | 0.193 (0.183-0.200) | 17.1 / 17.2 | 0.470 (0.467-0.483) | 20.5 / 20.5 |
| Nim | 0.137 (0.133-0.150) | 8.3 / 8.3 | 0.440 (0.417-0.450) | 12.0 / 12.0 |
| Swift | 0.187 (0.183-0.200) | 9.7 / 9.7 | 0.463 (0.450-0.483) | 13.5 / 13.5 |
| Objective-C | 0.130 (0.117-0.133) | 9.4 / 9.4 | 0.437 (0.433-0.450) | 11.5 / 11.5 |
| Python | 1.883 (1.783-1.950) | 27.4 / 27.4 | 0.813 (0.783-0.833) | 28.4 / 28.4 |
| TypeScript | 0.553 (0.433-0.783) | 123.2 / 132.3 | 0.547 (0.533-0.583) | 121.8 / 121.9 |

Reading: the fleet view costs the compiled TUIs about the same as the
single-host view (0.08 to 0.19% of a core, 8 to 17 MB): three hosts' frames
are decoded but fewer rows are drawn per host. Python's TUI rises to 1.9%
of a core, the only TUI whose cost grows clearly with the number of hosts.
The local daemons cost less than in the single-host window (0.43 to 0.47%
for the compiled ports) because the fleet view does not show the process
box.

## 3. Latency

To be added.

## 4. Build, size and dependencies

### Build time

Clean release build and an immediate no-op rebuild, each port built from a
fresh copy of the source with **every compiler cache empty**: a new
`CARGO_TARGET_DIR` and build dir, `GOCACHE`, `--nimcache`, SwiftPM
`--scratch-path`, Zig local and global caches, and a fresh `build/` for the
Makefiles. Downloaded crates were reused (fetching is not building). 4 jobs
each, under a 4-core lease; two to three runs per cell, mean with the range
in brackets. Seconds. Script: `tools/shootout/build-times.sh`; data:
[shootout/builds.csv](shootout/builds.csv).

| port | clean, Mac | no-op, Mac | clean, gpu-box | no-op, gpu-box |
|---|---|---|---|---|
| Zig, empty global cache | 79.4 (73.1-84.6) | 0.2 | 136.0 (128.8-150.1) | 0.1 |
| Zig, std already compiled | 20.3 (20.0-20.6) | 0.2 | 25.6 (25.3-25.9) | 0.0 |
| Rust | 19.3 (19.2-19.4) | 0.1 | 28.4 (28.2-28.5) | 0.1 |
| C | 1.7 (1.6-1.7) | 0.1 | 4.1 (3.5-4.7) | 0.0 |
| C++ | 13.2 (13.0-13.5) | 0.1 | 50.8 (44.1-57.6) | 0.1 |
| Odin | 18.8 | 18.3 (17.8-18.8) | 37.0 (36.9-37.2) | 38.5 (38.2-38.9) |
| Go | 5.3 (5.1-5.5) | 0.1 | n/a | n/a |
| Nim | 5.8 (5.5-6.0) | 2.0 | 17.8 (17.4-18.1) | 2.5 (2.4-2.5) |
| Swift | 40.5 (38.5-42.6) | 1.5 (1.4-1.6) | 62.1 (59.9-64.4) | 0.6 (0.5-0.7) |
| Objective-C | 3.6 (3.5-3.7) | 0.1 | 5.0 (4.6-5.3) | 0.0 |
| TypeScript | 0.2 | 0.1 | n/a | n/a |
| Python (`compileall` only) | 0.3 | 0.2 | 0.4 | 0.2 |

Reading:

- **C and Objective-C build in a few seconds; TypeScript and Python have no
  real build.** Go is next (5 s on the Mac, its standard library included).
  Nim is fast because it generates C and compiles that with the system C
  compiler.
- **Zig's clean build is the slowest when its caches are empty** (80 s on
  the Mac, 136 s on gpu-box), because Zig compiles its standard library,
  `compiler_rt` and the build runner from source, which other toolchains
  ship prebuilt. With those already in the global cache (any second Zig
  project on the machine) the project itself takes 20 to 26 s, about the
  same as Rust's fat-LTO release build.
- **Swift and C++ are the slow compiled ports.** SwiftPM release builds are
  whole-module (a one-line edit costs nearly a full rebuild, swift/docs);
  C++23 headers under GCC 16 make gpu-box's C++ build 4 times the Mac's.
- **No-op rebuilds are instant everywhere except Odin**, which has no
  incremental build: every build compiles the whole program again (18 s on
  the Mac, 38 s on gpu-box), all in one LLVM thread.
- Go and TypeScript have no toolchain on gpu-box: their Linux binaries are
  cross-compiled on the Mac (Go with `zig cc` for the cgo part). gpu-box's
  Odin, C, C++ and Swift times are 1.5 to 4 times the Mac's (a 2020 desktop
  CPU with other jobs running against an M1 Pro).

Toolchains: [shootout/toolchains.csv](shootout/toolchains.csv). Zig 0.17.1,
Rust 1.96.1, Apple clang 21 / GCC 16.2.1 (C, C++), Odin dev-2026-12, Go
1.27.3, Nim 2.4.2, Swift 6.4 (Mac) / 6.2.1 (gpu-box), Objective-C with Apple
Foundation / GNUstep Base 1.31.1 on libobjc2 2.2.1 (built from source on
Linux), CPython 3.15.2 (Mac) / 3.14.8 (Linux), Bun 1.3.13.

### Size and what it needs at run time

The installed artifacts as they are on the hosts, in bytes. "Stripped"
strips the Linux binaries that were installed unstripped (Odin, Go, Swift);
the Mac binaries are already stripped. Data:
[shootout/binaries.csv](shootout/binaries.csv).

| port | Mac | gpu-box (installed / stripped) | needs at run time besides libc and the OS frameworks | third-party dependencies |
|---|---|---|---|---|
| Zig | 1.42 MB | 1.78 MB | nothing | 0 |
| Rust | 1.19 MB | 1.60 MB | libgcc_s (Linux) | 1 (`libc` crate) |
| C | 0.43 MB | 0.52 MB | nothing | 0 |
| C++ | 0.95 MB | 1.49 MB | libc++ / libstdc++ | 0 |
| Odin | 1.54 MB | 2.09 / 1.98 MB | nothing | 0 |
| Go | 4.57 MB | 5.41 / 4.97 MB | nothing (cgo for NVML on Linux) | 0 |
| Nim | 0.95 MB | 1.55 MB | nothing | 0 |
| Swift | 1.58 MB | 17.8 / 8.7 MB | the Swift runtime: part of macOS; linked statically on Linux (plus libstdc++) | 0 |
| Objective-C | 0.59 MB | 0.90 MB | Foundation (macOS); on Linux GNUstep Base + libobjc2 (5.5 MB, built from source and shipped next to the binary), which pull in about 30 more shared libraries (curl and its TLS and HTTP stack, gmp, libffi, ...) | 0 (the GNUstep runtime) |
| Python | 2.1 MB of source and bytecode | 2.1 MB | a Python 3.14+ interpreter (86 MB on the Mac, the system one on Linux) | 0 (standard library only) |
| TypeScript | 0.32 MB bundle + 63 MB `bun` | 102 MB (Bun runtime inside) | Bun 1.3 | 0 at run time; 2 for development (`typescript`, `@types/bun`) |

Reading: **C is the smallest by a wide margin** (430 to 520 KB), then
Objective-C and Nim and C++ under 1 MB on the Mac. Zig, Rust, Odin and Swift
(on the Mac) are 1.2 to 1.6 MB. Go is about 3 times that. Swift on Linux
carries its runtime (8.7 MB stripped), Objective-C on Linux needs a
GNUstep build nobody packages, and Python and TypeScript need an
interpreter or runtime of 60 to 100 MB. Every port kept to its language's
standard library: the only third-party package in any runtime is Rust's
`libc` crate (Rust dropped `lzma-rs` in its last round).

### Lines of code

Non-blank, non-comment lines from `tools/shootout/loc.py` (Rust and Zig
inline `test` blocks count as tests). Data:
[shootout/loc.csv](shootout/loc.csv).

| port | source | tests | total |
|---|---|---|---|
| Swift | 15,901 | 1,383 | 17,284 |
| Python | 16,484 | 1,368 | 17,852 |
| Nim | 15,105 | 3,001 | 18,106 |
| TypeScript | 17,115 | 1,543 | 18,658 |
| Zig | 17,333 | 3,549 | 20,882 |
| Odin | 18,171 | 3,145 | 21,316 |
| C++ | 18,765 | 3,436 | 22,201 |
| Rust | 19,538 | 3,785 | 23,323 |
| Objective-C | 20,997 | 4,188 | 25,185 |
| C | 21,269 | 4,003 | 25,272 |
| Go | 23,432 | 3,896 | 27,328 |

Reading: the spread is narrow for this much feature parity, 15,100 to
23,400 lines of source. Nim, Swift, Python and TypeScript are the most
compact; Go, C and Objective-C the longest (Go's explicit error handling,
C's hand-written containers and cleanup, Objective-C's C core plus class
wrappers). Test volume varies more than source volume (1,400 to 4,200
lines) and says more about how each port was tested than about the
language.

## 5. Correctness and safety

### Parity with the Zig reference

`parity/run.sh` in full (all ten groups, including `dump-hist`, with no
`--quick`) ran for all eleven installed binaries on the Mac and on gpu-box,
each run under a 4-core lease (about 1 h 35 min per host). The run compares
every port with the installed Zig binary over these groups:

- the CLI;
- flags;
- `--dump` frames against fixed fake daemons, in every view and size;
- history dumps;
- each port's real daemon (info keys and series, live frames, and every
  port's TUI against every daemon);
- 125 hostile-daemon cases (85 in the quick run) and 41 hostile-client
  cases;
- stall and recovery;
- no-daemon behaviour;
- key parsing.

Per-check results, without paths or example output, are in
[shootout/parity-mac.csv](shootout/parity-mac.csv) and
[shootout/parity-gpu.csv](shootout/parity-gpu.csv) (`tools/shootout/parity-csv.py`).

The score below leaves out the eleven `dump-real-daemon-<port>` rows. In
those rows each TUI renders the frame of a live daemon one after another,
so the values move between frames. The differences grow from left to
right in run order, whichever daemon is used, which shows they come from
timing rather than from any port.

| port | Mac: checks passed | gpu-box: checks passed | what differs |
|---|---|---|---|
| Zig | 21/21 | 21/21 | reference |
| Rust | 22/22 | 22/22 | none |
| C | 21/22 | 21/22 | `cli` summary-1d JSON (timing, see below) |
| C++ | 21/22 | 21/22 | the same |
| Odin | 21/22 | 21/22 | the same |
| Go | 20/22 | 19/22 | the same, plus `flags` (3 of 29: its help lists an extra `--listen` option) and, on gpu-box, `hostile-client-answers` (1 of 41: an empty job key gets a "no job" error, where Zig answers with data) |
| Nim | 21/22 | 21/22 | `cli` (timing; 2 of 26 on gpu-box) |
| Swift | 21/22 | 21/22 | the same |
| Objective-C | 21/22 | 20/22 | the same, plus on gpu-box `hostile-daemon`: **1 crash in 125** (SIGSEGV on a bit-flipped jobs frame, seed 3, jobs view) |
| Python | 21/22 | 20/22 | the same, plus on gpu-box `hostile-client-answers` (1 of 41: a pipelined 1.5 MiB request timed out on connect, under load) |
| TypeScript | 21/22 | 21/22 | `cli` (timing) |

Reading:

- **Every port passes every `--dump` frame comparison.** That covers 4
  views, 3 sizes and the history dumps, against fixed fake daemons, and
  the output must match Zig byte for byte. Every port also passes the
  stall, no-daemon and key-parsing checks, and the hostile-client checks
  for robustness: no crash and no hang with 41 malformed or abusive
  clients.
- **The `cli` difference is not a port difference.** `summary --since 1d
  --json` prints a window ending "now", and a port that runs one to three
  seconds after Zig gets a window that ends one to three seconds later.
  Rust happened to run in the same second as Zig.
- **The real findings are three:**
  - Objective-C crashed once on gpu-box (GNUstep), on one hostile
    bit-flip case. It passed the same case on the Mac, and 20 further
    runs of that case on gpu-box did not reproduce it, so it is
    intermittent: likely a read of a field that a corrupted frame left
    unset, depending on timing. It should be treated as a real
    memory-safety bug until it is found.
  - Go's daemon rejects an empty job key that Zig accepts. This is a
    small protocol difference.
  - Go has an extra `--listen` option in its help.
- Python's single gpu-box timeout came while that machine had about 2,400
  processes and other jobs running. It has not been reproduced and may
  come from the load.
- The previous recorded runs (parity/REPORT.md) also listed `keys` and
  `hostile-client` failures for the ports (Zig bugs Z2 to Z5). These are
  now ok for every port, because the ports took the Zig fixes.

### Safety model, sanitizers and fuzzing

What each language checks in the build that is installed, and what each
port ran on top (from the ports' COMPARISON.md files; counts are the largest
recorded run, not a sum):

| port | checks left on in the installed build | sanitizer / checker runs | fuzzing recorded |
|---|---|---|---|
| Zig | ReleaseSafe: bounds, integer overflow, float-to-int range, null and union tags (panic); no use-after-free detection | none beyond safe mode | chunk decoder 200,000 mutations; random column and WAL decodes in unit tests |
| Rust | bounds, overflow (`overflow-checks = true` in release), ownership and `Send`/`Sync` at compile time; 118 `unsafe` blocks, all at the C boundary | clippy | chunk decoder 200,000 mutations; 3,000-file corpus through `fsck` and `export`; random column (20,000) and WAL (200) decodes |
| C | none (overflow is silent; one bounds-checked reader for all decoding) | ASan + UBSan (`-fno-sanitize-recover`) on every unit test and on daemon/TUI runs; `leaks --atExit` 0 | `fuzz-chunks` 250,000, `fuzz-wal` 20,000; libFuzzer (xz 1.8 M runs, table and name mapping 26 M, process/sensor parsers 18 M, key parser 23 M) |
| C++ | none at run time (RAII, `std::expected`/`optional`; overflow silent) | ASan + UBSan on every unit test and daemon/TUI runs; `leaks` 0 | `fuzz-wal` 20,000, `fuzz-parsers` 1,000,000, `fuzz-chunks` 50,000, `fuzz-xz` 2,000,000 |
| Odin | bounds checks only; integers wrap, float-to-int unspecified, errors not forced | none | `fuzz-chunks` 200,000, `fuzz-wal` 20,000 |
| Go | bounds, nil, GC; integer overflow wraps | race detector on every test run, `go vet` | native fuzzing (codec 2.7 M runs in 60 s), xz 20,000 mutations, `fuzz-chunks`/`fuzz-wal` 3,000 each |
| Nim | `-d:release` keeps bounds, overflow, range and nil checks (Defect) | none needed for the checks; `leaks` 0 | `fuzz-chunks` 200,000, `fuzz-wal` 20,000, xz 303,000, parsers and jobs files |
| Swift | bounds, overflow and NaN-to-int traps in release; ARC | `leaks` 0 | `fuzz-chunks` 200,000, `fuzz-wal` 20,000, hostile daemon frames, 40 s of keys and resizes |
| Objective-C | none in the C parts; ARC for objects | ASan + UBSan on every unit test; `leaks` 0 | `fuzz-chunks` 100,000 (release) + 3,000 (ASan), `fuzz-wal` 3,000 |
| Python | memory-safe outside ctypes; exceptions, no integer overflow | `mypy --strict`, `python -X dev -W error` | 5,000 per target: chunks, WALs, query results, TUI frames, jobs JSON, import tables |
| TypeScript | memory-safe; numbers are doubles (i64 via `bigint` where needed) | `tsc` strict with `noUncheckedIndexedAccess` | 20,000-iteration campaign (95 M checks): WAL, chunks, job blocks, frames, xz |

Every port also passed the 440-archive LZMA bit-flip set and the
`compare-import.py` corpora identically to Zig in the zig-fixes3 round
(parity/REPORT.md).

### Zig bugs the ports found

Porting turned out to be an adversarial review of the reference: every
port reread the Zig code with different rules, and most found real bugs.
Counts are what each port's COMPARISON.md lists as new (bugs already listed
by an earlier port are not counted again); all were fixed in Zig or are
recorded in parity/REPORT.md. Data:
[shootout/zig-bugs-found.csv](shootout/zig-bugs-found.csv).

| found by | Zig bugs | the most serious |
|---|---|---|
| Rust (first port) | 17 | WAL replay panic on a CRC-valid record (daemon crash loop); fleet view crashed by a long multi-byte process name from any daemon |
| C | 8 numbered, about 20 more listed | **one `q` frame with i64-extreme times stopped the daemon** (remote, unauthenticated); import memory quadratic in rows (11 GB for a 9,065-row CSV); xz checks not verified; a dozen TUI crashes from hostile daemon frames |
| C++ | 10 | answers of 8 to 16 MiB dropped instead of sent; NaN temperature into a float-to-int cast; fs device lists cut silently |
| Odin | 7 | a corrupt chunk on disk (scale 0) crashes the daemon on a query; `--zoom 5` panic; config floats panic |
| Go | 7 | `.vjs` block start near 2^61 overflows a cast; jobs matched unit names as substrings; LZMA range-coder end check missing (fixed in zig-fixes3) |
| Nim | 3 | NVML left loaded after a failed init (18 MiB on nas); file-mode export allocating about 22 GB |
| Swift | 5 | macOS process scan capped at 8,192 pids; process scans continuing in the classic view |
| Objective-C | 2 | three mounts on one path labelled `data-2-3` |
| Python | 1 (+1 found again) | import panics on rows out of time order |
| TypeScript | 0 new | reproduced the SIGPIPE, idle-client and F-key findings |
| the parity harness | 11 (Z1-Z11) | the TUI killed by SIGPIPE when a daemon closes first; 64 idle clients locking everyone out |

Reading: the ports that read the code most suspiciously found the most.
C, where nothing is checked at run time, had to decide wrap, saturate or
reject at every arithmetic step on untrusted input and found the remote
daemon crash; Rust's explicit byte-versus-text types exposed the fleet
overflow; Odin's lack of overflow checks forced a reread of every
conversion. The later ports (Nim, Swift, Objective-C, Python, TypeScript)
started from those lists and found fewer new ones. Zig's ReleaseSafe checks
turned most of these into clean panics rather than memory corruption, which
is how many were reproduced; they did not prevent them.

## 6. Developer experience

Every implementation was written by Claude agents (model claude-opus-5-5) in
one long Claude Code session: the Zig original from the spec, then each port
from the Zig source, the format and protocol specs and the earlier ports'
notes. No port had a human expert's idioms.

### Effort, from the session logs

`tools/shootout/effort.py` reads every agent log of that session
(`subagents/agent-*.jsonl` and their `.meta.json`), leaving out agents that
did not work on vitals. Each tool call, and the tokens of the message that
made it, is attributed to the port its input mentions most (paths, worktree
names, binary names), or else to the agent's main port; helper agents
started by an agent inherit its phase. Phases: **first version**;
**features** (Zig's process and sensors boxes, mouse and touch, the process
scan work); **catch-up** (a port following those features); **fixes** (the
fix-up rounds after the parity audit, zig-fixes 1-3 and their copies); and
**audit/QA** (the parity harness and its runs). **Active hours** sum the
gaps between an agent's log events, at most 5 minutes per gap, so waits for
builds, leases and pauses do not count; parallel agents add up. In total:
90 agents and 13,865 tool calls; the coordinating main session made 764
more calls (19.75 active hours over a 22.3-hour span), not attributed to a
port. Data: [shootout/effort.csv](shootout/effort.csv).

| port | first version: calls, active h | features + catch-up: calls, active h | fixes: calls, active h | audit/QA: calls, active h | total calls | total active h | output Mtok | processed Mtok | agents |
|---|---|---|---|---|---|---|---|---|---|
| Zig | 659, 3.7 | 992, 5.5 | 579, 1.9 | 124, 0.7 | 2,354 | 11.9 | 3.96 | 758 | 76 |
| Rust | 448, 2.2 | 568, 2.9 | 325, 2.0 | 351, 1.9 | 1,692 | 8.9 | 3.21 | 593 | 35 |
| C | 580, 3.2 | 632, 3.0 | 218, 1.1 | 212, 0.5 | 1,642 | 7.8 | 3.51 | 543 | 51 |
| C++ | 664, 3.9 | 364, 1.5 | 162, 0.8 | 1, 0.0 | 1,191 | 6.2 | 2.07 | 421 | 18 |
| Odin | 433, 1.8 | 291, 1.1 | 387, 1.7 | 141, 0.4 | 1,252 | 5.0 | 2.35 | 475 | 24 |
| Go | 559, 3.2 | 293, 1.1 | 95, 0.6 | 5, 0.0 | 952 | 4.9 | 2.04 | 376 | 8 |
| Nim | 470, 2.6 | 375, 1.8 | 82, 0.4 | 3, 0.0 | 930 | 4.8 | 1.83 | 359 | 12 |
| Swift | 507, 2.4 | 286, 1.4 | 86, 0.5 | 8, 0.1 | 887 | 4.3 | 1.89 | 316 | 14 |
| Objective-C | 649, 3.4 | 225, 0.9 | 86, 0.4 | 1, 0.0 | 961 | 4.8 | 1.60 | 342 | 11 |
| Python | 414, 1.6 | 374, 1.8 | 44, 0.2 | 2, 0.0 | 834 | 3.6 | 1.57 | 296 | 9 |
| TypeScript | 367, 1.9 | 289, 1.8 | 413, 2.1 | 101, 0.4 | 1,170 | 6.2 | 1.95 | 438 | 11 |

Reading: **writing the first version took 1.6 to 3.9 active hours and 370
to 660 tool calls in every language**, including Zig's original. Python,
Odin, TypeScript and Rust were the quickest first versions (1.6 to 2.2 h);
C++, Zig, Objective-C, Go and C the slowest (3.2 to 3.9 h). Following the
later Zig features cost 0.9 to 3 active hours per port. How to read the
rows:

- **Zig's row is inflated** by audit and harness commands that name
  `vitals-zig` as the reference, and its "features" phase is the design and
  first implementation of the process and sensors boxes, mouse and touch
  and the process-scan work that every port then copied.
- **Rust and C were written first**, while Zig was still changing, so their
  catch-up columns are larger, and their audit/QA columns hold much of the
  harness development.
- **TypeScript's fixes** include the daemon memory work (typed arrays per
  series after the hostile-client RSS finding) and Bun-specific fixes.
- Tokens are one model's output tokens and processed (input, including
  cached) tokens, in millions.

The ports' own COMPARISON.md files give the qualitative side, summarised
below. Where the time went was the same in every document: **matching Zig's output
byte for byte** (Zig's `{d}` float formatting, which no other standard
library reproduces; the chunk encoder's tie-breaking; the TUI's layout
rules), not memory safety. Every port had to reimplement Zig's float
formatting (`zfmt` or equivalent).

Per port, the friction and the notable bugs each document reports:

- **Zig** (reference). About 15 std and build-system breaks going to 0.17
  (`std.posix` shrank, `std.Thread.sleep` and `**` removed, readers and
  writers redone; docs/DEV-NOTES.md). Its std xz decoder skipped block
  checks and accepted truncated archives, so vitals reads the xz container
  itself. Cross-compiling with no setup is the standout tool feature.
- **Rust.** Borrow splitting in draw code that writes state (about ten
  reorderings), signal handlers through `AtomicPtr`, `cfg_attr` for per-OS
  dead code. 118 `unsafe` blocks, all at the C boundary. Its own bugs were
  logic bugs (a monotonic-clock origin, `-0.0` from an empty `sum()`, an
  HTTP request split across writes); the type system forced the byte-vs-text
  decision that later exposed Zig's fleet overflow. Dropped its only
  non-libc dependency (lzma-rs) in the last round because it could not
  express the LZMA end check.
- **C.** Integer overflow is silent, so every arithmetic step on untrusted
  input is a deliberate wrap/saturate/reject; UBSan with
  `-fno-sanitize-recover` in every test run is what makes that hold. One
  bounds-checked reader (`rd_t`) for all decoding. gcc 16's extra
  `-Werror` warnings on Linux. Found the most Zig bugs, including the
  critical remote daemon crash and the 11 GB import.
- **C++.** RAII removed the cleanup paths and the macOS leaks;
  `std::expected`/`optional` made failure visible. Overflow is as silent as
  in C. clang and GCC disagree on several constructs, so both compilers are
  part of the build check; ASan caught a `string_view` into a temporary.
  Slowest C-family build (a header edit rebuilds everything).
- **Odin.** The easiest port of a C-style program (slices, `defer`,
  multiple returns, direct C calls), bounds checks on in release, zeroed
  memory. But integers wrap silently, float-to-int has no defined result,
  errors are not forced to be handled, one flat package namespace (two
  forks' `info_get` clashed at merge), no struct field defaults. Pre-1.0
  with monthly releases; the core library had no breaks during the port.
- **Go.** Goroutines, `net` with timeouts and the race detector made
  concurrency and name lookups easy; `go vet`, fuzzing and the race detector
  need no setup; fastest clean build. cgo is needed on macOS and for NVML,
  which makes cross-compiling a C-toolchain problem (`zig cc`). A SIGSEGV sent
  with `kill` on macOS cannot be handled, so the TUI cannot restore the
  terminal there. No xz in std (own 750-line decoder). Largest source and
  binary.
- **Nim.** `-d:release` keeps bounds, overflow and range checks; `importc`
  makes C bindings quick; fast builds. Friction: no signed wrapping
  operators, style-insensitive identifiers that clash with the standard
  library (`getenv`/`getEnv`, `Key`), and a `defer` that ran on the success
  path and unloaded NVML (a segfault). Survived every hostile-daemon case
  in the first audit.
- **Swift.** Bounds, overflow and NaN-conversion traps stay on in release;
  CF objects are memory-managed. Friction: avoiding Foundation (to keep the
  Linux binary at 8.5 MB rather than 56 MB) meant rewriting basics; explicit
  integer conversions everywhere; Glibc, Musl and Darwin import C
  differently; Swift 6.4 code that 6.2.1 on Linux rejected; whole-module
  release builds (a one-line edit costs a full rebuild). Arch is not an
  official platform (Ubuntu tarball plus symlinked sonames).
- **Objective-C.** ARC and Foundation make IOKit/CF natural on macOS and
  remove C's frees, but hot paths stay plain C (largely transliterated from
  the C port), `NSString` cannot hold invalid UTF-8, overflow is silent, and
  Linux needs GNUstep Base and libobjc2 built from source (four attempts,
  three compiler/header workarounds). A link error from GNUstep's ivar
  symbols cost time in the catch-up.
- **Python.** No build, standard library only, `mypy --strict` clean,
  tracebacks pointed at each mismatch. Friction: `select.select` fails for
  fds above 1024 (the process scan keeps thousands open), no `f32`, NaN and
  integer semantics differ from Zig's, ctypes is unchecked. Its worst bug
  (a variable renamed for mypy that left a stale binding) crash-looped the
  daemon on the NVIDIA host until the deployment check; a compiled language
  would have rejected it.
- **TypeScript (Bun).** `bun:ffi` reaches IOKit, IOReport, the SMC and NVML
  without a C compiler; `tsc` checks the program in 0.25 s and bundling is
  instant. Friction: every i64 is a `number`/`bigint` decision (its fuzzer
  found a WAL whose start lost precision as a double and hung recovery);
  Bun ignores the listen backlog and queues writes without reporting what
  reached the kernel; JSC starts a GC marker thread per core (tripled idle
  CPU until the launcher set one); compiled executables are killed by code
  signing on this macOS, so the Mac runs a bundle with a pinned `bun`.

## Caveats

- The machines are shared and were not idle: build times carry the load of
  other jobs (recorded in the agent-coord history), so differences under
  about 20% between ports in the build table are not meaningful.
- The ports were written by Claude agents in a few hours each. The effort
  figures come from the session logs with a heuristic attribution of each
  tool call to a port (section 6); the bug and friction figures come from
  each port's own notes. Treat both as indicative.
- Every port deliberately reproduces Zig's output byte for byte, including
  Zig's quirks; idiomatic code in each language would be shorter in places
  and differ in output.

## Reproducing

```sh
python3 tools/shootout/loc.py                              # lines of code
agent-coord run --cores 4 --mem 4G --label vitals-shootout-build -- \
  tools/shootout/build-times.sh "$PWD" builds.csv           # build times
python3 tools/shootout/build-table.py docs/shootout/builds.csv builds.csv
agent-coord run --cores 4 --mem 4G --label vitals-shootout-parity -- \
  parity/run.sh vitals-zig vitals-rs vitals-c vitals-cpp vitals-odin \
  vitals-go vitals-nim vitals-swift vitals-objc vitals-py vitals-ts
```

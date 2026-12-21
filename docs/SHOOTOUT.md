# vitals: the eleven-implementation shootout

> The ports, the harness and the measurement scripts named here (`testlangs/...`, `tools/shootout/...`) now live in
> [bedside-testlangs](https://github.com/theontho/bedside-testlangs); this repository keeps the results.
>
> Written before the program was renamed: `vitals` is today's `bedside`. The
> first sections are the round of 7 December, with eleven implementations;
> [10 December](#10-december-sixteen-implementations-leveled) has all
> sixteen, with C#, Java, Kotlin (native and JVM) and Common Lisp added.

vitals exists in eleven implementations that share one on-disk format, one
wire protocol, one CLI and one TUI: the Zig original (`testlangs/zig/src/`) and ports to
Rust, C, C++, Odin, Go, Nim, Swift, Objective-C, Python and TypeScript (Bun).
By December 2026 every port had caught up with Zig `main` (the history is in
[PARITY.md](PARITY.md)), so they can be compared on the
same work. One language will be kept; this document collects the numbers
that decision needs.

**Outcome.** Rust was kept. It is now `bedside`, at the repository root, and
the only implementation still developed. Zig and the other nine are a frozen
comparison set in [testlangs/](https://github.com/theontho/bedside-testlangs/blob/main/testlangs/README.md): they still build,
but get no new features or parity upkeep. The numbers below are unchanged
from the shootout; in them the Rust row ("rs", `vitals-rs`) is today's
`bedside`, and Zig's is today's `vitals-zig`.

The raw numbers behind every table are in [shootout/](shootout/) and the
scripts that produced them in [tools/shootout/](https://github.com/theontho/bedside-testlangs/tree/main/tools/shootout).

All numbers are from 7 December 2026, measured with the binaries
installed on each host at the time. The summary ranking and the
conclusion are at the end ([Summary](#summary) and
[Which to keep](#which-to-keep)).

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
(`agent-coord`): builds and parity runs with 4 cores and 4 GB reserved.
**The runtime windows (sections 1 to 3) were measured under load.** The
owner decided not to wait for idle machines or reserve them, so each
window ran next to the parity harness and other people's jobs. Each table
gives the load average, the process count and what else was running. The
ports are compared with one another inside a window, and every port saw
the same conditions; the absolute numbers would be lower on quiet
machines.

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
  why: even with no client, the daemon lists `/proc` every 30 s and reads
  each process's `comm` to count processes and agent jobs (`scanProcs` in
  `testlangs/zig/src/collect_linux.zig`). The ports do the same, and the extra cost is
  that walk. At ordinary process counts it is a minor part of the idle
  cost, which is mostly the hardware read every second (see the
  [Raspberry Pi section](#11-december-a-fourth-host-raspberry-pi-4-arm64)).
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

### Fleet view

**Measured under load** (lighter: load average 4.5, 2.4 to 7.1, about
1,007 processes; a backup agent and the parity harness were running). Each
port's TUI with `--fleet`, 160x48, for 5 minutes (12:36:28 to 12:41:28),
all eleven side by side. Every TUI showed all three hosts (the Mac,
gpu-box and nas), so each TUI held three daemon connections: its own
daemon on the Mac and that port's daemons on the two Linux hosts. This
window measured only the Mac processes; gpu-box and the remote daemons
follow below. Data: [shootout/fleet.csv](shootout/fleet.csv).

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

#### Fleet view on gpu-box, and the Mac re-run (added after the shootout)

**Measured under load** on 7 December after the main runs, **with the
post-shootout binaries** (fixes4 and zig-sync-frame: `F_FULLFSYNC` on
macOS, and TUIs that ask for the process and sensors boxes right after
each draw). They are therefore not directly comparable with the Mac
window above, so the Mac fleet window was run again with the same
binaries. Each window had each port's TUI with `--fleet`, 160x48, all
eleven side by side, for 5 minutes (`tools/shootout/tui-window.sh`). Every
TUI showed all three hosts. Data: [shootout/fleet.csv](shootout/fleet.csv)
(window `fleet-postfix`), raw samples in
[shootout/raw/fleet-postfix/](shootout/raw/fleet-postfix/).

| host | when | load average (1 min): mean (min-max) | processes | what else was running |
|---|---|---|---|---|
| gpu-box | 17:02:39 to 17:07:39 | 23.3 (14.7-36.0) | 1,103-3,569 | other users' batch jobs (Python, about 4.7 cores), a browser; the owner's TUI wall (one TUI per port, single-host view, against the gpu-box daemons) stayed open |
| Mac (M1 Pro) | 17:08:39 to 17:13:39 | 11.5 (6.1-22.8) | 1,025-1,050 | media analysis and the photo library, a backup agent, Spotlight |

| port | gpu-box: TUI CPU % | gpu-box: TUI RSS MB mean / max | gpu-box: daemon CPU % | gpu-box: daemon RSS MB mean / max | Mac (re-run): TUI CPU % | Mac (re-run): TUI RSS MB mean / max | Mac (re-run): daemon CPU % | Mac (re-run): daemon RSS MB mean / max |
|---|---|---|---|---|---|---|---|---|
| Zig | 0.117 (0.110-0.130) | 7.0 / 7.0 | 0.763 (0.660-0.820) | 19.0 / 19.0 | 0.113 (0.110-0.120) | 9.1 / 9.1 | 0.337 (0.310-0.360) | 14.5 / 14.6 |
| Rust | 0.140 (0.130-0.150) | 5.2 / 5.2 | 0.867 (0.720-0.970) | 18.5 / 18.5 | 0.127 (0.120-0.130) | 8.5 / 8.5 | 0.333 (0.300-0.370) | 12.3 / 12.3 |
| C | 0.157 (0.140-0.170) | 4.4 / 4.4 | 0.823 (0.680-0.940) | 21.3 / 21.3 | 0.157 (0.140-0.170) | 7.9 / 7.9 | 0.327 (0.310-0.360) | 13.3 / 13.3 |
| C++ | 0.147 (0.140-0.150) | 7.4 / 7.4 | 0.820 (0.650-0.960) | 19.1 / 19.1 | 0.123 (0.110-0.140) | 8.9 / 8.9 | 0.337 (0.320-0.360) | 12.8 / 12.8 |
| Odin | 0.133 (0.130-0.140) | 7.6 / 7.6 | 0.800 (0.660-0.910) | 22.4 / 22.4 | 0.133 (0.120-0.150) | 9.7 / 9.8 | 0.337 (0.300-0.380) | 13.1 / 13.1 |
| Go | 0.217 (0.210-0.230) | 14.3 / 14.4 | 1.330 (1.020-1.540) | 29.3 / 30.9 | 0.257 (0.240-0.290) | 16.6 / 16.9 | 0.357 (0.320-0.390) | 20.1 / 20.2 |
| Nim | 0.190 (0.180-0.200) | 6.0 / 6.0 | 0.857 (0.700-0.980) | 31.1 / 31.1 | 0.187 (0.180-0.190) | 8.3 / 8.3 | 0.343 (0.320-0.380) | 12.2 / 12.2 |
| Swift | 0.177 (0.170-0.190) | 10.8 / 10.8 | 0.890 (0.750-1.000) | 20.9 / 20.9 | 0.230 (0.220-0.250) | 10.1 / 10.2 | 0.350 (0.320-0.380) | 13.8 / 13.8 |
| Objective-C | 0.193 (0.190-0.200) | 18.0 / 18.0 | 0.837 (0.690-0.940) | 30.7 / 30.7 | 0.163 (0.160-0.170) | 9.5 / 9.5 | 0.330 (0.310-0.360) | 12.7 / 13.5 |
| Python | 2.537 (2.390-2.610) | 22.6 / 22.6 | 1.393 (1.080-1.610) | 60.3 / 60.3 | 2.123 (1.980-2.330) | 27.4 / 27.5 | 0.573 (0.550-0.610) | 27.7 / 27.7 |
| TypeScript | 0.837 (0.710-0.990) | 71.4 / 108.9 | 1.203 (1.140-1.280) | 146.9 / 164.1 | 0.940 (0.680-1.090) | 122.4 / 126.5 | 0.800 (0.720-0.920) | 112.1 / 122.9 |

Reading:

- **The fleet TUIs cost the same on gpu-box as on the Mac**: 0.12 to 0.22%
  of a core and 4 to 18 MB for the compiled ports, Zig the cheapest and Go
  the dearest. Python's fleet TUI costs 2.1 to 2.5% of a core on both
  hosts, and TypeScript's 0.8 to 0.9% with 70 to 120 MB.
- Against the first Mac window the compiled TUIs cost 0.01 to 0.05 points
  more and their daemons about 0.1 less (0.33 to 0.36%). The new binaries
  request the boxes right after each draw; the load was also different.
  The order between ports did not change.
- **The gpu-box daemon column is not a fleet-only cost.** Those daemons
  were also serving the owner's TUI wall (one single-host TUI per port,
  with the process box), and the process count swung between 1,100 and
  3,600. Read only the order there:
  the compiled ports 0.76 to 0.89%, Go, Python and TypeScript 1.2 to 1.4%.

#### What a fleet TUI costs the daemons it watches (added after the shootout)

The daemons on the other hosts do extra work for every fleet TUI that
watches them: they answer its subscription and send live frames over TCP.
To measure that cost, the installed daemons on nas and the Mac were sampled
in three consecutive 5-minute windows, all eleven side by side, with the
same post-shootout binaries as above:

1. **no client**, 16:56:39 to 17:01:39;
2. **fleet from gpu-box**, the gpu-box fleet window above, during which
   each nas and Mac daemon had one fleet TUI watching it over the network;
3. **fleet from the Mac**, the Mac re-run above (nas only, since the Mac
   daemons then also had their local TUI).

The owner's TUI walls on the Mac and nas, which are clients of these
daemons, were closed for the three windows and reopened afterwards. Data:
[shootout/fleet-remote.csv](shootout/fleet-remote.csv) and
[shootout/fleet-remote-background.csv](shootout/fleet-remote-background.csv).

| host | window | load average (1 min): mean (min-max) | processes | what else was running |
|---|---|---|---|---|
| nas | no client | 7.7 (4.5-11.3) | 422-469 | other users' jobs (Python, a headless browser, Node: about 1.9 cores) |
| nas | fleet from gpu-box | 8.2 (4.7-11.7) | 426-477 | the same jobs (about 2.2 cores) |
| nas | fleet from the Mac | 5.8 (4.3-9.4) | 409-442 | the same jobs (about 1.5 cores) |
| Mac (M1 Pro) | no client | 5.3 (3.0-10.4) | 991-1,020 | a disk scan, a backup agent, Spotlight |
| Mac (M1 Pro) | fleet from gpu-box | 11.2 (5.7-17.2) | 1,013-1,022 | Spotlight and media analysis (about 1.5 cores), a backup agent |

Daemon CPU % of one core over the window, with the extra cost over no
client in brackets, and RSS MB mean:

| port | nas: no client | nas: 1 fleet TUI (gpu-box) | nas: 1 fleet TUI (Mac) | nas: RSS no client / with | Mac: no client | Mac: 1 fleet TUI (gpu-box) | Mac: RSS no client / with |
|---|---|---|---|---|---|---|---|
| Zig | 0.097 | 0.250 (+0.153) | 0.240 (+0.143) | 7.2 / 7.4 | 0.197 | 0.390 (+0.193) | 12.2 / 13.2 |
| Rust | 0.100 | 0.283 (+0.183) | 0.273 (+0.173) | 6.7 / 6.7 | 0.180 | 0.393 (+0.213) | 9.9 / 10.9 |
| C | 0.100 | 0.267 (+0.167) | 0.257 (+0.157) | 6.1 / 6.0 | 0.190 | 0.380 (+0.190) | 11.4 / 11.9 |
| C++ | 0.097 | 0.273 (+0.176) | 0.260 (+0.163) | 8.1 / 8.3 | 0.187 | 0.423 (+0.236) | 10.4 / 11.5 |
| Odin | 0.093 | 0.263 (+0.170) | 0.253 (+0.160) | 8.4 / 8.7 | 0.183 | 0.410 (+0.227) | 11.0 / 11.8 |
| Go | 0.173 | 0.533 (+0.360) | 0.500 (+0.327) | 14.0 / 14.8 | 0.230 | 0.450 (+0.220) | 17.9 / 18.3 |
| Nim | 0.103 | 0.293 (+0.190) | 0.283 (+0.180) | 10.9 / 11.0 | 0.193 | 0.437 (+0.244) | 9.9 / 11.0 |
| Swift | 0.107 | 0.297 (+0.190) | 0.290 (+0.183) | 8.6 / 9.5 | 0.200 | 0.403 (+0.203) | 10.5 / 11.6 |
| Objective-C | 0.113 | 0.280 (+0.167) | 0.270 (+0.157) | 18.9 / 19.2 | 0.190 | 0.413 (+0.223) | 11.2 / 11.7 |
| Python | 0.370 | 0.487 (+0.117) | 0.467 (+0.097) | 21.2 / 21.8 | 0.337 | 0.663 (+0.326) | 24.5 / 25.8 |
| TypeScript | 0.303 | 0.557 (+0.254) | 0.650 (+0.347) | 88.9 / 74.6 | 0.273 | 0.967 (+0.694) | 105.2 / 121.2 |

Reading:

- **One fleet TUI adds 0.14 to 0.19 points to each compiled daemon on nas
  and 0.19 to 0.24 on the Mac**, the same for every compiled port: the
  daemon's CPU rises to about 2.7 times its no-client cost on nas and
  twice on the Mac. Whether the TUI runs on gpu-box or the Mac makes no
  difference for the compiled ports (within 0.015 points). A fleet client costs a daemon less than the local single-host
  TUI in section 2 (0.2 to 0.45 points) because the fleet view does not
  ask for the process box.
- **Go** adds 0.33 to 0.36 points on nas, twice the others, but only 0.22
  on the Mac. **TypeScript** adds 0.25 to 0.35 on nas and 0.69 on the Mac.
  **Python** adds 0.10 to 0.12 on nas, over an idle cost that was already
  high in this window (0.37%), and 0.33 on the Mac.
- Memory barely moves: under 1.1 MB more for every compiled port.
  TypeScript's RSS moves with its garbage collector in both directions.
- Each extra fleet TUI watching a host should add about the same again.
  Only one client per daemon was measured.

## 3. Latency

**Measured under load**, one port at a time against its own installed
daemon (`tools/shootout/latency.sh`), 5 runs of each command, median in
milliseconds. The full spread and the CPU time and peak RSS of every run
are in [shootout/latency.csv](shootout/latency.csv) and
[shootout/raw/latency/](shootout/raw/latency/).

| host | when | load average (1 min): mean (min-max) | processes | what else was running |
|---|---|---|---|---|
| Mac (M1 Pro) | 12:41 to 12:49 | 6.3 (4.1-7.9) | 980-1,016 | the parity harness, a backup agent |
| gpu-box | 12:58 to 13:12 | 14.2 (6.7-25.5) | 616-2,756 | other users' batch jobs, the parity harness's last groups |
| nas | 12:36 to 12:49 | 7.6 (5.6-9.5) | 426-449 | other users' jobs |

What each column measures:

- **first paint**: from exec to the first drawn TUI screen (the footer
  line), in a 160x48 pty read by a terminal emulator
  (`tools/shootout/first-frame.py`, pyte).
- **full frame**: until that screen also shows the clock, at least three
  process rows and the sensors box with readings.
- **--dump**: `--dump 160x48`.
- **export**: `export --since 1d|7d --csv`, all series as raw rows.
  **MB/s** is the export's output size divided by its time, because each
  port exports its own daemon's history and the sizes differ by up to 1.6
  times.
- **summary**: `summary --since 1d|7d`.
- **import**: `import-host-telemetry` of the same real archive (one
  compressed day plus a frozen 72,551-row live CSV from gpu-box, 77,159
  rows in all) into a new scratch data directory for every run.

**Mac (M1 Pro)** (median of 5, ms)

| port | first paint | full frame | --dump | export 1d | export 1d MB/s | export 7d | summary 1d | summary 7d | import (ms) | import rows/s |
|---|---|---|---|---|---|---|---|---|---|---|
| Zig | 45 | 913 | 2615 | 688 | 12.6 | 722 | 470 | 369 | 282 | 274k |
| Rust | 46 | 1129 | 2602 | 377 | 18.8 | 517 | 314 | 294 | 1235 | 62k |
| C | 45 | 1134 | 2586 | 1083 | 6.5 | 958 | 332 | 309 | 244 | 316k |
| C++ | 45 | 931 | 2642 | 374 | 16.4 | 599 | 312 | 319 | 277 | 278k |
| Odin | 48 | 970 | 2638 | 453 | 15.7 | 824 | 223 | 196 | 489 | 158k |
| Go | 49 | 1064 | 2613 | 410 | 16.0 | 705 | 308 | 271 | 1306 | 59k |
| Nim | 47 | 1137 | 2680 | 737 | 9.0 | 1206 | 572 | 494 | 463 | 167k |
| Swift | 48 | 839 | 2627 | 822 | 8.0 | 977 | 414 | 370 | 705 | 109k |
| Objective-C | 48 | 1147 | 2651 | 1008 | 6.5 | 987 | 406 | 349 | 278 | 278k |
| Python | 108 | 1294 | 2773 | 2515 | 2.2 | 3706 | 2345 | 1478 | 8195 | 9k |
| TypeScript | 84 | 209 | 2745 | 1308 | 4.2 | 1966 | 1055 | 1000 | 1466 | 53k |

**gpu-box** (median of 5, ms)

| port | first paint | full frame | --dump | export 1d | export 1d MB/s | export 7d | summary 1d | summary 7d | import (ms) | import rows/s |
|---|---|---|---|---|---|---|---|---|---|---|
| Zig | 37 | 918 | 2610 | 1795 | 14.1 | 1448 | 846 | 738 | 404 | 191k |
| Rust | 23 | 917 | 2585 | 863 | 23.4 | 797 | 606 | 597 | 432 | 179k |
| C | 41 | 909 | 2593 | 4447 | 4.5 | 1621 | 793 | 587 | 345 | 224k |
| C++ | 42 | 926 | 2613 | 1015 | 16.4 | 1078 | 630 | 568 | 372 | 207k |
| Odin | 44 | 928 | 2602 | 1822 | 11.1 | 1672 | 405 | 372 | 1425 | 54k |
| Go | 36 | 924 | 2602 | 1449 | 12.8 | 2168 | 673 | 634 | 513 | 150k |
| Nim | 26 | 944 | 2595 | 2099 | 8.9 | 1933 | 907 | 884 | 565 | 137k |
| Swift | 33 | 908 | 2601 | 2499 | 7.4 | 1677 | 820 | 731 | 896 | 86k |
| Objective-C | 55 | 912 | 2591 | 4645 | 4.0 | 2448 | 1064 | 870 | 474 | 163k |
| Python | 123 | 876 | 2820 | 11551 | 1.3 | 12165 | 8428 | 4348 | 16187 | 5k |
| TypeScript | 105 | 206 | 2746 | 4134 | 3.8 | 4796 | 2660 | 2417 | 2399 | 32k |

**nas** (median of 5, ms)

| port | first paint | full frame | --dump | export 1d | export 1d MB/s | export 7d | summary 1d | summary 7d | import (ms) | import rows/s |
|---|---|---|---|---|---|---|---|---|---|---|
| Zig | 33 | 901 | 2593 | 1960 | 12.2 | 1669 | 950 | 857 | 415 | 186k |
| Rust | 32 | 892 | 2592 | 978 | 19.3 | 1009 | 751 | 712 | 412 | 187k |
| C | 31 | 874 | 2605 | 3813 | 4.9 | 1779 | 799 | 635 | 358 | 216k |
| C++ | 35 | 878 | 2601 | 1099 | 14.7 | 1227 | 661 | 608 | 374 | 206k |
| Odin | 31 | 890 | 2597 | 1392 | 13.5 | 1126 | 293 | 281 | 1316 | 59k |
| Go | 35 | 888 | 2594 | 1503 | 11.6 | 1846 | 830 | 960 | 562 | 137k |
| Nim | 32 | 882 | 2602 | 2044 | 8.5 | 1898 | 1025 | 1030 | 668 | 115k |
| Swift | 34 | 882 | 2593 | 2906 | 6.0 | 1830 | 697 | 644 | 809 | 95k |
| Objective-C | 41 | 905 | 2604 | 3391 | 5.1 | 1795 | 784 | 681 | 343 | 225k |
| Python | 96 | 916 | 2810 | 14474 | 1.0 | 9871 | 5844 | 3207 | 17839 | 4k |
| TypeScript | 95 | 160 | 2798 | 3854 | 3.7 | 3344 | 1870 | 1808 | 2177 | 35k |

Reading:

- **Start-up.** Every compiled port draws its first screen in 25 to 55
  ms. Python and TypeScript take 85 to 125 ms (interpreter and JIT
  start-up). The full frame comes at about 0.9 to 1.1 s for every port
  except TypeScript, because it waits for the daemon's next process scan;
  the port does not set that time. TypeScript's TUI shows the process
  rows the daemon already holds as soon as it connects (about 0.2 s), a
  behaviour difference worth copying rather than a speed difference.
- **`--dump`** takes 2.6 s in every port by design (it waits for a CPU
  sample interval), and Python and TypeScript add 0.15 to 0.2 s.
- **Export and summary.** Rust is the fastest exporter on every host (19
  to 23 MB/s), followed by C++, Go and Odin. C and Objective-C are the
  slowest compiled exporters (4 to 6.5 MB/s), 3 to 5 times behind Rust,
  and the time is their own CPU, not the daemon's (see "Why C and
  Objective-C export slowly" below). TypeScript is 4 to 6 times slower
  than Rust and Python 8 to 18 times slower. For `summary`, Odin is fastest, the other compiled
  ports are within about 2 times of each other, TypeScript takes 3 to 4
  times as long as the fast ones and Python 7 to 12 times.
- **Import.**
  - C, C++, Objective-C and Zig import 160,000 to 320,000 rows/s, and Rust
    matches them on Linux.
  - On the Mac, Rust and Go are 4 to 5 times slower (about 60,000 rows/s).
    Their standard libraries' `sync_data`/`File.Sync` issue `F_FULLFSYNC`
    on macOS, which also flushes the drive's write cache on every sync. The
    C-family `fsync()` does not do that, so the slower ports are the ones
    doing the more durable write. On Linux they are level with the
    others.
  - Odin is slow on Linux (54,000 to 59,000 rows/s).
  - TypeScript manages 32,000 to 53,000 rows/s and Python 4,000 to 9,000:
    a day of one-second data takes Python 8 to 18 s.

### Changed after these measurements (branch zig-sync-frame)

Two behaviours measured above were changed afterwards in all eleven
implementations; the tables above are the state before.

- **Full frame.** Every TUI now asks for the process and sensors boxes
  right after drawing a frame, before it waits, as TypeScript in effect
  already did (its asynchronous connection woke the loop as soon as the
  subscription answer arrived; the others waited up to a second for the
  next live sample before their first request). The daemon answers from
  its cached scan, so the full frame now comes about 0.1 s after the first
  paint everywhere.
- **Durable syncs on macOS.** Every port now syncs with
  `fcntl(F_FULLFSYNC)` on macOS (falling back to `fsync()`), as Rust and
  Go already did, at the same points (the WAL, each atomically written
  file and its directory, the job-file appends); Linux keeps `fsync()`.
  On the Mac every import now costs what Rust's and Go's did: Zig went
  from 0.28 s to 1.56 s for the archive above (median of 5, run alone).
  On Linux nothing changed.

Re-measured with the same script on 7 December between about 14:55 and 15:10 on both hosts, after
installing the branch (median of 5, ms; the Mac briefly ran a Go cross-build,
gpu-box other users' jobs; the archive was rebuilt from the same
gpu-box day, 77,157 rows; raw runs in
[shootout/raw/latency/](shootout/raw/latency/) `*-zig-sync-frame-*`):

| port | Mac full frame (before) | Mac full frame | Mac import | gpu-box full frame (before) | gpu-box full frame | gpu-box import |
|---|---|---|---|---|---|---|
| Zig | 913 | 141 | 2003 | 918 | 86 | 434 |
| Rust | 1129 | 140 | 1610 | 917 | 83 | 445 |
| C | 1134 | 142 | 1478 | 909 | 92 | 326 |
| C++ | 931 | 141 | 1576 | 926 | 83 | 364 |
| Odin | 970 | 138 | 1845 | 928 | 84 | 1321 |
| Go | 1064 | 145 | 1900 | 924 | 78 | 566 |
| Nim | 1137 | 147 | 1965 | 944 | 88 | 664 |
| Swift | 839 | 141 | 2321 | 908 | 96 | 1160 |
| Objective-C | 1147 | 141 | 1741 | 912 | 134 | 397 |
| Python | 1294 | 254 | 9931 | 876 | 252 | 20038 |
| TypeScript | 209 | 210 | 2563 | 206 | 189 | 2885 |

The Mac imports are 1.5 to 2.3 s for every compiled port: about 140
`F_FULLFSYNC` calls (for each of the 23 hours a raw chunk plus rewrites
of its day's 1m and week's 15m rollup files, each written with a file
sync and a directory sync) at about 9 ms each now dominate, so the earlier import ranking on the Mac no longer
says anything about the ports. First paint, `--dump`, export and summary
did not change beyond load noise.

### Changed after that (branch import-sync): batched import syncs

Added after the fact; the measurements above are kept as they were.
`import-host-telemetry` no longer syncs each chunk it writes: chunks go to
their temp files without syncs, and before the import reports success each
file it wrote is full-synced once, then renamed, then each directory is
synced once (docs/FORMAT.md, "Durability of import-host-telemetry"). The
same archive (one day, 23 raw hours, 77,157 rows), into a new data
directory per run, median of 5 runs, ms, before and after measured
interleaved on 7 December about 18:00 (Mac load average 7 to 10); "before"
is the main build (the installed Swift and Objective-C binaries on the
Mac were older than main and did not pay for the syncs, so main was built
for them), "after" the import-sync build:

| port | Mac before | Mac after | gpu-box before | gpu-box after |
|---|---|---|---|---|
| Zig | 1712 | 314 | 406 | 370 |
| Rust | 1294 | 319 | 374 | 374 |
| C | 1603 | 265 | 314 | 314 |
| C++ | 1551 | 313 | 341 | 348 |
| Odin | 1777 | 506 | 1421 | 1490 |
| Go | 1688 | 385 | 577 | 590 |
| Nim | 1868 | 496 | 648 | 602 |
| Swift | 1746 | 774 | 936 | 957 |
| Objective-C | 1585 | 306 | 420 | 397 |
| Python | 9514 | 8554 | 15404 | 15266 |
| TypeScript | 2688 | 1566 | 3224 | 2961 |

On the Mac the compiled imports are back to 0.27 to 0.8 s, close to their
cost before `F_FULLFSYNC` (0.24 to 0.7 s in the first table): about 30
full syncs (26 files and 4 directories) instead of about 140, and they
cost much less than 9 ms each when they come together (the whole import
added about 30 ms to the 0.28 s Zig took with plain `fsync`). On Linux, where
`fsync` was already cheap, nothing changed beyond noise.

### Why C and Objective-C export slowly (profiled 7 December)

Profiled after the main runs, under load (Mac load average about 11, about
1,000 processes; gpu-box 8 to 16, about 900), against the installed
daemons. `export --since 1d --csv` spends its time in the client, not in
the daemon: in the latency runs C used 0.81 s of CPU for a 1.08 s export
on the Mac and 3.8 s for 4.4 s on gpu-box, where Rust used 0.12 and 0.32 s.

- **The cause is the shortest round-trip float formatting.** Every cell
  goes through `zfmt` (Zig's `{d}` format), whose `shortest()` (C
  `testlangs/c/src/util.c`, Objective-C the same code in `testlangs/objc/src/VTCommon.m`)
  finds the shortest digits that read back as the same double by trial:
  `snprintf("%.*e", p)` and then `strtod` for p = 0, 1, 2, ... until the
  value round-trips. Each cell therefore costs 2 to 17 libc formatting and
  parsing calls, 2.6 to 2.8 on average for this data.
- **Evidence.** `sample` at 1 ms of a symbolised C build on the Mac (1,021
  samples on the main thread): 68% in `zfmt`, 53% in the trial loop alone
  (`snprintf`/`__vfprintf`/`__dtoa` and `strtod`), 21% writing the cells
  through `out_printf` (`vsnprintf` per cell), 11% waiting for the daemon's
  answer, under 1% in `localtime_r`. Objective-C, sampled the same way:
  63% in `vt_zfmt` out of 965 samples, the rest mostly waiting on the
  socket. On gpu-box `perf` is not permitted for users, so the trial loop
  was timed alone on the cells of a real export: 5.5 million cells, 4.3 s
  (774 ns a cell) with glibc 2.44, against 4.97 s of user CPU for the whole
  export, 86%; on the Mac 1.9 million cells take 0.58 s (304 ns a cell) of
  1.0 s. glibc's `%e` and `strtod` are about 2.5 times slower per call than
  macOS's, which is why C and Objective-C fall further behind on Linux.
- Rust, C++, Go and Zig use a direct shortest-digits algorithm (Ryu or
  Grisu-style in the standard library, `std::to_chars` in C++), one pass a
  value with no libc formatting or parsing.
- **Fix (not applied; for the queue).** 91% of the exported cells are
  whole numbers (counters, bytes, MHz), so an integer fast path in
  `shortest()` (an exact integer below 2^53 gives its digits directly) would
  remove most of the cost in both ports. The full fix is a direct
  shortest-digits routine (a Ryu or Schubfach port of about 300 lines,
  which C and Objective-C could share) in place of the trial loop. Writing
  `zfmt`'s digits straight into the output buffer instead of a `malloc`'d
  `buf_t` and `out_printf("%s")` would remove most of the remaining 21%.
- **Applied afterwards (branch smallfix5, 7 December).** `testlangs/c/src/zigfmt.c`
  is a C port of the f64 Ryu in Zig's own `std/fmt/float.zig` (MIT), with
  Zig's decimal layout and rounding and an integer fast path; vitals-objc
  compiles the same file (`testlangs/objc/src/VTZigFmt.m`), and C's export writes
  each cell straight into the output buffer. Export output is byte-identical
  to before on real data on both hosts. A differential test
  (`make -C c zigfmt-diff`, 3 to 5 million doubles at six precisions on
  the Mac and gpu-box) and a direct comparison with Zig's `{d}` and
  `{d:.0}` to `{d:.4}` on 3 million doubles found one class of
  difference: at some powers of two the trial loop printed 17 digits where
  Ryu, like Zig, finds 16 (the round-trip interval is wider above such a
  value than below), so the new code is the one that matches Zig there.
  `export --since 1d --csv` against the installed daemons, median of 10
  runs, old and new binaries interleaved:

  | host | port | before: wall, CPU | after: wall, CPU | MB/s before → after |
  |---|---|---|---|---|
  | Mac (load 5 to 8) | C | 1.44 s, 1.09 s | 0.43 s, 0.11 s | 6.6 → 21.9 |
  | Mac | Objective-C | 1.21 s, 0.83 s | 0.53 s, 0.17 s | 7.4 → 16.8 |
  | gpu-box (load 17 to 22) | C | 5.71 s, 4.80 s | 1.09 s, 0.30 s | 4.6 → 23.8 |
  | gpu-box | Objective-C | 5.98 s, 5.06 s | 1.48 s, 0.61 s | 4.1 → 16.6 |

  For comparison, Rust in the same session: 0.48 to 0.52 s wall (0.15 s
  CPU) on the Mac and 1.3 to 1.5 s (0.5 s CPU) on gpu-box. C and
  Objective-C exports are now as fast as Rust's, mostly waiting for the
  daemon.

## 4. Build, size and dependencies

### Build time

Clean release build and an immediate no-op rebuild, each port built from a
fresh copy of the source with **every compiler cache empty**: a new
`CARGO_TARGET_DIR` and build dir, `GOCACHE`, `--nimcache`, SwiftPM
`--scratch-path`, Zig local and global caches, and a fresh `build/` for the
Makefiles. Downloaded crates were reused (fetching is not building). 4 jobs
each, under a 4-core lease; two to three runs per cell, mean with the range
in brackets. Seconds. Script: `tools/shootout/build-times.sh`; data:
[shootout/builds.csv](shootout/builds.csv). Go and TypeScript on gpu-box
were measured on 7 December after the main runs, under the same kind of
lease and load (load average 17 to 22, about 700 processes, another
agent's parity run and other users' jobs), once Go 1.27.3 and Bun 1.3.13 had been
installed there for the purpose (see below). Those are native builds; the
Go and TypeScript binaries installed on the Linux hosts are still
cross-compiled on the Mac.

| port | clean, Mac | no-op, Mac | clean, gpu-box | no-op, gpu-box |
|---|---|---|---|---|
| Zig, empty global cache | 79.4 (73.1-84.6) | 0.2 | 136.0 (128.8-150.1) | 0.1 |
| Zig, std already compiled | 20.3 (20.0-20.6) | 0.2 | 25.6 (25.3-25.9) | 0.0 |
| Rust | 19.3 (19.2-19.4) | 0.1 | 28.4 (28.2-28.5) | 0.1 |
| C | 1.7 (1.6-1.7) | 0.1 | 4.1 (3.5-4.7) | 0.0 |
| C++ | 13.2 (13.0-13.5) | 0.1 | 50.8 (44.1-57.6) | 0.1 |
| Odin | 18.8 | 18.3 (17.8-18.8) | 37.0 (36.9-37.2) | 38.5 (38.2-38.9) |
| Go | 5.3 (5.1-5.5) | 0.1 | 7.2 | 0.1 |
| Nim | 5.8 (5.5-6.0) | 2.0 | 17.8 (17.4-18.1) | 2.5 (2.4-2.5) |
| Swift | 40.5 (38.5-42.6) | 1.5 (1.4-1.6) | 62.1 (59.9-64.4) | 0.6 (0.5-0.7) |
| Objective-C | 3.6 (3.5-3.7) | 0.1 | 5.0 (4.6-5.3) | 0.0 |
| TypeScript | 0.2 | 0.1 | 0.3 | 0.4 |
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
  whole-module (a one-line edit costs nearly a full rebuild, testlangs/swift/docs);
  C++23 headers under GCC 16 make gpu-box's C++ build 4 times the Mac's.
- **No-op rebuilds are instant everywhere except Odin**, which has no
  incremental build: every build compiles the whole program again (18 s on
  the Mac, 38 s on gpu-box), all in one LLVM thread.
- Go builds natively on gpu-box in 7 s (its cgo part with gpu-box's GCC)
  and TypeScript's `bun build --compile` in 0.3 s. gpu-box's Odin, C, C++
  and Swift times are 1.5 to 4 times the Mac's, Go's 1.4 times (a 2020
  desktop CPU with other jobs running against an M1 Pro). The Go and
  TypeScript binaries installed on Linux are still cross-compiled on the
  Mac (Go with `zig cc` for the cgo part); the native builds were only
  timed.

Toolchains: [shootout/toolchains.csv](shootout/toolchains.csv). Zig 0.17.1,
Rust 1.96.1, Apple clang 21 / GCC 16.2.1 (C, C++), Odin dev-2026-12, Go
1.27.3, Nim 2.4.2, Swift 6.4 (Mac) / 6.2.1 (gpu-box), Objective-C with Apple
Foundation / GNUstep Base 1.31.1 on libobjc2 2.2.1 (built from source on
Linux), CPython 3.15.2 (Mac) / 3.14.8 (Linux), Bun 1.3.13. On gpu-box, Go
1.27.3 (the official tarball, with GCC 16.2.1 for cgo) and Bun 1.3.13 (the
official installer) were added for these measurements, user-level only, in
`~/.local/opt/go` and `~/.bun`, with no shell configuration changed; they
are left installed.

### Disk used by builds and toolchains (added after the shootout)

Measured on 7 December, after the main runs, on the Mac and (later the same
day, under a 4-core lease, load average 11 to 22, 700 to 4,000 processes
while other users' jobs and another agent's parity run were going) on
gpu-box: each port built from a fresh copy with every compiler cache
pointed at an empty directory, counting everything the build wrote in the
tree and in the caches. "Release" is the build timed above. "Development"
is the normal edit loop: a debug build plus the test build (Zig `zig
build` + `zig build test`; Rust `cargo build` + `cargo test --no-run`; C
its build, unit tests and the ASan build, which is its debug build; C++
and Objective-C `make debug` + unit tests; Odin and Nim debug build +
tests; Go build + every test binary; Swift debug build + `--build-tests`;
TypeScript `bun install`, the bundle and `tsc --noEmit`; Python bytecode
for code and tests). Toolchain sizes are as installed on each host. On the
Mac every native port except Python and TypeScript also needs Apple's
Command Line Tools (1.35 GB) for the SDK and linker; on gpu-box C, C++,
Nim and Go's cgo part use the system GCC 16.2.1 (221 MB, plus 44 MB of
binutils). Data: [shootout/build-disk.csv](shootout/build-disk.csv);
scripts: `tools/shootout/build-disk.sh`, `tools/shootout/dev-disk.sh`,
`tools/shootout/split-cache.sh`.

| port | release build: Mac / gpu-box | development build: Mac / gpu-box | shared std cache (once per machine): Mac / gpu-box | toolchain: Mac | toolchain: gpu-box |
|---|---|---|---|---|---|
| Python | 1.3 / 1.3 MB | 1.5 / 1.5 MB | none | 112 MB (CPython) | 74 MB (system CPython 3.14) |
| Odin | 1.5 / 2.0 MB | 3.9 / 4.3 MB | none | 1.6 GB (Odin 90 MB + LLVM and lld 1.5 GB) | 0.54 GB (Odin 259 MB with LLVM linked in, + the system clang it links with, 280 MB with its LLVM libraries) |
| C | 1.1 / 1.5 MB | 11 / 24 MB | none | Command Line Tools only | GCC only |
| Objective-C | 1.7 / 3.5 MB | 12 / 24 MB | none | Command Line Tools only | system clang 23 (280 MB with its LLVM libraries) + GNUstep Base and libobjc2 built from source: 18 MB installed, plus a 130 MB build tree and a 174 MB cmake to build them |
| Go | 15 / 13 MB | 35 / 30 MB | about 66 to 79 / 64 to 67 MB | 270 MB | 275 MB (+ GCC for cgo) |
| Zig | 21 / 36 MB | 60 / 155 MB | 58 / 61 MB | 250 MB | 406 MB |
| Nim | 9.3 / 11 MB | 65 / 80 MB | none (std is compiled into each project's cache) | 34 MB | 190 MB (with docs and tests) + GCC |
| TypeScript | 0.3 / 97 MB | 84 / 85 MB | none | 60 MB (Bun) | 97 MB (Bun) |
| C++ | 5.6 / 8.6 MB | 156 / 309 MB | none | Command Line Tools only | GCC only |
| Swift | 52 / 27 MB | 163 / 81 MB | none (std ships prebuilt) | about 1 GB (inside Xcode or the Command Line Tools) | 3.2 GB (the Ubuntu 24.04 tarball, unpacked) |
| Rust | 8.8 / 10 MB | 192 / 282 MB | none (std ships prebuilt) | 0.55 GB for the Mac target (1.2 GB with the extra targets installed here) | 0.61 GB for the Linux target (0.74 GB with the Windows target installed there) |

The build columns are this project's own output. Zig and Go also compile
their standard library on first use into a cache shared by every project
on the machine; that is listed separately (Zig: its global cache, measured
directly; Go: a cache warmed with the standard packages vitals imports,
so the figure is approximate). With empty caches a first build writes
both: Zig 78 MB release and 118 MB development on the Mac, 97 and 219 MB
on gpu-box; Go 80 and 114 MB on the Mac, 68 and 97 MB on gpu-box.
Rust's development build is almost all debug info and
incremental-compilation state; it is small here because the Rust port has
one dependency. Rust build output grows with the number of crates times
every profile, feature set and target built, which is why Rust projects
with large dependency trees reach hundreds of GB of build products while
this one stays under 300 MB.

On Linux the debug builds of the C-family ports, Zig and Rust are 1.5 to
2.6 times the Mac's (not investigated; GCC's and Linux's debug
information is the likely difference), while Swift's are half the Mac's. TypeScript's Linux release build is the 97 MB
self-contained executable (`bun build --compile`, the Bun runtime inside)
where the Mac build is a 0.3 MB bundle. Toolchain sizes differ more than
build sizes: Swift's Linux toolchain is 3.2 GB, and Objective-C on Linux
needs GNUstep built from source with clang and cmake.

### Size and what it needs at run time

The installed artifacts as they are on the hosts, in bytes. "Stripped"
strips the Linux binaries that were installed unstripped (Odin, Go; Swift
has been installed stripped since fixes4); the Mac binaries are already
stripped. Data:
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
| Swift | 1.58 MB | 8.7 MB (after fixes4; 17.8 MB unstripped in the main runs) | the Swift runtime: part of macOS; linked statically on Linux (plus libstdc++) | 0 |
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
- The previous recorded runs ([PARITY.md](PARITY.md)) also listed `keys` and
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
([PARITY.md](PARITY.md)).

### Zig bugs the ports found

Porting turned out to be an adversarial review of the reference: every
port reread the Zig code with different rules, and most found real bugs.
Counts are what each port's COMPARISON.md lists as new (bugs already listed
by an earlier port are not counted again); all were fixed in Zig or are
recorded in [PARITY.md](PARITY.md). Data:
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
  writers redone; testlangs/zig/docs/DEV-NOTES.md). Its std xz decoder skipped block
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

## Summary

This table is the state of 7 December. Several of its gaps had ordinary
causes that were fixed on 10 December; see
[Known gaps and their fixes](#known-gaps-and-their-fixes-added-10-december)
and the revised table there.

Each column ranks the ports on one axis, best first, with ties in one
cell. The rankings come from the sections above. The runtime columns were
measured under load, so ports in the same cell are not distinguishable.

| axis | best | middle | worst |
|---|---|---|---|
| idle daemon CPU (§1) | C, C++, Odin, Rust, Zig, Nim, Objective-C, Swift (0.17-0.20% Mac/gpu-box, 0.09-0.10% nas) | Go (+20-55%) | Python (+40-85%), TypeScript (1.4-3.5x) |
| idle daemon memory (§1) | C, Rust, C++ (5-16 MB) | Zig, Odin, Nim, Swift (8-20 MB) | Go, Objective-C on Linux (17-30 MB), Python (25-37 MB), TypeScript (77-126 MB) |
| TUI cost (§2) | Zig, C++, Odin, Rust (0.05-0.09%) | Nim, Go, Swift, C, Objective-C (0.09-0.17%) | TypeScript (about 0.6%, 85-130 MB), Python (about 1%, 1.9 to 2.5% in the fleet view) |
| daemon cost with a client (§2) | all compiled ports except Go (0.29-0.65%) | Go (+40-80% on Linux) | Python, TypeScript (1.5-2x) |
| start-up (§3) | all compiled ports (25-55 ms) | | Python, TypeScript (85-125 ms) |
| export / summary (§3) | Rust, then C++, Odin, Go | Zig, Nim, Swift; C and Objective-C exports | TypeScript (3-6x), Python (7-18x) |
| import (§3) | C, C++, Objective-C, Zig; Rust on Linux | Nim, Go (Linux), Swift, Odin (Mac) | Rust and Go on the Mac (durable syncs), Odin on Linux, TypeScript, Python |
| clean build (§4) | Python, TypeScript (none), C, Objective-C, Go, Nim (under 6 s) | C++, Odin, Rust, Zig with std cached (13-28 s) | Swift (40-62 s), Zig from empty caches (80-136 s) |
| incremental build (§4) | all except Odin (under 2.5 s) | | Odin (full rebuild every time, 18-38 s) |
| size and deployment (§4) | C (0.4-0.5 MB, no runtime) | Objective-C (Mac), Nim, C++, Rust, Zig, Odin (1-2 MB, self-contained) | Go (5 MB), Swift on Linux (8.7 MB), Objective-C on Linux (GNUstep built from source), Python and TypeScript (60-100 MB runtime) |
| parity with Zig (§5) | Rust (every check) | C, C++, Odin, Nim, Swift, TypeScript (only the timing-dependent CLI summary) | Python (one load-related timeout), Go (two behaviour differences), Objective-C (one intermittent crash on Linux) |
| run-time safety checks (§5) | Rust, Swift, Nim, Zig (bounds and overflow checked); Python, TypeScript (memory-safe) | Go, Odin (bounds checked, overflow wraps) | C, C++, Objective-C (nothing checked; they rely on ASan/UBSan runs and fuzzing) |
| Zig bugs found (§5) | Rust (17), C (8 + about 20), C++ (10) | Odin, Go (7), Swift (5) | Nim (3), Objective-C (2), Python (1), TypeScript (0); later ports started from the earlier lists |
| first-version effort (§6) | Python, Odin, TypeScript, Rust (1.6-2.2 active h) | Swift, Nim (2.4-2.6 h) | C, Go, Objective-C, Zig, C++ (3.2-3.9 h) |
| source size (§4) | Nim, Swift, Python (15-16.5k lines) | TypeScript, Zig, Odin, C++, Rust (17-19.5k) | Objective-C, C (21k), Go (23k) |

## Which to keep

The decision that followed: **Rust was kept** and is now `vitals`; the
others are frozen in [testlangs/](https://github.com/theontho/bedside-testlangs/blob/main/testlangs/README.md). The analysis below is
as written before it.

At run time the measurements do not separate the eight compiled ports
without a garbage collector: Zig, Rust, C, C++, Odin, Nim, Swift and
Objective-C. Their daemons cost the same 0.17 to 0.20% of a core at idle,
and the remaining cost is the kernel work of sampling, which every port
does the same way. Their TUIs differ by hundredths of a percent, and they
all start in under 60 ms. The decision therefore rests on safety, parity,
tooling and deployment, not speed. A few ports drop out on runtime cost
alone:

- **Python and TypeScript** cost 1.5 to 3.5 times as much CPU, 2 to 10
  times as much memory, and a 60 to 100 MB runtime for a tool meant to run
  always. Python's TUI alone uses 1 to 2% of a core. Both were the
  cheapest to write and are useful as executable specifications, but
  neither fits the "near-zero overhead" goal.
- **Go** works well and builds fast, but costs 20 to 55% more CPU and twice
  the memory of the leaders. It also has the largest source and binary,
  and two small behaviour differences from Zig.
- **Objective-C** is fine on macOS but needs a hand-built GNUstep on Linux,
  and it had the only crash in the shootout's hostile tests.
- **Swift** runs well, but on Linux it ships an 8.7 MB runtime, its builds
  are the slowest, and Arch is not an official platform.

That leaves five ports, each with a clear trade-off:

- **Zig** (the reference). Small, self-contained binaries; bounds and
  overflow checks stay on in the installed build; cross-compiling needs no
  setup (`zig cc` already cross-compiles Go's cgo part). Against it:
  the toolchain is pre-1.0 (about 15 breaking changes in the move to
  0.17), clean builds are the slowest when the caches are empty, and the
  ports found about 80 real bugs in it, with 11 more from the parity
  harness.
- **Rust**. The only port with every parity check passing. It has the
  strongest compile-time guarantees and overflow checks left on in
  release, and it was the fastest exporter. As the first port it found
  17 Zig bugs. It has a mature and stable toolchain, and uses one dependency
  (`libc`). Against it: 118 `unsafe` blocks at the OS boundary, a 19 to
  28 s release build, and slower imports on macOS because of its stricter
  syncs.
- **C**. The smallest binary (430 KB), a 2 to 4 s build, no runtime, and
  one of the fastest imports. Its fuzzing and sanitizer coverage is the deepest,
  and it found the most serious Zig bug. Against it: nothing is checked at
  run time, so its safety depends on sanitizer and fuzz discipline being
  kept up for every change. Its export is also 3 to 5 times slower than
  Rust's.
- **C++**. Nearly C's footprint with RAII and `std::expected`. Against it:
  overflow is unchecked as in C, and builds are slow on GCC.
- **Nim** and **Odin**. Both are compact and quick to write. Nim keeps
  bounds, overflow and range checks in release; Odin checks bounds only.
  Against them: smaller ecosystems, Nim's identifier-style clashes and
  Odin's lack of incremental builds and of overflow checks.

**Recommendation.**

- If one implementation is kept, **Rust** has the best combined record
  here. It ties for the lowest runtime cost and passes every parity check.
  Its run-time checks are equal to Zig's and backed by stronger
  compile-time ones, and its toolchain will not move under it. That
  stability is the main practical difference from Zig.
- **Zig** is the close alternative. It is the reference, it is just as
  cheap at run time, and it is better at cross-compiling. Keeping it means
  accepting a pre-1.0 language and standard library.
- Keep **C** only if the smallest footprint matters more than run-time
  checks.
- The rest of the ports cost the same as these or more at run time, and
  none has an advantage that would outweigh the others.
- Whichever is kept, the parity harness (`parity/`) and at least one
  independent port are worth keeping in CI as an oracle. Writing the ports
  found more Zig bugs than any other activity in the project.

### Fixed after the shootout (branch fixes4, 7 December)

- **Objective-C exit crash**: not in vitals' code. Under GNUstep,
  libobjc2 2.2 frees its weak-reference table in an exit handler that
  runs before GNUstep's own, which then releases `NSUserDefaults` into the
  freed table (about 1 exit in 100 after any failed JSON parse). vitals-objc
  now ends with `_exit` under GNUstep: 0 crashes in 1,000 release and 1,020
  sanitizer runs that used to crash about 1% of the time.
- **Go**: an empty job key now answers like Zig, and `--help` matches Zig
  byte for byte (`--listen` is still accepted).
- **Swift on Linux**: the installed binary is stripped, 17.8 MB to 8.7 MB.

The measurements above are from before these fixes.

### Full order (added after the shootout)

A later review ranked all eleven, discounting the Zig-bug counts for the
order the ports were written in (see Caveats) and adding build disk use:

1. **Rust**: ties for lowest cost, every parity check, strongest
   compile-time and run-time checks, stable toolchain; heaviest
   development build and toolchain.
2. **Zig**: as cheap, cheapest TUI, best cross-compiling; pre-1.0 churn and
   slow cold builds. Close to a tie with Rust.
3. **Nim**: least code, 6 s builds, 34 MB toolchain, small
   development build, release checks on; small ecosystem.
4. **C++**: as cheap, fast import/export, mature tooling; no memory safety,
   slow GCC builds, large debug builds.
5. **C**: smallest binary and fastest build; no run-time checks, slow export.
6. **Odin**: lowest idle CPU, fastest `summary`; no incremental builds,
   1.5 GB LLVM dependency, slow Linux import.
7. **Swift**: cheap at run time; slowest builds, 8.7 MB Linux runtime.
8. **Go**: simple; 20 to 55% more CPU, twice the memory, most code.
9. **Objective-C**: needs GNUstep built from source on Linux, whose runtime
   caused the one crash (worked around since).
10. **TypeScript**: 1.4 to 3.5 times the CPU, 77 to 126 MB.
11. **Python**: the costliest TUI and 5 to 30 times slower queries and imports.

## 11 December: a fourth host, Raspberry Pi 4 (arm64)

On 11 December all sixteen implementations were measured on a Raspberry
Pi 4 (four Cortex-A72 cores at 1.5 GHz, 4 GB, Debian 13, root file system
on the SD card) with the round 2 method below: every daemon at
`interval = 1`, the same windows, the same fixed-data latency method. The
numbers are in the `*-pi-dec11.csv` files in [shootout/](shootout/), the
raw samples in `shootout/raw/*-pi-dec11/`, and the Pi is the fourth panel
in the site's charts.

**Setup.**
- The binaries were built in arm64 Debian containers on the Mac and only
  run on the Pi.
- The CPU governor was `performance` for the run (back to `ondemand`
  afterwards). No window was throttled (throttle flags 0x0 throughout, 38 to 45 °C, 1.5 GHz).
- The Pi was quiet: 186 processes (183 to 187) and a 1-minute load average
  of 0.37 (0 to 3.0) in the idle window, 0.05 in the TUI window.
- Windows (PST, 11 December): idle 10:50 to 11:05, TUI 11:06 to 11:16,
  many processes (1,700 added `sleep` processes, 1,885 in all) 11:18 to
  11:33. All sixteen windows were rerun after the arm64 fixes below; the
  first set is kept outside the repository as superseded data.
- Every port's export was byte-identical to Zig's on the Pi.

**Headline results.**
- **The compiled ports still tie** at idle: C++ 0.063, C 0.064, Odin 0.066,
  Rust 0.067, Zig 0.068 and Nim 0.069% of a core; Swift 0.077 and
  Objective-C 0.090.
- **The spread widens a lot.** TypeScript's idle daemon costs 11.7 times
  C's on the Pi (0.748% against 0.064%; 11.9 times C++'s), against 3.1
  times on gpu-box, 5.3 times on nas and 2.1 times on the Mac. Python costs
  5.0 times C, against 1.6 to 1.9 times elsewhere. The compiled floor
  drops, but the runtime ports cost more in absolute terms: TypeScript
  0.748% against about 0.46% on the Linux hosts, Python 0.319% against
  0.16 to 0.25%.
- **TUI window.** The TUIs run from C at 0.147% (Zig 0.162%) to TypeScript
  at 1.78% and Python at 4.20%. Under a TUI the daemons run from C at
  0.310% to Java at 0.855% and TypeScript at 1.33%.
- **Many processes.** 1,700 added processes added 0.06 to 0.07 points to
  the compiled ports and 0.08 to 0.11 to Kotlin, Java and Common Lisp.
  Python and TypeScript came out below their idle window, within
  TypeScript's wide spread.
- **Latency is about 3 times slower.** C's full frame takes 279 ms against
  97 to 121 ms elsewhere. Zig, Rust, C, C++, Odin, Go, Nim, Swift, C# and
  Kotlin/Native tie at 148 to 156 ms to first paint and 279 to 290 ms to a
  full frame; Objective-C and Common Lisp take about 340 ms to a full
  frame, Python and TypeScript about 550 ms, Java about 1,006 ms.
- **`--dump` takes 2.6 s in every compiled port**, on the Pi as on the other
  three hosts (2.8 to 3.4 s for the runtime ports on the Pi), so it is a
  floor common to all ports, not a port difference.

Runtime windows, % of one core (sub-window range in brackets) and MB:

| port | idle: CPU % | idle: RSS MB mean / max | 1,885 processes: CPU % | TUI: CPU % | TUI: RSS MB mean / max | daemon serving its TUI: CPU % |
|---|---|---|---|---|---|---|
| Zig | 0.068 (0.063-0.077) | 6.0 / 6.2 | 0.124 (0.123-0.127) | 0.162 (0.158-0.167) | 4.7 / 4.7 | 0.312 (0.300-0.325) |
| Rust | 0.067 (0.063-0.073) | 4.4 / 5.0 | 0.124 (0.120-0.127) | 0.190 (0.183-0.200) | 3.7 / 3.7 | 0.330 (0.317-0.333) |
| C | 0.064 (0.060-0.070) | 3.4 / 3.4 | 0.122 (0.120-0.127) | 0.147 (0.142-0.150) | 3.2 / 3.2 | 0.310 (0.308-0.317) |
| C++ | 0.063 (0.060-0.070) | 5.2 / 5.4 | 0.123 (0.120-0.127) | 0.177 (0.167-0.183) | 5.0 / 5.0 | 0.325 (0.317-0.333) |
| Odin | 0.066 (0.060-0.073) | 4.8 / 4.9 | 0.132 (0.127-0.137) | 0.210 (0.200-0.217) | 4.8 / 4.8 | 0.325 (0.317-0.333) |
| Go | 0.114 (0.103-0.130) | 10.2 / 11.7 | 0.174 (0.170-0.177) | 0.283 (0.275-0.292) | 11.5 / 11.9 | 0.492 (0.483-0.500) |
| Nim | 0.069 (0.063-0.077) | 6.4 / 6.5 | 0.127 (0.123-0.130) | 0.240 (0.233-0.250) | 4.7 / 4.7 | 0.327 (0.317-0.333) |
| Swift | 0.077 (0.073-0.080) | 8.7 / 8.9 | 0.137 (0.130-0.140) | 0.247 (0.242-0.250) | 8.1 / 8.1 | 0.418 (0.417-0.425) |
| Objective-C | 0.090 (0.083-0.100) | 20.4 / 20.4 | 0.160 (0.157-0.163) | 0.297 (0.283-0.308) | 18.7 / 18.7 | 0.350 (0.342-0.358) |
| Python | 0.319 (0.190-0.567) | 20.9 / 22.1 | 0.300 (0.293-0.307) | 4.203 (4.058-4.392) | 19.0 / 19.0 | 0.965 (0.950-1.008) |
| TypeScript | 0.748 (0.583-0.933) | 90.8 / 116.0 | 0.583 (0.380-0.697) | 1.782 (1.050-2.408) | 98.2 / 124.4 | 1.332 (1.267-1.508) |
| Java | 0.216 (0.190-0.267) | 58.9 / 60.7 | 0.307 (0.297-0.313) | 0.573 (0.417-0.850) | 52.8 / 53.0 | 0.855 (0.800-1.033) |
| C# | 0.119 (0.117-0.123) | 10.0 / 10.0 | 0.186 (0.180-0.190) | 0.233 (0.225-0.242) | 8.9 / 8.9 | 0.455 (0.442-0.475) |
| Kotlin/Native | 0.149 (0.140-0.163) | 12.8 / 15.3 | 0.236 (0.233-0.240) | 0.348 (0.342-0.358) | 14.6 / 14.8 | 0.547 (0.525-0.567) |
| Kotlin/JVM | 0.213 (0.183-0.270) | 66.5 / 67.9 | 0.318 (0.310-0.323) | 0.695 (0.533-1.033) | 59.6 / 60.4 | 0.760 (0.692-0.942) |
| Common Lisp | 0.102 (0.093-0.120) | 46.6 / 49.4 | 0.186 (0.177-0.193) | 0.588 (0.575-0.608) | 45.6 / 52.4 | 0.722 (0.708-0.733) |

| port | first paint | full frame | --dump | export 1d | export 1d MB/s | summary 1d | import | import rows/s |
|---|---|---|---|---|---|---|---|---|
| Zig | 150 | 283 | 2596 | 1360 | 7.9 | 726 | 2177 | 35k |
| Rust | 151 | 282 | 2600 | 1315 | 8.1 | 590 | 1874 | 41k |
| C | 148 | 279 | 2600 | 1189 | 9.0 | 556 | 1868 | 41k |
| C++ | 150 | 281 | 2599 | 1619 | 6.6 | 578 | 1959 | 39k |
| Odin | 150 | 283 | 2601 | 1817 | 5.9 | 892 | 2107 | 37k |
| Go | 155 | 289 | 2602 | 1490 | 7.2 | 962 | 2380 | 32k |
| Nim | 150 | 283 | 2601 | 1381 | 7.7 | 646 | 2518 | 31k |
| Swift | 152 | 282 | 2600 | 1439 | 7.4 | 678 | 2140 | 36k |
| Objective-C | 205 | 336 | 2603 | 1872 | 5.7 | 874 | 1989 | 39k |
| Python | 368 | 544 | 3008 | 21380 | 0.5 | 10124 | 46587 | 2k |
| TypeScript | 349 | 566 | 3015 | 3265 | 3.3 | 1404 | 6668 | 12k |
| Java | 785 | 1006 | 3406 | 3534 | 3.0 | 1910 | 4595 | 17k |
| C# | 152 | 283 | 2620 | 2341 | 4.6 | 1554 | 3401 | 23k |
| Kotlin/Native | 156 | 290 | 2598 | 4794 | 2.2 | 2738 | 4406 | 18k |
| Kotlin/JVM | 817 | 1040 | 3402 | 4155 | 2.6 | 2454 | 5556 | 14k |
| Common Lisp | 162 | 343 | 2796 | 8624 | 1.2 | 4692 | 5890 | 13k |

The latency tables are medians of 10 runs (import: 5), in ms. The one-day
export is 10.7 MB on the Pi.

### Why the Pi's idle cost is the lowest

Process count explains only a small part of it; most of the difference is
how much hardware each host's collector reads every second. What Zig's
daemon does with no client attached (`daemon.zig` `tick`,
`collect_linux.zig` `sample`, `jobs.zig` `tick`):

- **Every second** it reads `/proc/stat`, `/proc/loadavg`, `meminfo`,
  `vmstat`, `diskstats`, `net/dev` and the PSI files through kept file
  descriptors, each hwmon temperature, CPU frequencies, RAPL, NVML or
  amdgpu, ZFS ARC statistics and file-system statistics, and appends the
  sample to the database. None of this depends on the number of processes.
- **Every 2 s** the jobs tracker walks the `.slice` directories under the
  cgroup root (units, not processes) and reads counters for live jobs, with
  GPU data while jobs run.
- **Every 30 s** `scanProcs` lists `/proc` and reads `/proc/<pid>/comm` for
  every process, for the process count and the claude/codex/node counts.
  This is the only part that grows with the number of processes.
- **Only while a client asks** does it run the full per-process scan for
  the process box (`procs.scan`).

`vitals-zig bench-sample -n 60 --sleep-ms 1000` and `bench-jobs` on each
Linux host:

| | Raspberry Pi 4 | nas | gpu-box |
|---|---|---|---|
| collector CPU per sample (1 a second) | 648 µs (0.065% of a core) | 848 µs (0.085%) | 1,100 µs (0.110%) |
| series collected | 57 | 86 | 93 |
| temperature reads | 7 µs (one sensor) | 346 µs | 1,013 µs |
| GPU reads | none | amdgpu 230 µs | NVML 374 µs |
| jobs tracker, every 2 s | 223 µs, 0 jobs | 191 µs, 0 jobs | 1,015 µs, 5 jobs |
| processes in the idle window | 186 | 451 | 644 |
| measured idle cost (C) | 0.064% | 0.088% | 0.149% |

- **The collector alone predicts the idle cost:** 0.065% against 0.064%
  measured on the Pi, 0.085% against 0.088% on nas. gpu-box adds RAPL and
  the jobs tracker's NVML and cgroup work for live jobs, about 0.04 points
  more.
- **Process count is a small term.** The many-process windows add about
  0.034 points per 1,000 processes on the Pi (186 to 1,885) and 0.032 on
  gpu-box (644 to 3,723). The two slopes agree and match one `comm` read
  per process every 30 s. At idle that is about 0.006% on the Pi, 0.015% on
  nas and 0.021% on gpu-box, so process count explains about 0.015 of the
  0.085-point gap to gpu-box (under a fifth) and about 0.009 of the
  0.024-point gap to nas.
- **The rest is hardware.** gpu-box has many hwmon sensors, NVML, RAPL and
  live jobs; nas has hwmon, amdgpu and ZFS; the Pi has one thermal zone, no
  GPU and no RAPL, so its slower Cortex-A72 still does the least work.
- **Caveats.** The bench sub-timings are wall time, not CPU. The benches
  ran on live hosts (gpu-box at a load of 7.75 with 5 jobs), and the Pi's
  overlapped the Java latency rerun at about 0.07% of one core. The Mac
  uses a different collector and is not comparable.

### Four arm64 bugs, and why parity missed them

1. **C#, Java and Kotlin/JVM served empty process lists.** They used
   x86-64's value of `O_DIRECTORY` (0x10000), which on arm64 is
   `O_DIRECT`, so `open("/proc")` failed. C# also had x86-64's
   `O_NOFOLLOW`; arm64's is 0x8000. Fixed in
   `testlangs/csharp/src/Libc.cs`, `testlangs/java/src/vitals/Native.java`
   and `testlangs/kotlin/src/jvm/FdJvm.kt`.
2. **Common Lisp read the wrong file time.** On arm64 it read `st_mtim` at
   offset 72, which is `st_atim`; the offset is 88 on Linux on both
   architectures. Fixed in `testlangs/lisp/src/sys.lisp`.
3. **Kotlin/Native had no arm64 Linux target.** `linuxArm64()` was added to
   `testlangs/kotlin/build.gradle.kts` and documented in its README.

A probe compared the `O_*` flags, `struct stat`, `statfs`, `dirent`,
`epoll_event`, ioctl, termios, socket, errno and signal values on both
architectures; only the open flags and the stat layout differ, and on x86
the fixes leave every value unchanged. Parity had not caught the empty
process lists because `dump-real-daemon` compares clients against the same
daemon. Under a TUI, the Java and Kotlin/JVM daemons now cost about 3
times their first (broken) figures, since they now return processes.

### How the Pi run differs

- **Toolchains.** GCC 14.2 instead of 16.2.1 for C, C++, Nim and Go's cgo.
  Objective-C was built with clang 23.1.8 from apt.llvm.org, because
  Debian's clang 19 crashed in the LTO link. Kotlin/Native was built in an
  amd64 container (Rosetta), because Kotlin/Native has no arm64 Linux
  compiler host. Zig was built with `-Dcpu=cortex_a72`, because native
  detection picked the Mac's CPU. Python is Debian's 3.13.5, not 3.14.8.
  Swift is the Ubuntu 24.04 tarball. SBCL, Nim and Odin were built from
  source.
- **Latency was merged from three passes:** dump, export, summary and
  import for twelve ports (06:48 to 08:07, load 1.1); first frames only,
  for all ports, with `FF_MIN_SENSORS=1` because the Pi has a single sensor
  reading (09:37 to 09:47, load 0.7); and every test for Java, C#,
  Kotlin/JVM and Common Lisp after their fixes (11:33 to 11:49, load 1.9).
  `tools/shootout/first-frame.py` gained `--min-sensors`, and
  `latency.sh` gained `FF_MIN_SENSORS` and `FIRST_FRAME_ONLY`.
- **Parity ran in quick mode only** (`--quick --skip hostile-auth`); the
  quick run alone took about 1.5 hours on the Pi. Java, C#, Kotlin/JVM and
  Common Lisp were rerun after their fixes and merged into
  `parity-pi-dec11.csv`. Every port except Zig and Rust shows the
  clock-anchored `cli` summary differences seen on the other hosts. Python
  hangs on the `pipelined-1.5MiB` hostile-client case. Common Lisp has one
  hostile-client hang and one differing answer, which recur when it runs
  alone; it is too slow on the Pi.
- **Other.** Leases were 6 GB instead of 8 GB. The Pi has no `lsof`, so
  the client check used `ss`. Memory was never short: at least 2.87 GB
  stayed available with all sixteen daemons and the TUIs running.

## 11 December: same interval everywhere (round 2)

Round 1 (the [10 December](#10-december-sixteen-implementations-leveled)
measurement) sampled every 2 s on the Mac, macOS's default, and every
1 s on Linux. Round 2 repeated the whole measurement the same evening
with every daemon at 1 s. The numbers are in the `*-dec11.csv` files in
[shootout/](shootout/), the raw samples in `shootout/raw/*-dec11/`, and
the charts on the project site's shootout pages, which now show round 2.

**What changed in the method.**
- Every port's `config.toml` on all three hosts got `interval = 1`, and
  so did every latency scratch daemon (`latency.sh`, `SCRATCH_INTERVAL=1`).
  Every daemon reported a 1 s interval in `status`. On the Mac, where the
  default is 2 s, a 20 s export had 19 to 20 samples for every port, so
  every port honoured the setting. Linux already sampled at 1 s, so the
  same check cannot show that the Linux ports read the key.
- The runtime windows started at 21:20 PST on 10 December (epoch
  1796966400), with round 1's offsets: idle 21:20 to 21:35, TUI 21:36:30
  to 21:46:30, the remote no-client windows 21:47:30, the gpu-box fleet
  window 21:53:35, the Mac fleet window 21:59:55, and the many-process
  window on gpu-box 22:06 to 22:21. The daemons had run for 81 to 85
  minutes (round 1: at least 49).
- Build time and build disk were measured on gpu-box as well as the
  Mac. Round 1 had the Mac only.
- Parity ran the full harness, not `--quick`, with `--skip hostile-auth`.
  Round 1's parity runs never finished, so no `parity-*-dec10.csv` exists.
- The services and scripts were otherwise as in round 1: the same units
  (`Nice=5`, `Restart=on-failure`, no CPU or IO weights), the same build
  commands, and the same fixed-data latency method with 10 runs (import 5).

**What repeated.** On Linux, round 2 reproduced round 1. Per port, the
idle daemons came to ×1.00 of round 1 on gpu-box and ×0.99 on nas, and
the TUIs ×0.98 and ×0.99 (medians over the sixteen), with the same three
leaders and the same three trailers in each. The single exception is
TypeScript's idle daemon, below. Two gpu-box windows rose for every port,
and in both gpu-box held more processes than in round 1:

| window (gpu-box) | median ratio, round 2 / round 1 | processes, round 1 → round 2 | load (1 min), round 1 → round 2 |
|---|---|---|---|
| daemon serving its TUI | ×1.19 (×1.02 to ×1.25) | 1,580 → 1,927 (663 to 3,806) | 20.7 → 44.3 |
| idle, many processes | ×1.28 (×1.17 to ×1.36) | 2,180 → 3,723 (2,637 to 5,632) | 10.7 → 34.9 |
| fleet TUI | ×1.11 | 1,426 → 1,635 | 16.4 → 27.1 |

In the many-process window, other users' processes came on top of the
1,700 `sleep` processes the window adds, so walking `/proc` added 0.09
to 0.13 points to each daemon over its idle window, against 0.03 to 0.05
in round 1 (TypeScript 0.05, because its idle window held the garbage
collection described below). On nas, whose process count did not change (about 450), the
daemons serving a TUI came to ×0.99 of round 1.

**What changed: the Mac.** Sampling every second raised the Mac's costs
by about the same factor for every port (medians over ports):

| window (Mac) | median ratio, round 2 / round 1 | range over ports |
|---|---|---|
| idle daemon | ×1.37 | ×1.31 (Objective-C) to ×1.85 (TypeScript) |
| daemon serving its TUI | ×1.44 | ×1.40 (Kotlin/Native) to ×1.62 (Go) |
| TUI | ×1.52 | ×1.40 (Java) to ×1.76 (TypeScript) |
| remote daemon, no client | ×1.35 | ×1.23 (Odin) to ×1.51 (Go) |
| daemon serving a fleet TUI | ×1.17 | ×1.11 (Odin) to ×1.38 (Go) |
| fleet TUI | ×1.10 | ×0.93 (TypeScript) to ×1.23 (Python) |

Idle daemon CPU, % of one core:

| port | Mac round 1 (2 s) | Mac round 2 (1 s) | ratio | gpu-box round 1 | gpu-box round 2 | nas round 1 | nas round 2 |
|---|---|---|---|---|---|---|---|
| Zig | 0.184 | 0.251 | 1.36x | 0.151 | 0.149 | 0.093 | 0.090 |
| Rust | 0.172 | 0.229 | 1.33x | 0.151 | 0.149 | 0.092 | 0.089 |
| C | 0.186 | 0.249 | 1.34x | 0.149 | 0.149 | 0.089 | 0.088 |
| C++ | 0.186 | 0.251 | 1.35x | 0.147 | 0.144 | 0.092 | 0.088 |
| Odin | 0.178 | 0.238 | 1.34x | 0.149 | 0.146 | 0.090 | 0.088 |
| Go | 0.193 | 0.310 | 1.61x | 0.199 | 0.179 | 0.129 | 0.128 |
| Nim | 0.183 | 0.254 | 1.39x | 0.150 | 0.152 | 0.093 | 0.091 |
| Swift | 0.196 | 0.262 | 1.34x | 0.156 | 0.157 | 0.097 | 0.093 |
| Objective-C | 0.189 | 0.248 | 1.31x | 0.169 | 0.169 | 0.104 | 0.101 |
| Python | 0.267 | 0.409 | 1.53x | 0.240 | 0.248 | 0.162 | 0.164 |
| TypeScript | 0.284 | 0.526 | 1.85x | 0.396 | 0.466 | 0.312 | 0.463 |
| Java | 0.220 | 0.308 | 1.40x | 0.217 | 0.216 | 0.163 | 0.162 |
| C# | 0.192 | 0.259 | 1.35x | 0.177 | 0.178 | 0.121 | 0.120 |
| Kotlin/Native | 0.203 | 0.283 | 1.39x | 0.187 | 0.190 | 0.131 | 0.132 |
| Kotlin/JVM | 0.240 | 0.331 | 1.38x | 0.219 | 0.216 | 0.149 | 0.149 |
| Common Lisp | 0.207 | 0.283 | 1.37x | 0.172 | 0.172 | 0.109 | 0.109 |

**Go on the Mac** rose most (×1.61 idle, ×1.62 serving a TUI). With two
sampling rates, each port's Mac idle cost splits into a fixed part and a
part per sample. Going from one sample every 2 s to one a second added
0.117 points to Go, against 0.057 to 0.091 for the other compiled ports
(Java and Kotlin/JVM included), while Go's fixed part is the smallest
(0.076 points; Zig's is 0.117). Go's cost on macOS is therefore dominated
by the work it does on each sample, plausibly the cgo calls into
IOReport, SMC and IOKit made on every sample (each cgo call switches
stacks and threads). It was not profiled further. Python (×1.53) and
TypeScript (×1.85) show the same pattern, more strongly.

**TypeScript's idle daemon on Linux** rose from 0.312 to 0.463% on nas
and from 0.396 to 0.466% on gpu-box. Nothing about the build or the
settings changed: `testlangs/ts` is byte-identical between the rounds,
both were built on gpu-box with Bun 1.3.13 and the same flags, and the
units run the same command with only `BUN_JSC_numberOfGCMarkers=1` set.
In the 10-second samples each host's idle window has exactly one interval
with a burst of 1.1 to 1.55 s of CPU (gpu-box 11.2% at about 21:27:50,
nas 15.5% at about 21:32:20); every other interval is at 0.1 to 0.8%, as
in round 1. The burst is a JavaScriptCore full collection: on nas the
resident memory fell from 89 to 52 MB around it, and on gpu-box it had
grown steadily (124 MB mean, against 72 MB in round 1) up to the burst.
The idle heap grows by roughly 0.1 to 0.2 MB/s and is collected in a
1 to 1.5 s burst every so often, so a 15-minute window catches none or
one. The daemons were about 90 minutes old in this window, against about
50 in round 1, so the heap probably reached the full-collection threshold
inside the window this time and not last time.
- Mean over the window, collection included: 0.463% (nas), 0.466% (gpu-box).
- Steady state, the window without that interval: 0.294% (nas), 0.345%
  (gpu-box), at or below round 1.

Both are real costs of a garbage-collected daemon: the first is what it
costs over time, the second what it costs between collections. No other
window of either round, and no other port, had such a burst. This is
also why TypeScript's sub-windows spread so widely (nas 0.277 to 0.797).

**Tie groups.** The compiled ports (Zig, Rust, C, C++, Odin, Nim, Swift,
Objective-C) are often closer to each other than the measurement can
separate. The spread is taken two ways: each port's lowest to highest
sub-window (median over the eight), and, on Linux, the largest change of
a compiled port between rounds, which used the same settings there.
Where their whole range is about that size, their order is not a result,
and the pairs that swapped places between rounds (out of 28) show it:

| window | host | tie group | range (% of a core) | sub-window spread | largest change between rounds | pairs swapped |
|---|---|---|---|---|---|---|
| idle daemon | nas | Zig, Rust, C, C++, Odin, Nim (Swift 0.093, Objective-C 0.101) | 0.088-0.091 | 0.003 | 0.004 | 0 |
| idle daemon | gpu-box | Zig, Rust, C, C++, Odin, Nim (Swift 0.157, Objective-C 0.169) | 0.144-0.152 | 0.007 | 0.003 | 2 |
| idle daemon | Mac | all eight, and C# | 0.229-0.262 | 0.055 | (interval changed) | 8 |
| daemon serving its TUI | nas | all eight | 0.325-0.368 | 0.042 | 0.033 | 8 |
| daemon serving its TUI | gpu-box | all eight | 0.695-0.778 | 0.367 | 0.145 | 9 |
| daemon serving its TUI | Mac | all eight, C# and Go | 0.593-0.653 | 0.113 | (interval changed) | 7 |
| daemon serving a fleet TUI | gpu-box | all eight | 0.473-0.547 | 0.484 | 0.067 | 6 |
| daemon serving a fleet TUI | Mac | all eight, C# and Go | 0.367-0.403 | 0.059 | (interval changed) | 13 |
| remote daemon, one fleet TUI from gpu-box | nas | all eight | 0.237-0.273 | 0.026 | 0.010 | 1 |
| remote daemon, one fleet TUI from gpu-box | Mac | all eight, and C# | 0.470-0.523 | 0.142 | (interval changed) | 5 |
| idle, many processes | gpu-box | all eight | 0.239-0.261 | 0.052 | (process count changed) | 7 |

The sub-window spread is large on gpu-box because load spikes there lift
every port at once; on nas, where the load was similar in both rounds,
single compiled daemons serving a TUI still moved by up to 0.033 points
between rounds, against a group range of 0.043. The TUIs are the
exception: their order repeated (0 to 2 pairs swapped on each host), and
Zig had the cheapest TUI on all three hosts in both rounds.

**Export size.** The one-day export of the fixed data is 9,463,648 bytes
on the Mac in round 2, against 4,740,059 in round 1: the 2 s step halved
the rows. Linux is unchanged at 13,393,493 bytes on nas and 16,445,809 on
gpu-box. So of round 1's gap between the Mac's export and the Linux
hosts', a factor of two was the sampling interval, and the rest is the
different set of series each host collects. Mac export and summary times
in round 2 are therefore not comparable with round 1's; the 7-day export is
the same size in both rounds (2.40 MB on the Mac).

**Latency.** Every host was busier than in round 1 (load averages of
13 to 35 against 7 to 17), so compare ports within the round. On nas,
at nearly twice round 1's load, the latency tests took a median 1.23
times as long as in round 1; on gpu-box, at twice the load, 0.96 times,
with ports moving both ways. The orders of the groups did not change:
the compiled ports first paint in 30 to 64 ms, TypeScript and Python in
84 to 145 ms, the JVM ports in 156 to 271 ms; Python remains 7 to 28
times slower than C++ at export and import. On the Mac, the Common
Lisp and Kotlin/JVM imports took twice as long as in round 1 (43k and
57k rows/s, against 97k and 116k); both come from the rerun described
below.

**Builds.** The Mac's build times repeated round 1's within 15% (most
within 5%). gpu-box, measured for the first time since 7 December, is
the slower host for most ports: Zig 120 s from empty caches (Mac 84 s),
Kotlin/Native 106 s (74 s), Kotlin/JVM 63 s (44 s), Odin 32 s (21 s),
C# 17 s (10 s), and Odin's no-op rebuild 33 s (20 s). The development
builds of Zig, C, C++, Rust and Objective-C take 1.4 to 2.6 times their
Mac size on gpu-box, and Swift's half (82 MB against 165). Lines of code
differ from round 1 only in Nim (+13), Java (+1) and Common Lisp (+2
test lines). Data: `builds-dec11.csv`, `build-disk-dec11.csv`,
`loc-dec11.csv`, `toolchains-dec11.csv` (the same toolchains as round 1).

**Parity** (full harness, `--skip hostile-auth`, Zig as the reference).
- **Mac** (22:23 on 10 December to 00:54 on 11 December, 4 parallel jobs,
  `parity-mac-dec11.csv`): Rust, C, C++, Odin, Nim, Swift, Objective-C,
  TypeScript, Java, C#, Kotlin/Native and Kotlin/JVM matched Zig in all 22
  scored check groups. Go, Python and Common Lisp matched in 21: each
  differed in 1 of the 41 `hostile-client-answers` cases, the 1.5 MiB
  pipelined burst (39,321 queries), which failed with "connect failed:
  TimeoutError('timed out')". That is the probe's 5-second socket timeout
  on `sendall`: the daemon had not read the burst within 5 s. The daemons
  stayed alive and answered "ok". The run was under heavy load (the
  15-minute load average was about 21 at its end). Rechecked alone at
  00:55 with `--only hostile-client -j 1 vitals-zig vitals-go vitals-py
  vitals-lisp`, all three answered `R(nb=10,ns=1,tier=1m)` like Zig and
  were identical in all 41 cases. So the difference is load-dependent
  timing, not protocol. [PARITY.md](PARITY.md) already records that
  Python needs 4.2 s to read the burst; under load, Go and Common Lisp
  are now as close to the limit.
- **gpu-box** (third run, 01:27 to 04:00 on 11 December, kernel 7.3.6;
  the first two were cut off by gpu-box's shutdown at 23:11 and by the
  system-update reboot of both Linux hosts at 01:24, see the deviations):
  Rust, C, C++, Odin, Go, Nim, Swift, Objective-C, TypeScript and C#
  matched Zig in every check group. The other five differed in one or two
  groups, for two reasons, neither a protocol difference:
  - timing under load: Python missed the same 1.5 MiB burst as on the
    Mac, and Common Lisp also timed out on a 65,535-series query. Rerun
    alone, Common Lisp matched Zig; Python still needs longer than the
    5-second probe on gpu-box, as [PARITY.md](PARITY.md) records;
  - clock-anchored summaries: Java, Kotlin/Native, Kotlin/JVM and Common
    Lisp start 1 to 2 s after Zig and their summary windows end at "now",
    so only the start and end times differ (the end minute in the text
    output). Every other field matched, and a recheck reproduced it.

**Deviations, in order.**
- The Mac ports were rebuilt and reinstalled at 19:53 to 19:54, on battery
  power, overlapping the start of the Mac's leased build-timing run, which
  may inflate its first clean build times. All 16 LaunchAgents restarted
  at 19:54:16.
- Java's Mac daemon then exited 1 with no message: round 1's `vitals-java`
  had left `lock` at mode 0240 and three `jobs/` files at 000 in
  `~/.local/state/vitals-java`, and the new daemon fails on EACCES without
  saying so (a Java port finding). The four files were set to 0600,
  nothing was deleted, and Java started at 19:55:53.
- A round-1 Mac latency sampler, orphaned at 17:30, sampled every 10 s
  until it was stopped at 19:59, during the reinstall and the build runs.
  It was stopped before any round-2 window.
- Round 1's gpu-box full parity run, which a stop at 18:18 had missed, ran
  until it was killed at 20:02. It overlapped the gpu-box reinstall but no
  window and none of the gpu-box timed builds, whose lease queued behind
  other projects' until 20:15.
- gpu-box's development-disk row for TypeScript failed (exit 127; the
  user-level Bun install has no `bunx` link) and was rerun alone at 21:10
  with a `bunx` link; it measured the same 86,632 KB.
- gpu-box's windows held more processes than in round 1 (above), from
  other users' jobs: 3,723 on average in the many-process window, up to
  5,632.
- The Mac switched to battery at 22:17:12, during the fixed-data latency
  run (22:05:31 to 22:22:56). The ports up to TypeScript had finished on
  AC by 22:16:47; Java (mixed), C#, Kotlin/Native, Kotlin/JVM and Common
  Lisp ran on battery, and their rows were discarded. No runtime window
  overlapped the battery period: the Mac's last window ended at 22:04:57
  and every power snapshot at the window edges reads "AC Power".
- Those five were rerun on the Mac after parity. Rerun 1 (01:12 to 01:19)
  had an 8-second battery blip during Kotlin/Native, picked a JVM without
  AOT-cache support for Kotlin/JVM because `JAVA_HOME` was not set, and ran
  at a load of 59 to 258 from someone else's `rustc` builds. Rerun 2
  (01:20 to 01:22, the two Kotlin builds) ran at a load of 42 to 139. Both
  are discarded. Rerun 3 (01:23:15 to 01:29:47, all five, on AC, with
  `JAVA_HOME`) is the one used, at a load of 17.7 (8.6 to 26.9) against
  19.1 (6.6 to 47.7) in the main run. `latency-background-dec11.csv` has
  both Mac rows (`latency` and `latency-rerun`); it does not break the load
  down per port.
- The latency runs shared their hosts with other work: an unrelated
  Python job using about 1.3 cores on the Mac (load 19.1), other users'
  Chromium and Python using about 3.5 cores on gpu-box (load 35.4), and
  Python jobs on nas (load 12.8). Every row is valid: each export matches
  Zig's byte count exactly, each summary is within 2% of Zig's, every
  command exited 0, and every first-frame run reached a full frame.
- The Mac ran on battery during parity from 23:10:41 to 23:15:46 and from
  00:33:46. Parity does not measure time, so it was not rerun.
- gpu-box shut down cleanly at 23:11 on 10 December (the journal ends with
  an orderly stop) and was back at about 23:58. Its first full parity run
  had finished the cli, flags and dump groups and was in dump-hist; it is
  discarded. A second run started from scratch at 00:06.
- Both gpu-box and nas shut down cleanly at 01:24 on 11 December and came
  back at 01:25 on kernel 7.3.6 (from 7.2.15), a system update unrelated
  to this measurement. Every Linux runtime and latency measurement had
  finished by 22:49 on 10 December, on 7.2.15. The second gpu-box parity
  run was killed in dump-hist by this reboot; the third started at 01:27.
- All 16 services were stopped and disabled at 01:30 on 11 December on
  all three hosts (LaunchAgents booted out and disabled, systemd user
  units disabled with `--now`); their binaries, configurations and unit
  files are kept.

**Files.** Runtime: [idle-dec11.csv](shootout/idle-dec11.csv),
[procs-dec11.csv](shootout/procs-dec11.csv),
[tui-dec11.csv](shootout/tui-dec11.csv),
[fleet-dec11.csv](shootout/fleet-dec11.csv),
[fleet-remote-dec11.csv](shootout/fleet-remote-dec11.csv) and their
`*-background-dec11.csv` load and process files. Latency:
[latency-dec11.csv](shootout/latency-dec11.csv),
[latency-background-dec11.csv](shootout/latency-background-dec11.csv).
Builds: [builds-dec11.csv](shootout/builds-dec11.csv),
[build-disk-dec11.csv](shootout/build-disk-dec11.csv),
[binaries-dec11.csv](shootout/binaries-dec11.csv),
[loc-dec11.csv](shootout/loc-dec11.csv),
[toolchains-dec11.csv](shootout/toolchains-dec11.csv). Parity:
[parity-mac-dec11.csv](shootout/parity-mac-dec11.csv),
[parity-gpu-dec11.csv](shootout/parity-gpu-dec11.csv). Raw samples: `shootout/raw/*-dec11/`.
`shootout/CURRENT` is `dec11`, so the site shows these files.

## 10 December: sixteen implementations, leveled

The comparison was widened and re-run on 10 December. Five
implementations were added, written to the same rules and checked with
the same parity harness: **Java, C#, Kotlin** (one codebase built as
Kotlin/Native and Kotlin/JVM) and **Common Lisp** (SBCL). The Rust row
is now a frozen copy of the shootout's Rust implementation
(`testlangs/rust`, `vitals-rs`, from a2ba840), so it can be fixed and
measured like the others; today's `bedside` is not part of the
comparison.

**Leveling.** Before measuring, every implementation was audited hot
path by hot path for methods that made it faster or slower than the
rest, and brought to the same method, output byte-identical before and
after:

- **same work:** shortcuts only some ports took were removed. Python's
  frame and colour caches went (its TUI frame went from 1.5 to 6 ms),
  so the Python fixes in the table below that added caches no longer
  apply. Go's skipped hours and Java's plain `fsync` on macOS went too;
- **same techniques:** numbers formatted straight into a 64 KiB output
  buffer with an integer fast path, `/proc` read with one `pread` per
  file and per-process descriptors kept open, in-place parsing,
  geometric buffer growth, `F_FULLFSYNC` on macOS;
- **same build care:** LTO for C, C++, Objective-C, Nim and Rust;
  NativeAOT for C#; the JVM ports run the daemon and TUI on C1 and
  one-shot commands with full tiering;
- runtime checks stay on everywhere;
- one known difference is kept: CRC-32 comes from the standard library
  where there is one (Go, Odin, Java, Kotlin/JVM, Python, Bun), and the
  others use a hand-written slicing-by-8.

**Measurement.** All sixteen were installed as services on the three
hosts (the same `Nice=5` and no other scheduling weights) and measured
with the scripts in [tools/shootout/](https://github.com/theontho/bedside-testlangs/tree/main/tools/shootout), as on
7 December. Latency now runs against fixed data: the ht-day2 archive
imported into a scratch data directory for every implementation, so
each one does the same work. The numbers are in the `*-dec10.csv` files
in [shootout/](shootout/), the raw samples in `shootout/raw/*-dec10/`,
and the charts on the project site's shootout pages.

**Not yet redone.** Build time and disk were measured on the Mac only
(gpu-box was skipped), and the parity re-run was still in progress
when these numbers were published. The daemons sampled every 2 s on the
Mac and every 1 s on Linux, as before; a run with the same interval
everywhere is planned. The sections above remain the 7 December round.
(All three were done in round 2: see
[11 December](#11-december-same-interval-everywhere-round-2). The parity
re-run of round 1 never finished. Round 2 also shows that the Mac's
one-day export in this round, 4.74 MB, is half its size at 1 s: of the
difference from Linux's 13.4 to 16.4 MB, a factor of two was the sampling
interval and the rest the different set of series each host collects.)

## Known gaps and their fixes (added 10 December)

Several ports looked worse in the tables above for reasons that had
nothing to do with their language: a slow algorithm, a missing fast path,
a buffer that grew linearly. C's and Objective-C's export was the first
case found ([section 3](#why-c-and-objective-c-export-slowly-profiled-7-december)).
On 10 December every remaining unexplained gap was profiled in the same
way: find the cause, apply the ordinary fix, check that the output is
byte-identical, and measure before and after. Where the cause turned out
to be the language's runtime, it is recorded and left alone.

**How these were measured.** Each port was built from
`testlangs/<port>` and run against its own scratch daemon with a scratch
data directory. Nothing was installed. Every run was interleaved:
before, after, then C++ as the reference in the same rounds, with the
median of 7 to 10 runs. Export, summary and import used the same
host-telemetry archive as section 3 (one day of gpu-box data, 77,157
rows), imported into each daemon's data directory, and a fixed time range
(`--since`/`--until`). Every port therefore exported the same rows, which
removes the different-history caveat of section 3. CPU windows were 5 to
10 minutes with all variants side by side. The machines were heavily
loaded, more so than on 7 December: load averages of 6 to 36 on gpu-box
and 7 to 117 on the Mac (the Mac also slept for an hour on battery during
some runs; those windows were discarded and rerun). Compare within a
table, not with the 7 December tables. Profiles came from `sample` and
xctrace on the Mac, and from pprof, Bun's profiler and cProfile. `perf` is
not permitted on gpu-box, so the Linux evidence there is timings, page
faults and syscall counts.

For every change:
- export CSV, import data directories and TUI frames are byte-identical
  before and after (`cmp`, `diff -r`, `--dump-ansi`);
- each port's unit tests pass on the Mac and gpu-box;
- runtime checks stay on: Zig stays ReleaseSafe, Nim keeps its checks,
  Swift keeps exclusivity checking.

### What was wrong, port by port

| port | gap in the tables above | cause | fix |
|---|---|---|---|
| Zig | export 12-14 MB/s, Rust 19-23 | in the client: ReleaseSafe fills every `undefined` buffer with 0xaa, and `Out.print` formatted each cell into a fresh 4 KB stack buffer (36% of client samples in `memset`); every column's answer was also kept in one arena until exit (529 MB peak on gpu-box) | format straight into the output buffer; one arena per column, reset after use (2 files, about 30 lines) |
| Zig | summary 1.3-1.5x Rust/C++ | **not a gap.** On identical data Zig's summary is as fast as C++'s. In the shootout Zig's daemon held 1.4 to 1.5 times more history, which matches the ratio; unlike export, summary had no MB/s column to correct for it | none |
| Nim | export 8.5-9 MB/s, slowest compiled summary | query answers were copied and decoded one byte at a time on both sides. In Nim 2.4 a string slice copies byte by byte with a check per byte (24% of client time); `addU32` appended one byte at a time (34% of the daemon's query time); float formatting was only 15% | `copyMem` for payloads and bucket blocks; set the length once in `addU32`/`addU64`; an integer fast path in `zfmt`, writing straight into the row |
| Nim | import 115-137k rows/s | `split(',')` made a string for every field; Simple-8b paid a bounds check per value | an in-place field iterator; Simple-8b over `toOpenArray` ranges (checks stay on) |
| Odin | import 54-59k rows/s on Linux | `read_file` grew its buffer by a fixed 64 KiB inside an arena that never frees, so the 14 MB CSV took about 220 copies and 1.6 GB of memory (425,000 page faults against C++'s 21,000). Linux's 4 KB pages make it four times worse than the Mac's 16 KB | grow the buffer geometrically, without zeroing |
| Odin | export 11-15.7 MB/s; 7d slow on the Mac | `out_printf` plus a string builder per cell; no integer fast path; the client's receive buffer had the same linear growth and zeroed its spare space on every read (57% of the client in the 7d export) | integer fast path; cells written straight into the output buffer; geometric receive buffer |
| Swift | import 2-3x the others | CSV parsed as arrays of `Substring` per line and per field (57%); the encoder's scratch arrays lived in a class, so every `append` paid exclusivity and uniqueness checks (23%) | byte-index parsing over a buffer pointer; arrays moved out of the class for the hot loops; Simple-8b words stored whole |
| Swift | export 6-8 MB/s | `zf` went from `Double.description` to a digit array to a `String` built one `Character` at a time, for every cell; the daemon's `crc32` ran generically over `ArraySlice` (35% of its time) | `zfAppend` writes digits into the output buffer, with an integer fast path; `crc32` over contiguous storage; bulk bucket encoding and decoding |
| Swift | TUI about 1.85x C++ | exclusivity checks per cell in `paintTheme`, `Screen.text` and `flush` (23%); `zf` (17%); a `Dictionary` lookup and an `Array(utf8)` allocation in the sensor-sort comparator | one grid access per call; non-allocating sort keys; `cut()` stops after n scalars |
| C, Objective-C | TUI about 2x Zig/C++ | mostly the trial-loop float formatting, already removed by the Ryu change (smallfix5). The rest, on the Mac only, was the sensors-box `qsort` comparator recomputing each entry's group rank (12 `strlen`/`memcmp` scans) on every comparison | compute the rank once per frame (about 10 lines each) |
| C | daemon with a client 0.64%, the highest of the C family | the trial-loop formatting of every sensor value sent, also removed by Ryu; the profile is now the same as C++'s | none needed |
| Go | idle daemon +20-55% CPU on Linux | on Linux every `os.Open` offers the file to the network poller: O_NONBLOCK on, a failing `epoll_ctl`, O_NONBLOCK off. That is 4 to 5 extra syscalls for every /proc, /sys and cgroup file (73,000 syscalls in 120 s against C++'s 38,800). An idle-client sweep timer also ran with no clients | open with `syscall.Open` plus `os.NewFile`; the sweep timer runs only while a client is connected |
| Go | daemon with a client +40-80% on Linux | `procs.ParseStat` ran `strings.FieldsFunc` over a copy of every process's stat file on every scan: 80% of allocated bytes and one GC per scan | parse in place, without copies |
| TypeScript | export 3.7-4.2 MB/s, summary 3-4x | in the daemon: CRC-32 as a JavaScript table loop on every chunk for every series (`Bun.hash.crc32` is 80 times faster); answers written one `DataView.setInt32` at a time; Bun's `node:net` is slow with large writes the socket cannot take at once | `Bun.hash.crc32`; bulk typed-array copies; output handed to the socket 64 KB at a time |
| TypeScript | import 32-53k rows/s | one BigInt operation per digit for every CSV field; Simple-8b packing in floating-point division and modulo | a number fast path for up to 15 digits; 32-bit shifts where a word's width allows |
| Python | TUI about 1%, fleet 1.9-2.5% | the frame was already diffed. The cost was setting 7,680 cells one Python call at a time, mostly in the braille graphs (72% of a fleet frame) | cached graph and meter columns written with slice assignment; whole-grid theme painting |
| Python | import 4-9k rows/s, export 1-2.2 MB/s | Simple-8b's selector chosen value by value, with all three modes packed in full; result frames built per bucket; `Decimal` in `zfmt` | plan the word, then pack only the shortest mode; column-at-a-time result frames with `array`; `accumulate` for delta decoding; `repr`/`%d` in `zfmt` |

### Before and after

The C++ column was measured in the same rounds as the port's own before
and after, so compare it with that row's figures only. Times are medians
in ms, CPU is % of one core.

**Export, summary and import, gpu-box**
- Export: the fixed range, 16.4 MB of CSV, wall time (MB/s).
- Import: the archive into a fresh data directory, wall time (rows/s).

| port | export before | export after | export C++ | summary before → after (C++) | import before | import after | import C++ |
|---|---|---|---|---|---|---|---|
| Zig | 1400 (11.7) | 1100 (14.9) | 1300 (12.6) | 480 → 480 (520) | | | |
| Nim | 2013 | 779 (21.1) | 1044 | 800 → 501 (539) | 639 (121k) | 495 (156k) | 448 (172k) |
| Odin | 995 (16.5) | 596 (27.5) | 825 (19.9) | | 1345 (57k) | 494 (156k) | 431 (179k) |
| Swift | 3605 (4.6) | 1305 (12.6) | 1596 (10.3) | | 1487 | 648 | 589 |
| TypeScript | 4544 | 1375 | 1008 | 1807 → 444 (446) | 2242 | 1122 | 382 |
| Python | 9560 | 6560 | 853 | | 14080 | 8840 | 435 |

On the Mac the direction was the same in every case. Some examples, as
client CPU or wall time against C++ in the same runs:
- Nim export: 778 → 412 ms (C++ 438).
- Odin export client CPU: 265 → 64 ms (C++ 130).
- Swift import CPU: 763 → 300 ms (C++ 298).
- Zig export client CPU: 340 → 200 ms (C++ 200).
- TypeScript export: 3429 → 1215 ms (C++ 911).

**CPU windows, % of one core** (each against its own daemon, all side by
side; 160x48 TUIs)

| port | what | host | before | after | C++ |
|---|---|---|---|---|---|
| C | TUI | Mac | 0.086 before Ryu, 0.056 with Ryu | 0.040 | 0.042 |
| Objective-C | TUI | Mac | 0.090 before Ryu, 0.061 with Ryu | 0.044 | 0.042 |
| C | TUI | gpu-box | 0.127 before Ryu | 0.077 | 0.092 |
| Objective-C | TUI | gpu-box | 0.152 before Ryu | 0.093 | 0.092 |
| Swift | TUI | Mac | 0.083 | 0.060 | 0.045 |
| Swift | TUI | gpu-box | 0.117 | 0.100 | 0.092 |
| Python | TUI | Mac | 0.581 | 0.375 | 0.050 |
| Python | fleet TUI | Mac | 1.433 | 0.683 | 0.083 |
| Go | idle daemon | gpu-box | 0.193 | 0.163 | 0.137 |
| Go | daemon with its TUI | gpu-box | 0.596 | 0.495 | 0.417 |

### What is left, and why it stays

- **Go.** The daemon is still about 20% above C++ on Linux (+0.03
  points idle, +0.08 with a client), and its TUI is 0.11 against 0.08.
  This is the runtime, not the code:
  - sysmon's `nanosleep` polling and scheduler wake-ups give 16 to 40
    context switches a second against C++'s 7;
  - the goroutine connection reader makes three times as many read
    syscalls (read, EAGAIN, `epoll_wait`, read for each frame);
  - the runtime's heap, stacks and metadata take 7.5 to 11 MB of
    anonymous memory, against 3.8 MB for C++.

  `GOMAXPROCS=1` changed nothing measurable.
- **Objective-C memory on Linux** is GNUstep. An empty Foundation program
  is 14.4 MB resident on gpu-box, of which about 12.7 MB is the runtime:
  libgnustep-base and the 33 libraries it pulls in (curl, TLS, ICU and the
  rest). That accounts for nearly all of the daemon's 15 MB over C.
- **TypeScript.** The idle daemon and the TUI are mostly the Bun runtime:
  - JSC's background threads, and a JIT worker that keeps compiling for
    minutes (0.21% of a core in the TUI);
  - a memory baseline of about 65 MB;
  - JavaScript itself is a small share of the idle daemon.

  Of the standard settings:
  - the launcher's existing single GC marker thread is the best;
  - without it the idle daemon costs 0.46% on the Mac and 1.24% on
    gpu-box, against 0.24% and 0.41% with it;
  - `--smol` cuts the TUI from 113 to 75 MB for 0.12 points more CPU, and
    does not help the daemon;
  - the launcher is unchanged.
- **Python.** It is still 7 to 20 times C++ on the TUI, export and import.
  What remains is per-cell and per-value interpreter work spread thinly
  over everything. The next large saving would be to write each
  import's rollup chunks once instead of once per imported hour. That is
  the algorithm every port shares, so Python would then be doing less
  work than the others, and it was not done.
- **Swift's TUI** is still about 1.3x C++, spread over per-cell `Screen.put`
  exclusivity checks, `String` use in the boxes and ARC. Removing it would
  be a redesign of the screen storage, not a fix.
- **Odin's build.** There is still no incremental build. Every build sends
  the whole program through LLVM as one unit on one thread:

  | flag | build | program |
  |---|---|---|
  | `-o:speed` (current) | 24 s Mac, 44 s gpu-box | |
  | `-use-separate-modules` | 2.9 s Mac | 2.7 to 3.5 times slower (no inlining across packages) |
  | `-o:size` | half the time | twice as slow |
  | `-lto:thin` | halves the Mac build | no runtime cost |

  `-lto:thin` needs `ld.lld`, which gpu-box lacks, so `build.sh` is
  unchanged.
- **Nim** gains about 10% more on export with `-d:lto`, within noise on
  wall time, so `build.sh` is unchanged. `--mm:arc` against `orc` makes
  no difference.

### The summary, revised

The rows of the [Summary](#summary) table that change. The others stand.

| axis | best | middle | worst |
|---|---|---|---|
| export / summary (§3) | Odin, Nim, Rust, C, C++, Zig, Swift, Objective-C (within about 1.3x of C++ on the same data; Odin and Nim now ahead of it on gpu-box) | TypeScript (about 1.4x C++ on export, level on summary) | Python (7-8x) |
| import (§3) | C, C++, Objective-C, Zig, Rust, Odin, Nim, Swift (within about 1.15x of C++ on gpu-box) | Go | TypeScript (about 3x), Python (about 20x) |
| TUI cost (§2) | Zig, C++, Odin, Rust, C, Objective-C | Nim, Go, Swift (1.1-1.4x C++) | TypeScript (runtime-bound), Python (about 7x C++ after the fix; fleet about 8x) |
| daemon cost (§1, §2) | all compiled ports except Go | Go (about 20% above on Linux after the fix, down from 40-80%) | Python, TypeScript |

**What this does to the conclusion.**
- Speed no longer separates the compiled ports on any axis: once the
  ordinary mistakes are fixed, every one of them exports, summarises and
  imports within about 1.3 times C++.
- C's "slow export" no longer counts against it in the
  [full order](#full-order-added-after-the-shootout); it was fixed on
  7 December.
- The decision for Rust rested on safety, parity, tooling and
  stability, not on these gaps, so it stands.
- The gaps also say something about the languages:
  - the ones that hurt most were in code that is idiomatic and convenient
    in the language: Nim's string slices, Swift's `Substring` and class
    arrays, Go's `os.Open`, Bun's `node:net`;
  - in Zig and Odin they came from allocator and safety defaults: Zig's
    ReleaseSafe 0xaa fill, Odin's arena without frees;
  - in every case a profile found the cause within minutes.

## Caveats

- **Zig bugs found depends on order and audit effort, not only on the
  language.** Rust was the first port, written while Zig was still
  changing, and had by far the most audit work (about 350 audit tool calls
  against 1 to 8 for most ports, `effort.csv`); later ports were compared
  with a Zig that already had those bugs fixed. The counts in section 5
  should not be read as a measure of how strict each language is.

- The machines are shared and were not idle: build times carry the load of
  other jobs (recorded in the agent-coord history), so differences under
  about 20% between ports in the build table are not meaningful.
- **Sections 1 to 3 were measured under load** (load averages of 4 to 11
  on the hosts, with peaks above 20), with no machine reserved. CPU
  percentages are process CPU time, which load barely affects. Latencies
  are wall-clock times, which load does affect, so differences under about
  25% between ports there are not meaningful. The tables compare ports
  measured together, not against numbers from other days.
- The additions of 7 December after the main runs (Go and TypeScript
  builds on gpu-box, Linux build disk, the export profile, the gpu-box
  fleet window, the Mac fleet re-run and the remote-daemon windows) were
  measured under load as well, with the load given in each section. The
  fleet and remote-daemon windows used the binaries installed after the
  fixes4 and zig-sync-frame branches, so compare them with each other, not
  with the first Mac fleet window. On gpu-box the owner's TUI wall stayed
  open during the fleet window. It is a client of the gpu-box daemons, so
  that window's daemon column includes it, but its TUI columns do not.
- The idle windows are 15 minutes, not 30, and the TUI windows are 10
  minutes. The spread between sub-windows is shown and is small for every
  port except TypeScript (its garbage collector runs in bursts).
- Each port's CLI reads its own daemon's history, which goes back a
  different length of time for each port (Zig's is the longest). The export
  and summary times therefore cover different amounts of data; the export
  MB/s column corrects for that.
- The runtime windows and latency runs took no lease on any host. They
  only sample, or run one short command at a time. nas could not have been
  reserved anyway, because a permanent service lease holds part of it.
- The Go and TypeScript binaries installed on Linux are cross-compiled on
  the Mac. Their gpu-box build times come from toolchains installed there
  afterwards for the measurement (user-level, `~/.local/opt/go` and
  `~/.bun`), on 7 December after the main runs.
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
agent-coord run --cores 4 --mem 4G --label vitals-shootout-build -- sh -c \
  'tools/shootout/build-disk.sh "$PWD" disk.csv && tools/shootout/dev-disk.sh "$PWD" dev.csv &&
   tools/shootout/split-cache.sh "$PWD" > split.csv'      # build disk
agent-coord run --cores 4 --mem 4G --label vitals-shootout-parity -- \
  testlangs/parity/run.sh vitals-zig vitals-rs vitals-c vitals-cpp vitals-odin \
  vitals-go vitals-nim vitals-swift vitals-objc vitals-py vitals-ts \
  vitals-java vitals-cs vitals-kt vitals-ktjvm vitals-lisp
python3 tools/shootout/parity-csv.py mac /path/to/out/results.json parity.csv

# runtime windows (each host; START = a shared epoch so the hosts line up)
tools/shootout/idle-window.sh OUT idle 900 START          # idle daemons
CHILDREN=1700 tools/shootout/idle-window.sh OUT procs 900  # + idle processes
tools/shootout/tui-window.sh OUT tui 600 START             # 11 TUIs, 160x48
tools/shootout/tui-window.sh OUT fleet 300 -- --fleet      # fleet view
tools/shootout/idle-window.sh OUT base 300 START          # remote hosts: no client,
tools/shootout/idle-window.sh OUT remote-g 300 START2     # then while another host's
                                                          # fleet window runs
python3 tools/shootout/summarize.py --header --windows 3 --host mac \
  --window-label idle OUT/idle > idle.csv
python3 tools/shootout/table.py idle.csv daemon            # Markdown table

# latency (needs pyte for the first-frame check: pip install pyte)
PYTHON=venv/bin/python tools/shootout/latency.sh OUT lat ARCHIVE_DIR 5
python3 tools/shootout/lat-table.py lat.csv mac=OUT/lat-latency.jsonl
```

`ARCHIVE_DIR` is a copy of a host-telemetry archive (`raw/`, `1m/`, `15m/`);
the import always goes into a new scratch data directory.

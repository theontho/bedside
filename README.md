# <img src="docs/bedside.svg" width="48" height="48" alt="" align="top"> bedside

![bedside in ten pane sizes at once: btop style, classic style (since removed) and fleet views, from a full window down to a phone-width column, a narrow sidebar and a bottom strip](docs/screenshot.png)

A small native system monitor for Linux, macOS and Windows, written in Rust.
Its only dependency is `libc`. It has three parts:

- **`bedside daemon`** samples the machine every second (every 2 s on macOS)
  and stores samples in a compact columnar time-series store. It keeps raw
  data for 30 days, 1-minute rollups for 2 years and 15-minute rollups for 10
  years, and serves a read-only API.
- **`bedside`** is a terminal UI. It reads from the local daemon or a remote
  one, and falls back to sampling by itself. It has a btop-style view, a
  fleet view, process and sensors boxes, history zoom
  (live/1h/1d/1w/1mo) with scrollback, a per-job view, and a power and cost
  line.
- **`bedside show | tail | summary | jobs | agents | export | status | fsck`**
  report on the stored data; `bedside service enable` runs the daemon as a
  user service.

It also tracks [agent-coord](https://github.com/theontho/skill-dump) jobs
and compares what each job reserved with what it used. On Linux it reads
each job's cgroup: CPU, memory, IO, pressure, GPU memory and utilization
(NVIDIA through NVML; AMD, Intel and other DRM drivers through the
processes' DRM fdinfo), and apportioned energy. On macOS, which has no
cgroups, it walks each lease's process tree: CPU, memory (phys_footprint),
disk IO, measured energy and Apple GPU busy time; pressure and VRAM are not
available there ("n/a"), and the disk IO and energy of
children that exit between 2 s samples are undercounted (details in [docs/FORMAT.md](docs/FORMAT.md#job-files-jobs)).
agent-coord is optional: without it (no `state.json` in `agent_coord_dir`)
everything else works, the jobs view says "agent-coord not found on this
host" and `bedside jobs` lists nothing. `jobs = false` in the config turns job
tracking off; the jobs view and `bedside jobs` then say so.

It also follows the coding agents on the host: Claude Code, Codex, Pi
(and oh-my-pi), GitHub Copilot CLI, Antigravity (`agy`), Grok Build and OpenCode. From the session
logs each agent already writes (nothing needs a provider login or a web
request) it records tokens per minute (input, output, cache read and write,
reasoning) and an estimated cost as series (`tok.*`), active sessions
(`ses.*`) and Codex's plan-limit use (`lim.*`), and keeps a per-day table by
agent, model and repository. The `a` view and `bedside agents --live` list the
running sessions with their repository, model, state, CPU, memory and tokens.
Logs are read incrementally (only appended bytes, newest first, at most
`read_kib` per 5 s pass), and only the logs the system reports as changed
(inotify on Linux, FSEvents and kqueue on macOS; polling on Windows and network
filesystems) are looked at, so idle cost stays near zero. Credential files next
to the logs are never opened. OpenCode keeps its sessions in SQLite
(`~/.local/share/opencode/opencode.db`): bedside reads it read-only with the
`sqlite3` shell (part of macOS, and packaged on every Linux distribution; no
library is linked in), in the background and only when the database changed,
selecting token counts, cost, model, session directory and title, never
message text. Without `sqlite3` OpenCode is simply not tracked.
`agents = false` turns this off.

Rust is the chosen implementation and the only one still developed. It was
picked after an eleven-language shootout ([docs/SHOOTOUT.md](docs/SHOOTOUT.md));
the other ten, including Zig, the former reference, are kept as a frozen
comparison set in [testlangs/](https://github.com/theontho/bedside-testlangs/blob/main/testlangs/README.md).

```
gpu-box                                                ↯411W                                               16:26:17
─ Ryzen 5 5600X 6-Core ─────────────────────────────── │ ─ RTX 3090 ────────────────────────────────────────────
CPU  █████████████████████████░░░░░░░  80%        75°C │ GPU  ████████████████████████████████ 100%        70°C
     ...                                               │ VRAM ███████████░░░░░░░░░░░░░░░░░░░░  31%  7.5G/24.0G
RAM  ██████████████░░░░░░░░░░░░░░░░░░  40% 25.1G/62.7G │ ─ Power ───────────────────────────────────────────
SWAP ███░░░░░░░░░░░░░░░░░░░░░░░░░░░░░   8%   9.9G/125G │ ↯ 411W total · CPU+GPU
─ Network ──────────────────────────────────────────── │ CPU  ██████░░░░░░░░░░░░░░░░░░░░░░░░  76W  18% of total
▼ 14.0K/s                  ▲ 11.0K/s                   │ GPU  █████████████████████████████░ 335W       of 350W
peak 2.1M/s  ·  tailscale ▼0B/s ▲0B/s                  │ $0.269/h · $6.46/day at ≈489W wall est.
q quits · live · +/- zoom · ←→ scroll · j jobs · tab host · 1s
```

## What it measures

**Linux** (every second; sensors and slow NVML fields every 10 s; processes
every 30 s):
- CPU: total, per core, the busiest core and how many cores are at or
  above 80 % (`cpu.max`, `cpu.nbusy`: single-thread saturation the average
  hides), and the user/system/iowait/nice split; 1/5/15-minute load; mean
  frequency and per-core temperatures (Intel coretemp) every 5 s; PSI
  pressure from the exact `total` counters, as % of time (`psi.*`) and as
  stalled ms per second (`stall.*`).
- Memory split like macOS: app, wired (unreclaimable kernel memory:
  SUnreclaim, kernel stacks, page tables, per-CPU), compressed (zram), cache
  and free; swap and zram; ZFS ARC.
- Devices: disk I/O (read/write rate, busy %), space per filesystem
  (`fs.<label>.used/size`, one entry per device, ZFS pool or APFS container,
  with the disks underneath it), and network rates and totals since boot. Tailscale is reported separately; virtual
  interfaces are skipped.
- Temperatures.
- NVIDIA GPUs through NVML, loaded with dlopen: utilization, memory, power,
  clocks, throttle reasons, fan, P-state, NVENC/NVDEC utilization,
  per-process VRAM and SM use.
- AMD GPUs and APUs from `gpu_metrics`, including the APU CPU/SoC/GFX power
  split.
- CPU package power from RAPL, via the `bedside-rapl` helper.
- Process count and coding-agent process counts.
- Every hwmon sensor (temperatures, fans, voltages, currents, power) for the
  sensors box; chassis fans (`fan.N`), the hottest motherboard sensor
  (`t.board`) and battery power (`batt.w`) are also stored.

**macOS** (every 2 s, no sudo):
- CPU per core with efficiency/performance cluster averages, the busiest
  core and the cores at or above 80 %; 1/5/15-minute load.
- Memory as Activity Monitor computes it, split into app, wired, compressed,
  cached files and free, and swap; the memory-pressure percentage
  (`mem.press.pct`, 0–100 as Activity Monitor shows) and jetsam band
  (`mem.press`: 1 normal, 2 warn, 4 critical), decompressions per second and
  what the compressor holds uncompressed.
- Wi-Fi, Ethernet and Tailscale traffic, separately, with totals since boot.
- Every physical disk, including external drives attached later (looked
  for every 60 s); disk images are skipped.
- From IOReport: CPU, GPU, ANE and DRAM power, and GPU utilization.
- GPU unified memory in use and allocated (`AGXAccelerator` PerformanceStatistics).
- From the SMC (no sudo): whole-system power (`PSTR`, every sample) and
  built-in display power (`PDBR`/`PBwo`).
- Whole-machine power from the battery controller when the SMC is unavailable.
- Temperatures (IOHID sensors), thermal pressure, battery and AC state.
- Fans (`fan.N`), battery power (`batt.w`, + charging / − discharging) and
  on laptops the power drawn from the adapter (`p.in`);
  for the sensors box every SMC temperature, power, voltage and current key
  and the battery's health, cycles, charge rate, time remaining and adapter
  watts.

**Windows** (every second, no administrator rights; Windows 10 or Windows
Server 2016 and newer, which is what Rust supports):
- CPU per logical processor, with the busiest core and the cores at or
  above 80 %, the user/system split and the mean clock.
- A 1/5/15-minute load average. Windows keeps none, so bedside computes the
  Unix one: runnable threads counted every 5 s, damped the same way.
- Memory: app, kernel (non-paged pool), cache (the standby list and the
  system cache), free and available, as Task Manager counts them; page
  files as swap.
- Disk I/O per physical disk (read/write rate, busy %), space per fixed
  drive, and network rates and totals for Ethernet, Wi-Fi and Tailscale.
- Battery and AC state, and process and coding-agent process counts.
- No temperatures, fans or power: Windows exposes them only to a kernel
  driver or to WMI with administrator rights.

**Processes** (all three, on request only): the process box asks the daemon for
the top processes by CPU, memory, disk I/O, network (macOS) or energy; the
daemon reads them only while some client is asking (10 s after the last
request) and stores nothing. What each system can measure without root:

| sort key | Linux | macOS | Windows |
|----------|-------|-------|---------|
| CPU % | every process (`/proc/<pid>/stat`) | own user's processes (`proc_pid_rusage`); others are counted as not readable | every process (one system process list) |
| memory | every process (resident, `statm`) | own user's (physical footprint) | every process (private working set) |
| disk read/write | own user's (`/proc/<pid>/io` needs ptrace access) | own user's (`ri_diskio_*`) | every process (I/O transfer counts) |
| network | n/a: Linux has no per-process byte counters without eBPF/root | every process, from one `nettop -L 1` run every 5 s, only while sorted by net | n/a |
| energy | estimate: CPU-time share × CPU package power (RAPL or APU), shown as `W est` | measured by the kernel (`ri_energy_nj`) for own user's processes | n/a |

On Windows the process menu (`X`) offers what Windows can do to another
process: end it, suspend it or resume it; `K` ends it. `+` and `-` move it
one priority class down or up, from low to high (never realtime), and the
detail card shows the class and the handle count.

The CLI and the TUI reach the local daemon through a Unix socket, or on
Windows through a named pipe, `\\.\pipe\bedside-<your SID>`, that only your
account (and SYSTEM) can open and that refuses other machines; a client
checks the pipe belongs to you before it sends anything.

Nothing spawns a process per sample. Optionally, a Shelly or Tasmota smart
plug gives power measured at the wall.

## Install

### Package managers

```sh
brew install theontho/tap/bedside           # macOS and Linux (Homebrew)
cargo install bedside                       # any platform, builds from source
scoop bucket add theontho https://github.com/theontho/scoop-bucket
scoop install bedside                       # Windows (Scoop)
```

On Linux, signed apt, dnf and pacman repositories (x86_64 and arm64,
glibc 2.35 or newer) keep bedside up to date with the rest of the system.
They install `/usr/bin/bedside` and a systemd user unit; run the daemon
with `systemctl --user enable --now bedside`.

Debian and Ubuntu:

```sh
sudo install -d /etc/apt/keyrings
curl -fsSL https://theontho.github.io/bedside/bedside.asc | sudo tee /etc/apt/keyrings/bedside.asc > /dev/null
echo "deb [signed-by=/etc/apt/keyrings/bedside.asc] https://theontho.github.io/bedside/apt ./" | sudo tee /etc/apt/sources.list.d/bedside.list
sudo apt update && sudo apt install bedside
```

Fedora:

```sh
sudo curl -fsSL https://theontho.github.io/bedside/rpm/bedside.repo -o /etc/yum.repos.d/bedside.repo
sudo dnf install bedside
```

Arch Linux:

```sh
curl -fsSL https://theontho.github.io/bedside/bedside.asc | sudo pacman-key --add -
sudo pacman-key --lsign-key 3037DB8B9FD873CBDDA20A5685BF277C716E851C
printf '\n[bedside]\nServer = https://theontho.github.io/bedside/arch/$arch\n' | sudo tee -a /etc/pacman.conf
sudo pacman -Sy bedside-bin
```

Each release also has the `.deb` and `.rpm` files for installing by hand.

With Homebrew, `brew services start bedside` runs the daemon; elsewhere
`bedside service enable` installs and starts it as a user service.

### Download a release

[Releases](https://github.com/theontho/bedside/releases) have a prebuilt
`bedside` for macOS (Apple silicon and Intel) and Linux (x86_64 and arm64,
glibc 2.35 or newer), as `bedside-<version>-<target>.tar.gz`, with a
`SHA256SUMS` file. For example, on an Apple silicon Mac:

```sh
v=0.3.0 t=aarch64-apple-darwin
curl -LO https://github.com/theontho/bedside/releases/download/v$v/bedside-$v-$t.tar.gz
curl -LO https://github.com/theontho/bedside/releases/download/v$v/SHA256SUMS
shasum -a 256 --ignore-missing -c SHA256SUMS     # Linux: sha256sum --ignore-missing -c SHA256SUMS
tar -xzf bedside-$v-$t.tar.gz && cd bedside-$v-$t
install -m 0755 bedside ~/.local/bin/bedside
```

Linux targets are `x86_64-unknown-linux-gnu` and `aarch64-unknown-linux-gnu`;
the Intel Mac target is `x86_64-apple-darwin`. Windows archives are `.zip`
files, `bedside-$v-x86_64-pc-windows-msvc.zip` and
`bedside-$v-aarch64-pc-windows-msvc.zip` (ARM), holding `bedside.exe`; INSTALL.md
has the PowerShell steps. Each target also has a daemon-only build,
`bedside-lite-$v-<target>`, less than half the size, for headless machines
watched from elsewhere ([INSTALL.md](INSTALL.md#the-daemon-only-build-bedside-lite)).
Each archive also holds
INSTALL.md and `contrib/` with the service files; install one as described in
[Running the daemon as a user service](#running-the-daemon-as-a-user-service).

### Build from source

Requires Rust 1.88 or newer. Development uses 1.96.1.

```sh
./install.sh                     # cargo build --release, then ~/.local/bin/bedside
./install.sh --service           # also install and start the daemon as a user service
cargo test                       # unit tests
```

`install.sh [PREFIX]` installs into another prefix. By hand:
`cargo build --release` and `install -m 0755 target/release/bedside ~/.local/bin/`.

On Windows, `cargo build --release` gives `target\release\bedside.exe`; copy
it to a folder on your `PATH`. From Linux it cross-compiles with
`rustup target add x86_64-pc-windows-gnu` and MinGW-w64
(`cargo build --release --target x86_64-pc-windows-gnu`). Run the TUI in
Windows Terminal or any console with VT support (Windows 10 or newer).

Every part is built by default. Cargo features leave out agent tracking
(`agents`), job tracking (`jobs`), the TUI (`tui`), the TCP API and remote
hosts (`net`) or the on-disk store (`storage`), for example
`cargo build --release --no-default-features --features tui,net` for a
remote viewer. [docs/FEATURES.md](docs/FEATURES.md) lists what each one
covers and what a daemon without storage keeps.

Dependencies:

- `libc`, for system calls.
- `hmac` and `sha2`, for the TCP API's token authentication (the `net`
  feature).

Everything else is written by hand, including CRC32, JSON, the terminal UI, the plug's HTTP client
and the macOS framework bindings. [docs/DEV-NOTES.md](docs/DEV-NOTES.md)
explains why.

### CPU power on Linux (optional)

Since 2020 the RAPL energy counters are readable by root only. `bedside-rapl`
is a tiny helper: it opens the counters, drops every capability, sets
`no_new_privs` and then only answers "read the counter" requests over a pipe
(protocol in [docs/PROTOCOL.md](docs/PROTOCOL.md#bedside-rapl-helper-protocol)).
It is part of bedside: `install.sh`, the release archives and the Linux
packages install it next to `bedside`, which looks for it there and in
`/usr/local/bin`. Give it its capability once (again after each update,
since a capability belongs to the file):

```sh
sudo setcap cap_dac_read_search=ep "$(dirname "$(command -v bedside)")/bedside-rapl"
```

It is not granted by default: the counters were made root-only because
other users can learn about the machine's work from its power use, and the
capability lets any user who can run the helper read them.

The daemon looks for the helper next to its own binary, then in
`/usr/local/bin`. Without the helper, power figures cover the GPUs only.
While the helper is missing or lacks its capability, the daemon stats those
files once a minute and starts using the helper within about a minute of
`setcap` or an install, without a restart. A helper that dies is restarted
within a minute, waiting up to twice as long each time it dies again soon
after (at most an hour).

### Raspberry Pi

On a Pi, bedside reads the SoC temperature, the CPU clock, the V3D GPU's
utilization (kernel 6.8 or later) and the firmware's under-voltage alarm
(`pi.uv`, also in the sensors panel). It names the CPU by its core
(`Cortex-A72`) and reports the board model as `board`. Two things need
changes on the Pi itself:

- **Memory and I/O stall (PSI):** Raspberry Pi OS kernels build PSI but
  turn it off. Add `psi=1` to `/boot/firmware/cmdline.txt` and reboot to
  get `psi.*` and the memory-stall graph.
- **Power:** the Pi 4 has no power sensor, so there are no watts and no
  energy totals. A smart plug (`[plug]`) gives wall power.

### All-UID processes and Wi-Fi PHY on macOS (optional)

Without root, macOS restricts `proc_pid_rusage` and `KERN_PROCARGS2` to the
daemon user's own processes (hiding system daemons like `WindowServer` and
`kernel_task`), and `/usr/bin/wdutil info` requires root for Wi-Fi PHY
metrics (`wifi.rssi`, `wifi.noise`, `wifi.rate`). The same limit hides other
users' sockets from `bedside ports`; through the helper it lists them all
(a helper older than that request is skipped, so update and restart it
with the daemon).

`bedside macos-helper` is an optional, narrow, read-only LaunchDaemon
listening on `/var/run/bedside-helper.sock` (mode `0660`, verified via
`getpeereid`). Print the LaunchDaemon plist and install commands with:

```sh
bedside service helper-plist
```

When the helper is not installed or stopped, `bedside daemon` silently falls
back to its unprivileged macOS collectors.

### Running the daemon as a user service

Running the daemon is opt-in per machine:

```sh
bedside service enable     # install the unit or LaunchAgent, start it now and at login
bedside service status     # loaded / running, and where the socket and data are
bedside service disable    # stop it; it stays off across logins
bedside service enable --dry-run   # print the steps only
```

`enable` points the service at the binary that ran it, so run it as
`~/.local/bin/bedside service enable` after installing. `./install.sh
--service` installs and then runs `bedside service enable`; running
`./install.sh` again later updates the binary and, with `--service`,
restarts the daemon on it. The files it installs (or copy them by hand):

- Linux: [contrib/bedside.service](contrib/bedside.service) as
  `~/.config/systemd/user/bedside.service`, then
  `systemctl --user daemon-reload && systemctl --user enable --now bedside`.
- macOS: [contrib/com.theontho.bedside.plist](contrib/com.theontho.bedside.plist)
  as `~/Library/LaunchAgents/com.theontho.bedside.plist` with `@HOME@`
  replaced by your home directory, then
  `launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.theontho.bedside.plist`.
  The log goes to `~/Library/Logs/bedside.log`.
- Windows: a Task Scheduler task named `bedside`, from
  [contrib/bedside-task.xml](contrib/bedside-task.xml) with `@BIN@` replaced
  by the path of `bedside.exe`, `@USER@` by your account (name or SID) and
  `@LOG@` by the log file's path, registered with
  `schtasks /Create /TN bedside /XML bedside-task.xml`. It runs at boot and
  at logon as you, without a stored password (S4U), and is restarted if it
  stops. `enable` keeps the file and the log, `bedside.log` (`daemon --log`;
  kept under 1 MiB, the previous one as `bedside.log.1`), in
  `%LOCALAPPDATA%\bedside`. Windows cannot replace a running `bedside.exe`:
  run `bedside service disable` before updating it, then `enable` again.

Only one daemon can use a data directory at a time; `<data>/lock` enforces
this. For tests, use `--data DIR --socket PATH`.

## Usage

```
bedside [--host NAME|ADDR]                    TUI (local daemon by default)
       [--style btop] [--fleet] [--discover] [--privacy 1|2] [--no-mouse]
       [--dump WxH | --dump-ansi WxH] [--zoom N] [--jobs | --agents]
       [--keys STR] [--scroll N]             one frame as text (with colours), then exit
bedside --version
bedside daemon [--data DIR] [--socket P]      collector + read-only API
       [--log FILE]                          messages to FILE (kept under 1 MiB), not stderr
bedside status                                daemon, storage use per tier, projection
bedside reload                                daemon re-reads [retention], [budget], [alerts] (or SIGHUP)
bedside show [-n 30]                          the latest samples, one line each
bedside tail [-n 10]                          the same, then follow new samples
bedside summary --since 7d [--json]           avg/p5/p50/p95/max, time above thresholds,
                                             kWh, cost, idle floor and its yearly cost,
                                             cpu/load1/mem.used by local hour of day
bedside jobs [--since 7d] [--by label|as|repo] [--json]
bedside agents [--since 7d] [--by kind|repo|model|day] [--json] [--privacy 1]
bedside agents --live [--json] [--privacy 1]  running coding-agent sessions
bedside alerts [--json]                       active and recent alerts ([alerts.rules]; see Alerts)
bedside agents-backfill [--since 30d] [--apply]  rebuild the tok.*/ses.* series from the agents' logs
bedside ports [--json]                        listening TCP and UDP sockets and their processes
bedside discover [--json]                     daemons on the local network that advertise themselves
bedside export --since 2h [--until T] [--step 1m] [--metrics a,b] [--wall] --csv
bedside fsck                                  verify every chunk (CRC and decode)
bedside import-btop [--from PATH] [--theme T] import btop.conf + theme into config.toml
bedside service enable | disable | status | helper-plist
                                             the daemon as a user service (opt-in)
bedside macos-helper [--socket P] [--gid G]   optional read-only root helper (macOS)
```

Every command except `import-btop` and `macos-helper` also accepts
`--config PATH`, `--data DIR` and `--socket PATH`.

`--since` accepts `30m`, `12h`, `7d`, `2w`, `3mo`, `1y`, or a local time such
as `2026-12-01` or `2026-12-01 08:00`.

Each command takes only the options listed for it: an unknown option, one
the command does not use, a bad value (`--interval abc`, `-n 0`,
`--privacy 3`) or an option missing its value is an error (exit code 2)
that lists the options the command takes. The TUI needs a terminal;
without one, use `--dump WxH`.

`show`, `tail`, `summary` and `export` read through the daemon (the local
socket, or `--host`), which includes the current hour. Without a running
daemon they read the data directory directly, the current hour from the
write-ahead log, so right after a crash and reboot `bedside show` prints the
last seconds before it. `show` prints:

```
time      cpu% core% busy     u/s/io%  load availG swapG stall m/io disk r/w MB/s net rx/tx MB/s  tCPU      W   gpu W/°C/%
-- 2026-12-08
14:00:05    46   100    3     30/12/3   7.3   20.0   0.5     12/240       1.5/2.0        3.0/0.1    71     88    312/66/98
```

`core%` is the busiest core and `busy` the cores at or above 80 %;
`stall m/io` is memory and I/O stall in ms per second (Linux; on macOS the
column is the memory-pressure level); disk and network are summed over
physical disks and interfaces (not Tailscale or VPNs); `W` is the plug,
the whole Mac, or the CPU package; the GPU is the first one.

### For agents

When diagnosing slowness, crashes, thermal or memory pressure or power use
on a host that runs the daemon, read what it recorded instead of sampling
in a loop:

- `bedside status`: is the daemon running, since when, how much is stored.
- `bedside show -n 30`: the last 30 samples, for a quick look at what is
  happening now (or, after a crash, what happened just before it).
- `bedside tail`: the same, then each new sample as it comes; for watching a
  job run. Stop it with Ctrl-C.
- `bedside summary --since 24h --json`: per-series avg/p50/p95/max, % of
  time above thresholds, energy and cost, and cpu/load/memory by local hour,
  for "how has this machine been doing". Use `--since 7d` for longer
  patterns.
- `bedside export --since 2h --metrics 'cpu,cpu.max,stall.*' --csv`: the
  raw series of a window, for a closer look at one incident (`--since` and
  `--until` take local times such as `2026-12-08 13:40`).
- `bedside jobs --since 7d`: what each agent-coord job reserved and what it
  used (cores, memory, energy), to size `--cores`/`--mem`.
- `bedside agents --since 7d --by repo`: coding-agent tokens and estimated
  cost per repository (or `--by kind|model|day`); `bedside agents --live`:
  the sessions running now.
- `bedside ports`: what listens on the host (each listening TCP socket and
  bound UDP socket, with its process and command line), from the daemon
  or, with none running, read in place; no `lsof` or `ss` needed. Other
  users' processes need a root daemon (or the macOS helper); without one
  the output says how many it could not read.
- `bedside agents-backfill --since 30d`: compare the stored token series
  with a fresh count of the agents' logs; `--apply` (daemon stopped)
  rewrites them from the logs, filling hours the daemon missed and dropping
  what a tracker bug counted. Rewritten chunks are copied to
  `<data>/backfill-backup-<time>/` first. It also adds the per-day totals
  of days before the oldest one kept, from the logs still on disk;
  `--since 400d --days-only` does only that (no token series).

Add `--host NAME` to ask another machine's daemon. Running the daemon is
opt-in (`bedside service enable`); do not enable or disable it, change its
retention or delete its data unless asked.

TUI keys:

| Key | Action |
|---|---|
| `q` | quit |
| `?` | help and options over any view: the keys of the view shown and the options (saved on change) |
| `tab` / `shift-tab` | switch host (or press `f` for fleet view, where `1`–`9` or click opens a host) |
| `+` / `z` | zoom in |
| `-` / `Z` | zoom out (live → 1h → 1d → 1w → 1mo) |
| `←` / `→`, or `h` / `l` | scroll back and forth |
| `L` / `g` | back to live |
| `s` | one scale for download and upload (btop view) |
| `j` | jobs view (in it, `d` switches between each job of the last 24 h and totals by label over 7 or 30 days or the last `D` days, typed in (`job_days` in `[btop]`): jobs, wall time, core-hours used/reserved, p95 cores, peak memory, GPU hours and VRAM peak, energy and cost; in the fleet view: every host's jobs, tagged with their host) |
| `a` | agents view: sessions with input, cached input, output and total tokens (in it, `t` `c` `m` `n` sort by tokens/min, CPU, memory, most recent; `d` shows the totals of today, yesterday, the last 7 or 30 days, or the last `D` days (typed in, 1-3650; `agent_days` in `[btop]`, saved); `i` picks the token kinds tokens/min and the graphs count: all, input+output, output, ... (`agent_rate` in `[btop]`, saved); a session's subagents show as `+5`, or `+2/5` while 2 of them work; in the fleet view: every host's sessions with a host column, the totals summed) |
| `f` | fleet view (from the jobs or agents view: the same view for every host) |
| `v` | fleet view: cards or a table with one line per host; by default the table when the cards do not fit (`v` picks the other one, `v` again goes back to choosing by size) |
| `n` `s` `c` `m` `w` `g` `t` `l` `u` | fleet view: sort the hosts (cards and table) by name, state, CPU, memory, power, GPU, agent tokens/min, load or uptime; `<` / `>` step through every column (jobs too), a click on a table heading sorts by it; the same key again reverses the order |
| `/` | fleet view: show only hosts whose name holds the text typed (`Enter` keeps it, `Esc` clears it) |
| `e` | fleet view: energy, cost and tokens per host over a period (in it, `d` switches between today and the last 7 or 30 days, `D` types in another number of days, `n` `w` `c` `t` sort by name, kWh, cost, tokens) |
| `p` | privacy level for screenshots |
| `r` | reconnect now |
| `c` `m` `d` `n` `e` | sort the process box by CPU, memory, disk, network or energy; `T` by cumulative CPU time, TIME+ (only the keys the host offers); the active key again (or a tap on its tag) reverses the order |
| `Enter` | detail card of the selected process: totals (TIME+, disk and network bytes) and, on the local host, nice, open files and sockets, memory split (Linux private/file/shared/swap; macOS resident/footprint), architecture (Apple or Intel under Rosetta 2) and idle wakeups (macOS) |
| `K` / `X` | local host only, after a `y`: SIGTERM the selected process / signal menu (`1`–`6` TERM KILL HUP INT STOP CONT, `+`/`-` renice by 5) |
| `o` / `C` | process scope: only your own processes / CPU% of one core or of all cores (`proc_per_core`, saved) |
| `↑` `↓` `PgUp` `PgDn` | scroll the jobs or agents list, else the process list while it is on screen, else a page taller than the window |
| `Home` `End`, `shift-↑` `shift-↓`, `shift-PgUp` `shift-PgDn` | scroll the page |
| `1`–`8` | show or hide individual panels in the btop view (`¹cpu`, `²mem`, `³disks`, `⁴net`, `⁵power`, `⁶proc`, `⁷sensors`, `⁸gpu`); saved as `panels` in `[btop]` |

Which panels show is up to you (`1`–`8`, `0` in `?` for the defaults, or
`panels` in `[btop]`), never the window size. When the panels you have on
need more rows than the window has, each keeps a readable height and the
host page scrolls: `PgUp`/`PgDn`, `Home`/`End`, `shift-↑`/`shift-↓`, the
wheel or a swipe anywhere but the process list, and `↑`/`↓` while the
process list is not on screen (or at either end of it). The footer shows
`▲ N rows` / `▼ N rows, M panels` and a thumb on the right border shows
where you are.

### Mouse and touch

Mouse reporting (SGR, xterm modes 1000/1002/1006) is on only when the
output is a terminal, and turned off again on every exit, on `^Z` (back on
with `fg`), on `SIGTERM`/`SIGINT`/`SIGHUP`/`SIGQUIT`, on a crash signal and
on a panic. The wheel, a phone's swipe or a left-button drag scrolls (the
fleet by card rows, the host page by 3 rows, the process list when the
pointer is over it). A click acts on release over the target it was pressed
on: fleet cards open their host, the sort keys in the process box's border
sort, and footer hints that name a key act as that key (`q quits` does
not). Hold `Shift` to select text, or start with `--no-mouse` (config
`mouse = false`).

`--dump` takes `--scroll N` (card rows in the fleet view, rows of a host
page) and `--keys`, which also takes mouse reports, e.g.
`--keys $'\e[<65;10;5M'` for one wheel step down at column 10, row 5.

### On a phone

<img src="docs/phone.png" width="300" align="right" alt="bedside on an iPhone in the Rex app, portrait: the host page with CPU, memory, disks, network and power boxes stacked into one column">

From a phone, run the TUI in a terminal app over ssh, or open a Rex
session from the Rex phone app (e.g. one made by
`tools/showcase.sh --phone`). In portrait the host page stacks its boxes
into one column and becomes a page taller than the screen: swipe to scroll
it, tap a footer hint to act on it, and tap a fleet card to open that host.
The screenshot is `bedside --privacy 2` in the Rex iPhone app.

<br clear="right">

### btop-style view

The default view is modelled on [btop](https://github.com/aristocratos/btop).
It keeps bedside' own panels and adds a process box and a sensors box. It is
the only view: the classic view was removed, and `--style classic` or
`style = "classic"` in the config show this one with a one-line warning.

- **cpu:** a braille graph of total CPU. On hosts with any GPU (discrete,
  Apple, or an APU's Radeon), the GPU total is mirrored below it; on other
  hosts, the CPU is. A centred info box holds:
  - the CPU row and per-core rows with history and %, plus temperatures
    where the host reports them per core;
  - load, GPU rows and the GPU detail line (NVIDIA clock and throttle
    reason, power against the limit, AMD shared memory);
  - E/P averages and the busiest core.

  With the GPU box on, the GPU rows and the mirrored GPU graph move there.
- **gpu** (`8`, off by default; GPU hosts only): one section per GPU with
  its name, utilization, temperature and power, a utilization history
  graph, a memory meter with its history, and a line of clocks, fan,
  encoder/decoder use, power against the limit and P-state, as far as the
  GPU reports them. A GPU with utilization only (such as a Raspberry Pi's
  V3D) gets the graph alone; when the box is too short, each GPU gets one
  row.

  The top border shows the host, clock, total power, battery and the sample
  interval.
- **mem:** a stacked bar and a stacked braille graph. macOS kinds are
  app/wired/comp/cache, Linux ones used/kernel/zram/cache, plus free and
  available. `mem_graphs = "split"` gives one graph per kind.
- **disks:** I/O rates, an `IO%` sparkline and Used/Free meters per
  filesystem, plus swap and disks without a filesystem.
- **net:** download above the centre line and upload below it, with a rates
  box.
- **power:** total watts and what they cover, the battery, a power graph,
  each part against its limit or its share of the total, and the energy
  cost line.
- **proc:** the top processes with pid, program and command line, user,
  CPU %, memory, disk and network rates and watts (measured on macOS, an
  estimate from CPU share of package power on Linux). Narrow boxes drop
  user, network, disk, energy and pid, never the sort column. The bottom
  border shows the position and how many processes could not be read.
- **sensors:** every temperature, fan, voltage, current and power reading,
  grouped and flowing down columns; when not all fit, each group shows its
  hottest readings and a "+N" count.

Terminals 100 columns or wider put the processes on the right at full
height and the sensors beside power; stacks and strips add them after the
other boxes. Every box is numbered (`¹`–`⁸`) and can be shown or hidden
independently with keys `1`–`8`; the choice is saved as
`panels = "cpu mem disks net power proc sensors"` under `[btop]` (the boxes
listed are on; without the key every box is on but `gpu`). Processes and
sensors appear only for daemons that advertise them (`procs=` and
`sensors=1` in the info reply), and are requested only while on screen.

The layout depends only on the terminal size and the panels you have on,
so values never move a box. The size decides where boxes go, never whether
they show:

- 100 columns and 24 rows or more: a grid (CPU on top, the rest below);
  shorter than the boxes' minimum heights, the grid is laid out taller and
  scrolls;
- under 24 rows and 64 columns or wider: boxes side by side (a bottom
  pane), wrapping to more rows when they do not fit beside each other;
  those rows share the height when each gets 9 rows, else the page scrolls;
- narrower: the boxes stack in one column, on a page that scrolls when
  they need more rows than the window has; under 64 columns each box keeps
  only its top rule, and from 16 rows a 3-row touch dock replaces the
  footer;
- 5 rows or fewer, or under 16 columns: no boxes, unboxed lines for CPU,
  RAM, GPUs and network/power (under 8 columns or 2 rows: "too small").

Colours and btop-view options live in bedside' own `~/.config/bedside/config.toml`
(`[btop]` and `[theme]` sections); the TUI never opens btop's files on startup.
To import an existing `btop.conf` and its theme palette into `config.toml` once,
run `bedside import-btop` (unsupported `btop.conf` keys are reported and skipped).

Built-in palettes: `default` (btop's), `dark`, `light`, `dusk` and `mono`,
plus `auto`, which follows the terminal: `default` on a dark background and
`light` on a light one. `auto` is what you get when `[theme]` sets no palette.
It asks the terminal for its colour scheme (DSR 996) and background colour
(OSC 11) at startup and switches live when the terminal changes appearance:
at once on terminals that send colour-scheme reports (mode 2031), otherwise
within 5 s on terminals that answer either query. Run locally on macOS in a
terminal that does not tell its background colour, it follows the system
appearance instead. Otherwise it stays dark unless `COLORFGBG` says the
background is light. Auto follows the terminal only with
`theme_background = false` (**Theme bg** off in `?`), keeping the
terminal's own background and text colour so only the accents change.
With the theme background on, bedside paints every cell itself, so auto
stays on its dark side whatever the terminal does. `dark = "NAME"` and `light = "NAME"` under `[theme]` choose the
preset for each side. Pick a palette live with **Theme** in the `?` options
overlay or the touch menu (it cycles through `auto` and every preset); the
choice is saved as `preset = "NAME"` under `[theme]`. Colour keys under
`[theme]` override the preset (a palette that matches no preset is saved
colour by colour). On a light terminal, `light` with `theme_background = false`
keeps the terminal's own background and draws dark text on it.
`bedside import-btop --theme light` also accepts these names.
Colours are 24-bit when `COLORTERM` is `truecolor` or `24bit`; otherwise the
256-colour palette is used.

### Hosts, cache and reconnecting

- Switching back to a host within `[cache] ttl` (15 minutes) shows its last
  graphs and values at once, marked "cached Ns ago", and fetches only the
  gap.
- A host whose data has not arrived yet shows "loading…", never the
  previous host's values.
- A dropped, silent or refused connection is retried with backoff from 1 s
  to 10 s. While the local daemon is down, the TUI samples by itself.
- A `[hosts]` entry that is this machine is skipped, since the local socket
  already shows it.

### Fleet view

`f` (or `--fleet`) shows every host in `[hosts]` at once, one box each:
CPU, GPU and RAM meters with short histories, a CPU graph with the GPU
mirrored below when there is room, power and battery in the border, and a
line with network, busiest disk, hottest sensor, load and the busiest
process. The view keeps its own connections with the same backoff (name
lookups run on a thread, every address is tried) and fills the graphs with
the last few minutes on connect. A host listed twice is shown once. In short
panes the hosts sit side by side. Cards keep at least 5 rows; with more
hosts than fit the view scrolls by card rows and the footer counts the
hosts above and below. Up to 256 hosts are shown; more are counted.

When the cards do not fit, the view shows a table instead, one line per
host: a state dot, its number (`1`-`9` open it), state, CPU, memory, power,
busiest GPU, agent tokens per minute, running jobs, load, uptime and, on
wide screens, a CPU history; columns drop out as the window narrows. `v`
picks cards or the table by hand. The hosts sort by any column (the keys
above, `<` / `>`, or a click on a heading) and `/` filters them by name, in
the cards as in the table. The table asks each host for nothing the cards
do not, except its running jobs every 15 s.

`e` shows the fleet's period view: per host the energy at the wall (kWh,
average watts and the hours with samples, by the same rules as `summary`),
its cost at that host's `price_per_kwh`, the coding agents' tokens, cost
and sessions, and the agent-coord jobs and their energy, over today or the
last 7, 30 or `D` days (calendar days, today included), with the fleet's
totals below (a daemon keeps job totals for its 200 labels with the most
energy; when it has more, its job counts read `≥`). It is built from what
every daemon already keeps: the agents'
per-day totals, the jobs' totals by label and the power series' rollups,
asked for once a minute.

### History collector

One daemon can keep a copy of the other hosts' history, so it outlives a
host that is down, switched off or wiped: with `[collector]` in its config
it pulls each host's 1-minute and 15-minute buckets over the protocol
every 15 minutes (TCP with the `[hosts]` tokens, or `ssh HOST bedside
connect --stdio`; nothing new listens on the hosts), catches up after an
outage, and keeps them under its own size budget. On that machine,
`summary --host H` and `export --host H` read the copy when H does not
answer, and the fleet view shows the copy's CPU history and period energy
for such a host, marked `(copy)`. `bedside status` lists each host's copy.

```toml
[collector]
enabled = true          # every [hosts] entry; or hosts = ["nas", "pi"]
budget = "2G"
[collector.host.pi]
ssh = "pi.lan"
```

Settings, behaviour, the files and measurements:
[docs/COLLECTOR.md](docs/COLLECTOR.md).

### Finding hosts on the network

The fleet view can also show daemons it finds on the local network, so a
new machine shows up without a `[hosts]` entry. Both sides opt in, and
both are off by default:

```toml
[discovery]
advertise = true    # daemon: answer "who runs bedside?" on the local network
browse = true       # TUI: the fleet view looks for daemons (or bedside --discover)
# name = "nas"      # the name advertised (default: the host name)
# token = "file:~/.config/bedside/keys/fleet"   # for found hosts without a key file
# keys = "~/.config/bedside/keys"               # a found host NAME's key file: keys/NAME
```

- **How.** DNS-SD over multicast DNS (`_bedside._tcp`, UDP port 5353 on
  224.0.0.251, IPv4 only), written into bedside with no extra crate. A
  daemon advertises only with `advertise = true` and a bound `[api]
  listen` address that is IPv4 and not loopback (`0.0.0.0` or the LAN
  address; `[::]` is passed over, as it may be IPv6 only; it starts once
  such a listener binds); it shares port 5353
  with the system's own responder (mDNSResponder on macOS, Avahi on
  Linux, the DNS client on Windows) and answers queries from the local
  link (a subnet of one of its interfaces), never sending anything
  unasked. Other tools see it too: `dns-sd -B _bedside._tcp` on
  macOS, `avahi-browse -r _bedside._tcp` on Linux.
- **What a daemon tells the network:** its name, the TCP API's port, the
  protocol version and whether it wants a token (`proto=3`, `auth=1`), and
  the address the asker reaches it at. Never a token, a version string,
  metrics or anything else.
- **Browsing** sends one query out of every IPv4 interface (again after a
  second) and reads answers for 2 s, at most 64 hosts; the fleet view does
  this when it opens and every 2 minutes while it is open. `bedside
  discover` does it once and prints what it found and what each is to
  this config (this machine, a `[hosts]` entry, or new), with the commands
  to add the new ones. Browsing itself opens no connection. A host found
  again at a new address or port is moved there.
- **In the fleet view** a found host is marked `found` and numbered after
  the `[hosts]` ones. One that is this machine, has the name or address
  of a `[hosts]` entry, or reports the name of a host already shown is
  left out. A found host connects like any other, with the usual
  authentication: its key file `keys/NAME` if there is one (NAME with
  anything but letters, digits, `.`, `_` and `-` written `_`), else
  `[discovery] token`; a daemon with `auth = off` gets no token. One that
  wants a token and has none is never connected, from the fleet or the
  host view: its card says "found, no token" and shows the command to run
  on it (`bedside token add <this machine>`) and where to save the line it
  prints; once saved, the next browse or open of the view connects it.

What it costs: with `advertise = true` the daemon keeps one more thread,
blocked on the UDP socket, waking every 5 s and for each multicast DNS
packet on the network (read and dropped unless it asks for bedside); it
answers at most 20 queries a second. On a LAN carrying about 45
multicast DNS packets a second, the thread used 0.28 s of CPU in 10
minutes on an M1 Pro Mac (0.05 % of a core) and 0.03 s on a Ryzen 3 PRO
Linux box, and the daemon about 0.05 MB more memory. Off, nothing runs and
nothing is bound. The code adds 65 KB to the binary.

What it exposes: anyone on the same network segment can learn that a
host runs bedside, on which port, and whether it wants a token, as
anyone could by scanning for the port. Routers do not forward multicast
DNS, so it stays on the local link; a Tailscale address is not
advertised to the tailnet (it carries no multicast). Advertising does
not open the API any further than `[api] listen` and `auth` already do:
leave it off on networks you do not trust.

### Privacy for screenshots

`p` cycles the privacy level; `--privacy 1|2` sets it at start, and the
footer shows it.

- **Level 1** hides host names and IP addresses: hosts become `host 1`,
  `host 2` … by tab order, in every view and in status messages.
  The process box drops its user column and command lines.
- **Level 2** also hides CPU and GPU models, network interface names,
  disk and volume names (`disk1`, `vol1`), program names (`process 3`) and
  sensor labels (`cpu 2`); the Tailscale traffic label in the net box
  reads `vpn`.

Job labels are not masked. In the agents view and `bedside agents`, level 1
and above hide repository paths, worktrees, branches and session titles; the
client asks the daemon not to send them at all.

### Coding-agent cost

Cost is what the log records where it records one: in dollars (Pi, Grok
Build) or in Copilot AI credits (at `copilot_usd_per_credit`, $0.01 by
default). Otherwise it is an estimate from list prices per million tokens
(input, output, cache read, cache write by duration, web searches, fast
mode, US-only inference, Claude Haiku 5.5's long-prompt tier).

The prices are a TOML file, not code:
[src/agents/prices.toml](src/agents/prices.toml) holds the defaults
(Anthropic's list prices, and for OpenAI and Google models the per-token
rates Copilot logs), and a `prices.toml` next to your config file overrides
them entry by entry, in the same format:

```toml
[settings]
copilot_usd_per_credit = 0.01
[models]   # USD per million tokens: [input, output, cache read, cache write 5m, cache write 1h]
"gpt-6.1-sol" = [1.25, 10, 0.125]   # write prices default to 1.25x and 2x input
```

`bedside prices` prints the table in use and where each entry came from;
`bedside prices --defaults` prints the default file to start from. Claude Code also logs its own running cost
when a session exits; where that figure is higher than the estimate (it
includes calls that leave no response in the log, such as titles and
compaction), it replaces the estimate for that session and model, on the
day of its last response. It is not a bill: subscriptions, discounts and
batch pricing are not known to bedside. Models without a known price show
no cost: the agents view marks such a cost `-?` and names the model above
its footer (`no price for MODEL: add it to prices.toml (bedside prices)`). The config's `[agent_prices]` also overrides entries, after
`prices.toml`.

## Configuration

`~/.config/bedside/config.toml` (every key is optional; a number that is
not finite or is outside the key's range, such as `scan_seconds = nan` or
`psu_efficiency = 90`, is an error naming the key and line). On Windows the
configuration is in `%APPDATA%\bedside`, the data in `%LOCALAPPDATA%\bedside`
and the daemon listens on a named pipe; `~` in paths is your profile
folder.

```toml
price_per_kwh = 0.55          # enables cost figures
currency = "$"
baseline_watts = 30           # unmeasured parts, for the wall estimate
psu_efficiency = 0.9
style = "btop"                # TUI look: "btop" ("classic" was removed: warns, shows btop)
mouse = true                  # TUI clicks, wheel and swipes (false: the terminal keeps its selection)
mem_graphs = "merged"         # btop memory box: "merged" or "split"
# [btop] panels = "cpu mem disks net power proc sensors" lists the host view's
# boxes that are on (keys 1-8 change and save it; unset: all but gpu).
# [btop] and [theme] sections hold btop-view options and palette colours
# directly (run `bedside import-btop` to populate them from btop.conf).
# [theme] preset = "light" picks a built-in palette (auto default dark light dusk mono);
# auto (the default) follows the terminal's light or dark background.

[retention]                   # days, or 30d / 2y
raw = 30
1m = 730
15m = 3650
jobs = 180                    # per-job series and summaries (jobs/)
agents = 365                  # how far back a first start reads agent logs; per-day rows kept

[budget]                      # size limits on top of the retention; unset = unlimited
raw = "500M"                  # 500M, 2G, 800k (binary units); a bare number is MB
1m = "1G"
15m = "250M"
jobs = "100M"
total = "2G"                  # raw + 1m + 15m + jobs together

[agents]                      # coding-agent tracking (agents = false at the top turns it off)
scan_seconds = 5              # how often appended log bytes are read
read_kib = 4096               # at most this much log per pass (a backlog is read over several)
watch = true                  # learn of log changes from inotify / FSEvents (false: poll)

[agent_prices]                # USD per million tokens: "in, out, cache read[, write 5m, write 1h]"
"claude-opus-5-5" = "4, 20, 0.2"   # longest model-name prefix wins; overrides prices.toml

[cache]
ttl = "15m"                   # TUI: how long a host you tab away from keeps its data

[api]
listen = ["100.64.0.1:7777"]  # read-only TCP API; retried every 30 s until it binds
proc_args = "local"           # process command lines: "local" (local socket or pipe only), "all", "none"
agent_details = "local"       # agent repos, paths and titles: "local" (local socket or pipe only), "all", "none"
auth = "required"             # TCP clients: "required" or "off"; unset: required when the
                              # tokens file exists; without one, a listener reachable from the
                              # network stops the daemon, a loopback-only one runs with a warning
tokens = "~/.config/bedside/tokens"   # client tokens (bedside token add NAME), mode 0600
encrypt = "off"               # TCP encryption (encrypt feature): "off", "on" (clients that ask)
                              # or "required" (only those); needs auth = "required"

[thresholds]                  # summary's "% time above"; names or globs, first match wins
cpu = 90                      # (an exact name before any glob); unset series keep the
"t.cpu" = 85                  # built-in defaults: cpu 90, cpu.max 95, t.cpu 85,
"g*.t" = 80                   # mem.press 1, mem.press.pct 50, gN.t 80, gN.u 90, psi.mem 10, psi.io 20,
"d.*.u" = "off"               # d.<d>.u 90; "off" (or false) turns one off

[hosts]                       # for the TUI (tab / fleet) and --host; port 7777 if none
gpu-box = "100.64.0.2:7777"   # no token
nas = { addr = "nas.example.ts.net:7777", token = "file:~/.config/bedside/keys/nas" }
lab = { addr = "lab.lan:7777", token = "file:~/.config/bedside/keys/lab", encrypt = "required" }  # "off" | "on" | "required"

[discovery]                   # finding hosts on the local network (multicast DNS); all off
advertise = false             # daemon: answer for _bedside._tcp (needs a [api] listen beyond loopback)
browse = false                # TUI: the fleet view also shows the daemons it finds (--discover)
name = ""                     # the name advertised ("": the host name)
token = ""                    # "file:PATH" or "env:VAR": for found hosts without a key file
keys = "~/.config/bedside/keys"   # a found host NAME's token is read from keys/NAME

[plug]                        # optional smart plug -> p.wall
type = "shelly"               # shelly | shelly1 | tasmota
url = "http://192.0.2.10"
```

Data lives in `~/.local/state/bedside` (`data_dir` in the config, or
`--data`), the socket is `$XDG_RUNTIME_DIR/bedside.sock` (else `sock` in the
data dir), and TCP listeners and host addresses default to port 7777.

Retention deletes whole files once they are older than their tier's
retention. `[budget]` caps the size as well: after each hourly retention
pass, a category over its budget loses its oldest whole files (raw hours,
1m days, 15m weeks, jobs days and months) until it fits; over `total`, the
file deleted is the oldest one of the category furthest through its own
retention (oldest file's age ÷ retention; ties go raw, 1m, 15m, jobs), so
each loses about the same share of its history. The newest file of each
kind, today's and this week's or month's files, the WAL (the open hour),
`jobs/live.state` and `agents/` are never deleted, so a budget below
those can be exceeded. The daemon logs each pass that deletes files.
`bedside status` shows each category's use, growth per day (from the last
week's complete files), the size its retention leads to, and how many days
a budget holds. In the TUI, `S` in the `?` overlay opens the same figures
for the host shown; on the local host ←/→ change the retention and budgets
and Enter writes them into this config file (only those keys) and has the
daemon reload them (`bedside reload` or SIGHUP after editing by hand).
Remote hosts are read-only there.

The TCP API is read-only. It can require a per-client token (below);
without one, anything that can reach the port can read every series, the
process list, jobs, disks, network and power, so bind it to a private
interface such as a Tailscale address.

### Alerts

The daemon can watch its own samples and tell you when something happens.
Nothing is evaluated until you write rules: bedside ships none, and with
no `[alerts.rules]` (or `enabled = false`) the daemon builds no alert
engine, advertises nothing and behaves exactly as without the feature.

```toml
[alerts]
# enabled = true              # default: on when there are rules
desktop = true                # macOS: osascript; Linux: notify-send (libnotify) if installed
command = "~/bin/bedside-alert"   # run by the shell (cmd /C on Windows) for each notification
notify_clear = true           # notify when an alert clears too (if its firing was notified)
min_gap = "15m"               # an alert that fires again within this of its last notification is not notified
max_per_hour = 20             # at most this many notifications in any hour, all alerts together
quiet = "22:30-07:00"         # local time: no notifications (alerts are still recorded and shown)
history = 200                 # cleared alerts kept in the history file (at most 1000)
host_check = "30s"            # how often host.NAME.up rules ask the [hosts] (5s to 1h)

[alerts.rules]                # name = "METRIC OP LIMIT [for DURATION] [clear [LEVEL] [for DURATION]]"
cpu_busy = "cpu > 90 for 5m clear 80"
core_pegged = "cpu.max > 99 for 10m"
mem_low = "mem.avail% < 10 for 2m clear 15"
swap = "swap.used% > 50 for 10m"
disk_full = "fs.*.free% < 10 clear 12"     # one alert per filesystem
hot = "t.cpu > 95 for 1m clear 85"
gpu_hot = "g*.t > 85 for 2m"
gpu_mem = "g*.mem% > 95 for 5m"            # NVIDIA VRAM; AMD: a*.vram%
battery = "batt < 15 clear 20"
host_down = "host.*.up < 1 for 2m"         # every [hosts] entry, as this daemon reaches it
agent_spend = "agents.cost.today > $25"    # USD today (local day), all agents; or agents.claude.cost.today
waiting = "agents.waiting for 2m"          # a coding-agent session has waited 2 minutes for your input
gpu_job = "jobs.gpu.done"                  # an agent-coord job that used the GPU ended (jobs.done: any job)
```

A rule is one line: a metric, `>`, `>=`, `<` or `<=`, a limit (a `%` after
it or `$` before it is allowed), then optionally `for DURATION`, how long
the condition must hold before the alert fires (default: at once), and
`clear`, the level the value must be back past for it to clear (default:
the limit itself), with its own `for` (default: the rule's). `clear` is the
hysteresis: `cpu > 90 for 5m clear 80` fires after five minutes above 90 %
and clears after five minutes at or below 80 %, so a load that hovers
around 90 % does not fire and clear over and over. A rule that does not
parse is a config error that names the line. The daemon reads `[alerts]`
and the rules when it starts and again on `bedside reload` (or SIGHUP): a
rule whose name and text are unchanged carries on as it was, timers
included; a changed rule keeps its active alerts (those of a subject it no
longer covers clear after ten minutes); the active alerts of a removed
rule are cleared, without a notification, and the history stays. A file
that does not parse leaves the rules as they were.

The metric is any series name (docs/PROTOCOL.md, "Series") or a glob of
them (`t.*`, `g*.t`), which gives one alert per matching series, or:

| metric | value |
|---|---|
| `PREFIX.used%`, `PREFIX.free%` | `.used` over `.size` (filesystems, `fs.<label>`) or `.total` (`mem`, `swap`), in %; `free%` is 100 − `used%` |
| `mem.avail%` | available memory over total, in % |
| `gN.mem%`, `aN.vram%`, `aN.gtt%` | GPU memory used over total, in % |
| `host.NAME.up` | 1 while the `[hosts]` entry `NAME` answers this daemon (it connects with the entry's token and asks for the info every `host_check`), 0 when it does not; globs work (`host.*.up`). A host that refuses the token counts as up (it answered) and is logged once |
| `agents.cost.today`, `agents.KIND.cost.today` | coding-agent cost since local midnight, USD (needs agent tracking; summed every 30 s) |

Two metrics are conditions of their own, written without a comparison or
`clear`:

| rule | fires |
|---|---|
| `agents.waiting [for DURATION]`, `agents.KIND.waiting [for DURATION]` | for each coding-agent session waiting for input: its process runs and its turn has ended (the agents view shows it idle). `for` counts from the session's last log write, the moment it began waiting (default: at once, which is 30 s after the last write, when the tracker stops calling it working). It clears when the session works again or its process ends. Subject `agents.KIND.ID` (the session id's first 8 characters). Needs agent tracking; the sessions are looked up every 15 s. A permission prompt in the middle of a turn looks like a long tool run, so it is counted as working, not waiting |
| `jobs.done`, `jobs.gpu.done` | once for each agent-coord job that ends (`jobs.gpu.done`: one that held the GPU lock or whose GPU time or memory was measured). An event: notified and put straight into the history, never active. Subject `jobs.LEASE`; the value is the job's run time in seconds (the hook gets `BEDSIDE_ALERT_STATE=fired` and an empty `_OP`). bedside sees a job's processes end, not their exit status, so it cannot tell success from failure. Needs job tracking |

A metric with no data (a series that is not sampled, an unmounted disk)
neither fires nor clears; an active alert stays active. After a gap in the
samples of over two minutes (a suspend) the `for` timers start again.

When an alert fires or clears the daemon logs it, writes its history file
(`alerts` in the data directory: the active alerts and the last `history`
cleared ones; active alerts carry on across a restart without being
notified again, and those of a removed rule are cleared) and notifies,
within the limits above: a flapping alert is notified once (and its clear)
per `min_gap`. The `command` gets the alert in its environment
(`BEDSIDE_ALERT_STATE` = `fired` or `cleared`, `_HOST`, `_RULE`,
`_SUBJECT`, `_VALUE`, `_OP`, `_LIMIT`, `_SINCE`, `_TIME`, `_TITLE`,
`_MESSAGE`) and as one JSON object on its standard input, and is killed
(with what it started: it runs in a process group of its own on Unix) if it
runs over a minute. That covers phones and chat without bedside sending
anything over the network itself:

```sh
command = 'curl -s -d "$BEDSIDE_ALERT_MESSAGE" -H "Title: $BEDSIDE_ALERT_TITLE" ntfy.sh/my-topic'
command = 'notify-send "$BEDSIDE_ALERT_TITLE" "$BEDSIDE_ALERT_MESSAGE"'   # what desktop = true does on Linux
```

On Windows there is no built-in desktop notification: use `command` (for
example a PowerShell script that shows a toast). A daemon run as a service
needs a desktop session for `desktop = true` (a systemd user service, or a
macOS launch agent, as `bedside service enable` installs).

`bedside alerts [--host H] [--json]` lists the active and recent alerts
(without a daemon, from the history file). In the TUI, a host with active
alerts shows `!2 alerts` in the cpu box's top border, and `!` opens the
list (with privacy on, `p`, only each alert's times and limit); the fleet
view marks the host's card (and its table row) with `!2`.
Clients learn that a daemon has rules from its info (`alerts=1`) and ask
for the alerts with the `w` request (docs/PROTOCOL.md, "Alerts";
`bedside_client::Client::alerts`).

### Over SSH

`bedside connect --stdio` carries the protocol between its stdin and stdout
and the host's local daemon socket. A client that already reaches a host
over SSH runs `ssh HOST bedside connect --stdio` and talks to that host's
daemon through it: no TCP listener, no token, and SSH authenticates and
encrypts the traffic. It ends when the client closes its end.

### API tokens

Each client that reads a host over TCP gets its own token on that host.
The daemon sends a fresh random challenge on every connection and the
client answers with an HMAC-SHA256 of it, so no secret crosses the network
and a captured answer cannot be replayed (the traffic itself is not
encrypted, unless both sides turn on [encryption](#encryption)). The local
socket (the named pipe on Windows) never needs a token. The wire format is
in [docs/PROTOCOL.md](docs/PROTOCOL.md#authentication).

On the host running the daemon (here `nas`), for a client called `laptop`:

```sh
bedside token add laptop       # appends to ~/.config/bedside/tokens (mode 0600)
                              # and prints "laptop <64 hex digits>" once
bedside token list             # names and fingerprints, never the secrets
bedside token revoke laptop    # new connections at once, open ones within a minute
```

On the client, save the printed line in a file only you can read and name
it in `[hosts]`:

```sh
mkdir -p ~/.config/bedside/keys
(umask 077; cat > ~/.config/bedside/keys/nas)   # paste "laptop <secret>", then Ctrl-D
```

```toml
[hosts]
nas = { addr = "nas.example.ts.net:7777", token = "file:~/.config/bedside/keys/nas" }
```

`token` may also be `"env:VAR"` (the variable holds `NAME SECRET`). The
plain `nas = "addr"` form keeps working for hosts without auth. `--token
file:PATH` gives a token to `--host ADDR` on the command line. The TUI,
the fleet view, `--host`, `export` and `summary` all authenticate; a host
that refuses the token shows "auth failed" (in the fleet card and the host
view) rather than "unreachable", and is not retried until you press `r`
(or reopen the fleet view).

The daemon refuses to start if the tokens file is readable by anyone else,
and the client refuses a key file that is. After a failed attempt an
address may retry after 1 s; five failures in 10 minutes block it for 5
minutes. Failures are logged with the address and claimed name, never the
secret.

`auth` defaults to `required` once a tokens file exists. Without one, a
`listen` address reachable from the network (anything but loopback or
`localhost`) stops the daemon with a config error naming the missing file:
running a TCP API without authentication has to be written down as
`auth = "off"`, not left to a missing file. Loopback-only listeners still
start without tokens, with a warning. Any other
value, including the former `"optional"`, stops the daemon with a config
error. A TCP request sent before authenticating gets `AuthRequired` and the
connection closes.

### Encryption

A build with the `encrypt` Cargo feature (off by default: `cargo install
bedside --features encrypt`, or `cargo build --release --features
encrypt`) can encrypt TCP connections, keyed by the token: the token's
secret keys a Noise handshake (`Noise_NNpsk0_25519_ChaChaPoly_SHA256`,
through the [snow](https://crates.io/crates/snow) crate) in place of the
HMAC response, and everything after it is ChaCha20-Poly1305 records. Both
sides prove they hold the secret, every session has its own keys (a token
that leaks later does not decrypt a recorded session), and a record that
was changed, replayed or reordered ends the connection. No certificates,
no new keys: the tokens you already have.

It is off unless set, on each side:

```toml
# the daemon's config.toml
[api]
encrypt = "on"           # "off" (default) | "on": encrypt clients that ask | "required": only those

# a client's config.toml
[hosts]
nas = { addr = "nas.lan:7777", token = "file:~/.config/bedside/keys/nas", encrypt = "required" }
```

`"on"` encrypts when the other side can and falls back to the plain token
handshake when it cannot (an older bedside, a build without the feature),
so a fleet can switch over one host at a time. `"required"` never falls
back: a daemon refuses clients that do not ask (they see "the daemon
accepts only encrypted connections"; older versions "auth failed:
EncryptRequired"), and a client refuses a daemon that does not offer it.
Encryption needs tokens (`auth = "required"`); a daemon with `encrypt`
set and auth off does not start, and neither does one with `"required"`
built without the feature (`"on"` there gives a warning and stays off).
Where an attacker could be on the path, `"on"` is not enough. One who
strips the request for encryption from the first message gets a plaintext
connection, and one who answers in the daemon's place with a challenge
that offers no encryption gets an `"on"` client to go on in the clear,
with no proof it reached the real daemon. `"required"` on the daemon
keeps it from serving anything in the clear; `"required"` on a client is
what makes that client's connections encrypted and to the real daemon.
Set both.

Cost, measured on 2026-12-12: the feature adds 66 KB to the release
binary on macOS (aarch64) and 135 KB on Linux (x86_64). A handshake
(both halves) takes 0.15 ms on an M1 Pro, 0.21 ms on a Ryzen 5 5600X and
1.4 ms on a Raspberry Pi 4; sealing and opening run at 350, 520 and
73 MB/s of plaintext on one core. `export --csv` of 6 hours of every
series (7.8 MB of CSV) from the Ryzen to the M1 over the LAN took
0.36 s plain and 0.37 s encrypted, with 10-15 ms more daemon CPU per
export (68-75 ms plain, 85-87 ms encrypted). The wire format and the
threat model are in [docs/PROTOCOL.md](docs/PROTOCOL.md#encryption).

### Security / exposure

What the TCP API protects, and what it does not:

- **Who may read.** With tokens (`auth = required`), only clients holding a
  token in the daemon's tokens file get past the handshake. Each token is
  256 random bits, checked by HMAC-SHA256 challenge-response in constant
  time, with a fresh nonce per connection, so it is never sent and a
  captured answer cannot be replayed. Revoke a token with `bedside token
  revoke NAME`; to rotate one, revoke it and add a new one. Tokens do not
  expire.
- **What it does not protect.** Without [encryption](#encryption) the
  traffic is neither encrypted nor integrity-protected, and the client
  does not authenticate the daemon. Anyone on the path can read the
  metrics, process names, jobs and agent totals that go by, and an active
  attacker can pose as a daemon or take over a connection after its
  handshake. Tokens keep strangers on a trusted network out; they do not
  make an untrusted network safe.
- **With encryption** (`encrypt` feature, `encrypt = "required"`), an
  attacker on the path sees only the token name, the timing and the sizes
  of what goes by; cannot read, change, replay or reorder it; and cannot
  pose as the daemon without the token's secret. They can still cut or
  slow connections. Anyone who holds a token (or the daemon's tokens
  file) can pose as that daemon to that token's clients, and read what a
  recorded session of it carried only if they also held an ephemeral key,
  which never leaves memory. Against an active attacker, these hold for a
  client only with `"required"` on that client: an `"on"` client accepts
  a forged challenge that offers no encryption (or asks for no token)
  and goes on in the clear, with no proof it reached the real daemon. The
  daemon's `"required"` keeps the daemon from serving in the clear, but
  does not protect an `"on"` client from an impostor.
- **Safe setups.** Listen on a private, encrypted network: a Tailscale or
  WireGuard address, or `127.0.0.1` behind an SSH tunnel. Simpler still,
  skip TCP and use `ssh HOST bedside connect --stdio` (see
  [Over SSH](#over-ssh)), which SSH authenticates and encrypts. On a
  trusted LAN, `listen` on the LAN address with tokens is reasonable, and
  with `encrypt = "required"` on the daemon and its clients a LAN you do
  not fully trust is too.
  Never expose the port to the internet, and do not run `auth = off` on
  anything but loopback or a network where every host may read
  everything.
- **Discovery** (`[discovery] advertise`, off by default) tells the local
  network segment the host's name, port, protocol version and whether
  it wants a token; nothing that lets anyone in. A found host still needs
  its token. Answers are not authenticated: anyone on the LAN can answer
  a browse with a fake daemon, as they can pose as a real one (above).
  The handshake never sends a token, only an HMAC of a fresh challenge,
  but a fake daemon that relays it to the real one gets in as you: keep
  `browse` to networks you trust, as you would `listen`.
- **Before authenticating** a TCP client may only ask for a challenge
  (1 KiB frames, 10 s to finish); anything else closes the connection.
  64 connections are served at once; one address (or IPv6 /64) holds at
  most 8 unauthenticated ones, failed attempts are rate-limited per
  address, and idle connections close after 30 s. Many addresses together
  can still keep new clients from connecting; an authenticated client is
  trusted not to flood the daemon with expensive queries.
- **What it serves.** The API is read-only: no request names a file or
  writes data; `reload` re-reads the daemon's own config file and is
  refused over TCP. Command lines and agent session details go to TCP
  clients only if `proc_args` / `agent_details` say `all`.
- **The local socket** is mode 0600 in a directory created mode 0700, and the daemon
  also checks that each connecting process runs as its own user (or
  root); on Windows the pipe admits only its user and SYSTEM and refuses
  other machines. Anyone who can run as your user can read everything,
  as with any of your files.

## Storage

- Raw samples are kept in hourly chunks and the rollups in daily (1m) and
  weekly (15m) chunks. Every chunk is one self-describing, CRC-checked file
  with columnar encoding.
- Each column picks the smallest of constant, frame-of-reference, delta or
  delta-of-delta coding, packed with Simple-8b. Missing values cost only a
  run-length entry.
- The open hour is kept in an fsynced write-ahead log (synced every 5 s), so
  a crash loses at most a few seconds and a torn tail is recovered on start.
- Sealing a chunk is atomic (write to a temp file, fsync, rename).
- The format is fully specified in [docs/FORMAT.md](docs/FORMAT.md) and the
  daemon API in [docs/PROTOCOL.md](docs/PROTOCOL.md).

Measured sizes, CPU and memory use are in
[docs/DEV-NOTES.md](docs/DEV-NOTES.md). The reasoning behind the encoding
(including why there is no general-purpose compressor) was written with the
Zig version, in
[testlangs/zig/docs/DEV-NOTES.md](https://github.com/theontho/bedside-testlangs/blob/main/testlangs/zig/docs/DEV-NOTES.md#storage-size).

## Footprint

Measured on the machines it was developed on (details in
[docs/DEV-NOTES.md](docs/DEV-NOTES.md#footprint-measured)):

| | CPU (share of one core) | RSS |
|---|---|---|
| daemon, Linux (Ryzen 5600X + RTX 3090, loaded, job tracking on) | ≈0.15% | 13.4 MB, of which 4.5 MB anonymous |
| daemon, macOS (M1 Pro, 2 s interval) | ≈0.08% | 11.3 MB |
| daemon, Windows 11 (6-core VM on the Ryzen) | ≈0.06% | 8.5 MB working set, of which 2.3 MB private |
| TUI against the daemon, Linux | ≈0.03% | 4.0 MB |
| TUI against the daemon, Windows 11 over ssh | ≈0.04% | 8.7 MB working set |

## Documentation

- [docs/FORMAT.md](docs/FORMAT.md) and [docs/PROTOCOL.md](docs/PROTOCOL.md):
  the on-disk format and the daemon's wire protocol, which every
  implementation follows.
- [docs/COLLECTOR.md](docs/COLLECTOR.md): the optional history collector.
- [docs/FEATURES.md](docs/FEATURES.md): the Cargo features and what a build
  without each one does, and the workspace's crates.
- [bedside-client](crates/bedside-client/README.md) and
  [bedside-proto](crates/bedside-proto/README.md): the library crates for
  programs that read a daemon (connect, authenticate, live samples,
  history); `cargo run --example remote_viewer -p bedside-client -- HOST`
  prints a host's CPU, memory and power once a second.
- [docs/DEV-NOTES.md](docs/DEV-NOTES.md): build times, code size, tests,
  footprint, storage size, dependencies and bugs.
- [docs/COMPARISON.md](docs/COMPARISON.md): Rust and Zig compared, from when
  the Rust version was written as a port of Zig.
- [docs/SHOOTOUT.md](docs/SHOOTOUT.md): the measured comparison of all
  eleven implementations, and why Rust was kept.
- [docs/BENCHMARKS.md](docs/BENCHMARKS.md): post-shootout optimization
  benchmarks and the 3-host `bedside` vs `btop` comparison.
- [docs/PARITY.md](docs/PARITY.md): the parity audit of the implementations
  against Zig, from the shootout (historical).

## Other implementations

The other implementations, their measurement scripts and the parity harness
live in their own repository, [bedside-testlangs](https://github.com/theontho/bedside-testlangs),
with their full history. This repository keeps the results: the write-ups
in `docs/` and the data in `docs/shootout/`, which the website's shootout
pages are built from.

[testlangs/](https://github.com/theontho/bedside-testlangs/blob/main/testlangs/README.md) there holds the other implementations from
the shootout: Zig (the former reference) and ports to C, C++, Odin, Go,
Nim, Swift, Objective-C, Python and TypeScript. They are frozen: no new
features and no parity upkeep, but they still build and their tests still
pass. Only `bedside` is meant to be installed; the others are built and run
from their own directories when needed. They share the on-disk format and
wire protocol, so any TUI reads any daemon. Each defaults to its own config
(`~/.config/vitals-<impl>/`), data (`~/.local/state/vitals-<impl>`) and
socket, so it can run beside bedside.

In the shootout documents and the parity report, written before the
rename, "vitals-rs" (the Rust port) is today's `bedside`, and "vitals (Zig)"
there is today's `vitals-zig`.

The shootout tools (bedside-testlangs' `tools/shootout/`) ran every implementation
installed side by side as `vitals-<impl>` with its own service; they still
expect that layout, which is no longer the default. To watch them side by
side, `tools/wall.sh` opens every implementation's TUI in one Rex tab, a 4×3 grid of equal panes, with `tools/wall-mon.py` in
the twelfth pane showing each TUI's and daemon's CPU (over the last 5 s and
since it started) and memory. `tools/wall.sh HOST` opens them in a Rex
session on HOST (a host from `rex hosts`); `WALL_ARGS="--fleet"
tools/wall.sh` passes arguments to every TUI. The monitor also runs alone
in any terminal: `python3 tools/wall-mon.py`.

`tools/showcase.sh` shows how one TUI adapts to its pane: a Rex tab
"bedside showcase" with ten panes of deliberately different sizes and
views, each labelled with what it shows: a large btop style view, a wide
btop style view, the fleet view, a small btop style pane and a narrow
fleet, a tiny pane (unboxed CPU/RAM/GPU lines), a four-row fleet, a
phone-shaped portrait pane, a narrow sidebar and a short strip across
the bottom. Every pane runs with `--privacy 2`, so the tab can be
screenshotted as is. `BEDSIDE=vitals-zig tools/showcase.sh` shows another
implementation; `tools/showcase.sh HOST` opens it in a Rex session on HOST.
`tools/showcase.sh --phone [HOST]` opens a Rex session "bedside phone" for
the Rex phone app (or any client) instead: tabs `bedside` and `fleet`, one
full-screen pane each, sized by whichever client shows them.

## History

The project started as a single-file Python monitor with no daemon, kept as
[testlangs/python/original/](https://github.com/theontho/bedside-testlangs/blob/main/testlangs/python/original/README.md). It was
installed as `vitals` until the Rust implementation took the name; it is
now `vitals-legacy`. vitals was then written in Zig, ported to ten other
languages, compared ([docs/SHOOTOUT.md](docs/SHOOTOUT.md)), and Rust was
kept. In December 2026 it was renamed bedside ("vitals" was taken on
crates.io).

## License

MIT, see [LICENSE](LICENSE).

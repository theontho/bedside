# <img src="docs/bedside.svg" width="48" height="48" alt="" align="top"> bedside

![bedside in ten pane sizes at once: host and fleet views, from a full window down to a phone-width column, a narrow sidebar and a bottom strip](docs/screenshot.png)

A small native system monitor with history for Linux, macOS and Windows,
written in Rust. One binary of about 2.4–3.4 MB has three parts:

- **`bedside daemon`** samples the machine every second (every 2 s on
  macOS) without spawning a process per sample, and keeps the samples in a
  compact columnar time-series store: about 30 days of raw data, 2 years
  of 1-minute rollups and 10 years of 15-minute rollups, under a size
  limit it picks for the machine (a limit, not reserved: less history on a
  busy machine, more where there is room). It serves a read-only Protocol 4
  API on a local socket or named pipe, over SSH (`connect --stdio`), and,
  if you ask for it, over Noise-encrypted TCP with a token per client.
- **`bedside`** is a terminal UI in the style of
  [btop](https://github.com/aristocratos/btop). It reads the local daemon
  or a remote one, and samples by itself when none runs. It zooms from live
  to a year with scrollback and shows many hosts at once in a fleet view.
- **`bedside show | tail | summary | export | ports | storage | status | fsck`**
  query stored history and live state for people and scripts (`--json`,
  `--csv`), manage disk limits, and verify chunks.

It needs no root and no service beyond its own daemon; its dependencies
are `libc`, `getrandom` and, for the encrypted TCP API, `snow` and `sha2`.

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
q quits · live · +/- zoom · ←→ scroll · tab host · 1s
```

## Install

```sh
brew install theontho/tap/bedside           # macOS and Linux (Homebrew)
cargo install bedside                       # any platform, builds from source
scoop bucket add theontho https://github.com/theontho/scoop-bucket
scoop install bedside                       # Windows (Scoop; or install.ps1)
```

Linux also has signed apt, dnf and pacman repositories, and every
[release](https://github.com/theontho/bedside/releases) has archives for
macOS, Linux and Windows, plus `bedside-lite` (`--features storage,net`),
a smaller daemon-only build (~1.7–2.4 MB) for headless machines.
[INSTALL.md](INSTALL.md) has the commands, `install.ps1` and headless
Windows Service mode (`--system`), building from source, the optional
helpers for CPU power on Linux and all-UID processes on macOS, and
Raspberry Pi notes.

## Quick start

```sh
bedside                          # the TUI; samples by itself while no daemon runs
bedside service enable           # run the daemon as a user service (opt-in), so history is kept
bedside status                   # is it running, how much is stored
bedside mark "new kernel"        # a note on now; bedside marks lists them with boots and suspends
bedside summary --since 24h      # avg/p5/p50/p95/max, time above thresholds, kWh and cost
bedside export --since 2h --metrics 'cpu,mem.*' --csv
```

In the TUI, `?` shows the keys of the view you are in and the options;
`+`/`-` zoom, `←`/`→` scroll back, `f` opens the fleet view, `p` hides
names for screenshots and `q` quits. Set `price_per_kwh` in
`~/.config/bedside/config.toml` to see cost.

## The views

- **The host view** of one machine: CPU (per core, with the GPU mirrored
  below), memory, disks, network, power, processes (including cross-platform
  per-PID GPU % and VRAM), sensors and GPUs, in boxes you turn on and off
  with `1`–`8`. The layout adapts from a wide window to a phone-width
  column or a one-line strip; when the boxes need more rows than the window
  has, the page scrolls. Mouse and touch work.
- **The fleet view** (`f`): every host at once, as cards or as a table
  with one line per host, sorted and filtered as you like, and a period
  view (`e`) of energy and cost per host.
- **The ports view** (`b`) and **the storage page** (`S` in `?`):
  listening TCP/UDP sockets with owning processes, and per-tier disk use,
  retention and budget settings.

### Platforms

- **Linux**: per-core CPU (with E/P/S tiers), PSI pressure, RAPL/`amd_energy`
  power and Qualcomm Hexagon NPU/Adreno debugfs (directly or via `bedside-read`),
  NVIDIA (NVML), AMD (`gpu_metrics`), Intel (`i915`/`xe`), Qualcomm Adreno,
  Jetson and Raspberry Pi V3D GPUs, ZFS ARC, every `hwmon` sensor, NVMe/SATA
  SMART (via `bedside-smart`), and cgroup v2 container CPU/memory quota awareness.
- **macOS** (no sudo): Apple Silicon E/P clusters, IOReport power and DVFS
  clocks, SMC whole-system and display watts, AGX unified GPU memory,
  Intel/AMD GPU support (`IOAccelerator`), unprivileged CoreWLAN Wi-Fi PHY
  stats, Activity Monitor memory split, and battery health.
- **Windows** (no admin): per-core CPU, Unix-style load average, Task
  Manager memory split, NVIDIA (NVML) and AMD/Intel/virtual (DXGI/D3DKMT)
  GPUs, NVMe/SATA drive temperatures, location-free Wi-Fi stats, battery
  details, plus optional headless Windows Service mode (`bedside service
  enable --system`).

[docs/TUI.md](docs/TUI.md) has every key and the layout rules;
[docs/METRICS.md](docs/METRICS.md) lists what is measured on each system,
including [Jetson GPU load and tested hardware](docs/METRICS.md#jetson-gpu-load).

## The fleet

Each machine runs its own daemon. List the others under `[hosts]` and the
TUI shows them, one tab each and all together in the fleet view:

```toml
[hosts]
gpu-box = "100.64.0.2:7777"
nas = { addr = "nas.example.ts.net:7777", token = "file:~/.config/bedside/keys/nas" }
```

On each host, `[api] listen` opens the TCP API and `bedside token add
laptop` makes a token for your machine; a listener reachable from the
network needs tokens unless you write `auth = "off"`. Dual-boot OS profiles
can share a `machine = "..."` group so the inactive OS folds quietly into
the fleet's offline strip (`o` toggles), and remote hosts can be
disconnected or reconnected from `H` hosts settings (`disconnected = true`).
The history
collector and programs built on bedside-client can also use `ssh HOST
bedside connect --stdio`, which needs no TCP listener. One daemon can keep
a copy of every host's history (`[collector]`). TCP connections with a
token are always encrypted, keyed by the same tokens. See
[docs/FLEET.md](docs/FLEET.md), [docs/SECURITY.md](docs/SECURITY.md) and
[docs/COLLECTOR.md](docs/COLLECTOR.md).

## Using the data from your own program

`bedside summary --json`, `bedside export` (CSV, JSON, Prometheus text),
`bedside status --json` and the other reports
are made to be read by scripts. Programs can also talk to a daemon
directly: [bedside-client](crates/bedside-client/README.md) connects (local
socket, TCP with a token, or SSH), reads the info, live samples with typed
accessors, history and listening sockets, and explains a failed connection;
[bedside-proto](crates/bedside-proto/README.md) is the wire protocol alone.
Both are on crates.io.
`cargo run --example remote_viewer -p bedside-client -- HOST` prints a
host's CPU, memory and power once a second.

## Footprint

Measured on 9 and 10 December 2026 with bedside 0.2.0, on the machines it
was developed on (the same round as the website's
[performance page](https://theontho.github.io/bedside/performance.html),
which has the conditions; [docs/FEATURES.md](docs/FEATURES.md) has the
binary sizes and memory of each feature set):

| | CPU (share of one core) | RSS |
|---|---|---|
| daemon, Linux (Ryzen 5600X + RTX 3090, loaded) | ≈0.25% | 38 MB, of which 20 MB freed query results |
| daemon, Linux (Ryzen 5350GE, ZFS) | ≈0.09% | 30.8 MB |
| daemon, macOS (M1 Pro, 2 s interval) | ≈0.18% | 12.5 MB |
| daemon, Windows 11 (6-core VM on the Ryzen) | ≈0.06% | 8.5 MB working set, of which 2.3 MB private |
| TUI against the daemon, Linux | ≈0.06% | 6.3 MB |
| TUI against the daemon, Windows 11 over ssh | ≈0.04% | 8.7 MB working set |

## Documentation

- [INSTALL.md](INSTALL.md): installing, building, the service, the
  optional helpers.
- [docs/CLI.md](docs/CLI.md): every command, scripting, and SSH transport.
- [docs/TUI.md](docs/TUI.md): the views, keys, layout, colours, mouse and
  privacy.
- [docs/METRICS.md](docs/METRICS.md): what is measured on Linux, macOS and
  Windows, and per process.
- [docs/CONFIG.md](docs/CONFIG.md): every configuration key.
- [docs/FLEET.md](docs/FLEET.md): hosts and the fleet view;
  [docs/COLLECTOR.md](docs/COLLECTOR.md): the history collector.
- [docs/SECURITY.md](docs/SECURITY.md): the local socket, API tokens,
  encryption and what the TCP API does and does not protect.
- [docs/STORAGE.md](docs/STORAGE.md): tiers, retention, budgets and the
  query cache.
- [docs/FEATURES.md](docs/FEATURES.md): the Cargo features, what a build
  without each one does, their measured cost, and the workspace's crates.
- [docs/FORMAT.md](docs/FORMAT.md) and [docs/PROTOCOL.md](docs/PROTOCOL.md):
  the on-disk format and the daemon's wire protocol.
- [docs/PLATFORM-SUPPORT.md](docs/PLATFORM-SUPPORT.md): adding support for
  new hardware platforms, SoCs, GPUs/NPUs, or operating systems (and the
  repo's `add-platform-support` agent skill).
- [docs/FUZZING.md](docs/FUZZING.md): the fuzz targets.
- [the Rust port's DEV-NOTES](https://github.com/theontho/bedside-testlangs/blob/main/testlangs/rust/docs/DEV-NOTES.md): build times, code size, tests,
  footprint, storage size, dependencies and bugs.
- [docs/SHOOTOUT.md](docs/SHOOTOUT.md),
  [docs/BENCHMARKS.md](docs/BENCHMARKS.md),
  [docs/COMPARISON.md](docs/COMPARISON.md) and
  [docs/PARITY.md](docs/PARITY.md): the language shootout that chose Rust,
  later benchmarks against btop, and the parity audit (historical).

## Other implementations

Rust is the chosen implementation and the only one still developed. It was
picked after an eleven-language shootout ([docs/SHOOTOUT.md](docs/SHOOTOUT.md));
C#, Java, Kotlin and Common Lisp were measured later.
The other implementations (Zig, the former reference, and ports to C, C++,
Odin, Go, Nim, Swift, Objective-C, Python, TypeScript, C#, Java, Kotlin
(native and JVM) and Common Lisp), their
measurement scripts and the parity harness live in their own repository,
[bedside-testlangs](https://github.com/theontho/bedside-testlangs), with
their full history. They are frozen, share the on-disk format and wire
protocol, and each defaults to its own config, data and socket
(`vitals-<impl>`), so it can run beside bedside. This repository keeps the
results: the write-ups in `docs/` and the data in `docs/shootout/`, which
the website's shootout pages are built from. In those documents, written
before the rename, "vitals-rs" is today's `bedside`.

`tools/showcase.sh` opens a Rex tab with ten panes of different sizes and
views, each with `--privacy 2`, for screenshots like the one above;
`tools/showcase.sh --phone` makes a session for the Rex phone app.
`tools/wall.sh` and `tools/wall-mon.py` watch several implementations side
by side.

## History

The project started as a single-file Python monitor with no daemon, kept as
[testlangs/python/original/](https://github.com/theontho/bedside-testlangs/blob/main/testlangs/python/original/README.md).
It was installed as `vitals` until the Rust implementation took the name;
it is now `vitals-legacy`. vitals was then written in Zig, ported to ten
other languages, compared ([docs/SHOOTOUT.md](docs/SHOOTOUT.md)), and Rust
was kept. In December 2026 it was renamed bedside ("vitals" was taken on
crates.io).

## License

MIT, see [LICENSE](LICENSE).

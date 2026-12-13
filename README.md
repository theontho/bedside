# <img src="docs/bedside.svg" width="48" height="48" alt="" align="top"> bedside

![bedside in ten pane sizes at once: btop style, classic style (since removed) and fleet views, from a full window down to a phone-width column, a narrow sidebar and a bottom strip](docs/screenshot.png)

A small native system monitor with history for Linux, macOS and Windows,
written in Rust. One binary of about 2.7–3.6 MB has three parts:

- **`bedside daemon`** samples the machine every second (every 2 s on
  macOS) without spawning a process per sample, and keeps the samples in a
  compact columnar time-series store: raw data for 30 days, 1-minute
  rollups for 2 years and 15-minute rollups for 10 years at least, under
  a size limit it picks for the machine (a limit, not reserved; spare
  room under it keeps history longer). It serves a read-only API on a local socket and,
  if you ask for it, over TCP with a token per client.
- **`bedside`** is a terminal UI in the style of
  [btop](https://github.com/aristocratos/btop). It reads the local daemon
  or a remote one, and samples by itself when none runs. It zooms from live
  to a year with scrollback, shows many hosts at once in a fleet view, and
  has views for coding agents and agent-coord jobs.
- **`bedside show | tail | summary | export | jobs | agents | alerts | ports
  | status | fsck`** report on the stored data, for people and for scripts
  and agents (`--json`, `--csv`).

It also follows the coding agents that run on the host (Claude Code,
Codex, Pi, GitHub Copilot CLI, Antigravity, Grok Build, OpenCode) from the
logs they already write, tracks [agent-coord](https://github.com/theontho/skill-dump)
jobs and the GPU they use, and evaluates alert rules you write. It needs no
root, no provider login and no service beyond its own daemon; its
dependencies are `libc`, `getrandom` and, for the encrypted TCP API,
`snow` and `sha2`.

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

## Install

```sh
brew install theontho/tap/bedside           # macOS and Linux (Homebrew)
cargo install bedside                       # any platform, builds from source
scoop bucket add theontho https://github.com/theontho/scoop-bucket
scoop install bedside                       # Windows (Scoop)
```

Linux also has signed apt, dnf and pacman repositories, and every
[release](https://github.com/theontho/bedside/releases) has archives for
macOS, Linux and Windows, plus `bedside-lite`, a daemon-only build less
than half the size for headless machines. [INSTALL.md](INSTALL.md) has the
commands, building from source, the optional helpers for CPU power on
Linux and all users' processes on macOS, and the Raspberry Pi notes.

## Quick start

```sh
bedside                          # the TUI; samples by itself while no daemon runs
bedside service enable           # run the daemon as a user service (opt-in), so history is kept
bedside status                   # is it running, how much is stored
bedside summary --since 24h      # avg/p5/p50/p95/max, time above thresholds, kWh and cost
bedside export --since 2h --metrics 'cpu,mem.*' --csv
```

In the TUI, `?` shows the keys of the view you are in and the options;
`+`/`-` zoom, `←`/`→` scroll back, `f` opens the fleet view, `j` the jobs,
`a` the agents, `p` hides names for screenshots and `q` quits. Set
`price_per_kwh` in `~/.config/bedside/config.toml` to see cost.

## The views

- **The host view** of one machine: CPU (per core, with the GPU mirrored
  below), memory, disks, network, power, processes, sensors and GPUs, in
  boxes you turn on and off with `1`–`8`. The layout adapts from a wide
  window to a phone-width column or a one-line strip; when the boxes need
  more rows than the window has, the page scrolls. Mouse and touch work.
- **The fleet view** (`f`): every host at once, as cards or as a table
  with one line per host, sorted and filtered as you like, and a period
  view (`e`) of energy, cost and agent tokens per host.
- **The agents view** (`a`): coding-agent sessions with their state
  (working, idle, recent), repository, model, CPU, memory and tokens, and
  the totals of today or the last days.
- **The jobs view** (`j`): agent-coord jobs, what each reserved and what
  it used, GPU included.
- **The alerts list** (`!`) and the **storage page** (`S` in `?`).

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
network needs tokens unless you write `auth = "off"`. The history
collector and programs built on bedside-client can also use `ssh HOST
bedside connect --stdio`, which needs no TCP listener. Daemons can advertise themselves on the local network (`[discovery]`,
`bedside discover`), and one daemon can keep a copy of every host's
history (`[collector]`). TCP connections with a token are always
encrypted, keyed by the same tokens. See [docs/FLEET.md](docs/FLEET.md),
[docs/SECURITY.md](docs/SECURITY.md) and
[docs/COLLECTOR.md](docs/COLLECTOR.md).

## Coding agents and jobs

From the session logs each agent writes, bedside records tokens per minute
(input, output, cache read and write, reasoning) and their cost as series,
keeps a per-day table by agent, model and repository, and tells which
sessions are working and which wait for you. Logs are read incrementally,
only when the system reports them changed, so an idle host costs almost
nothing; credential files are never opened. Cost is what the agent logged
where it logs one, else an estimate from a price table you can override
(`prices.toml`, `bedside prices`); models without a price are marked.

```sh
bedside agents --since 7d --by repo   # tokens and cost per repository (or kind, model, day)
bedside agents --live                 # the sessions running now
bedside jobs --since 7d               # agent-coord jobs: reserved and used cores, memory, GPU, energy
```

See [docs/CODING-AGENTS.md](docs/CODING-AGENTS.md) and
[docs/JOBS.md](docs/JOBS.md). `agents = false` or `jobs = false` in the
config turns either off.

## Alerts

The daemon can watch its own samples and notify you, on the desktop or
through any command (a phone push, a chat message):

```toml
[alerts]
command = 'curl -s -d "$BEDSIDE_ALERT_MESSAGE" ntfy.sh/my-topic'

[alerts.rules]
cpu_busy = "cpu > 90 for 5m clear 80"
disk_full = "fs.*.free% < 10 clear 12"
host_down = "host.*.up < 1 for 2m"
waiting = "agents.waiting for 2m"     # a coding agent has waited 2 minutes for you
gpu_job = "jobs.gpu.done"             # a GPU job ended
```

Nothing is evaluated until you write rules. `bedside alerts` lists the
active and recent ones; `bedside reload` takes changed rules without a
restart. See [docs/ALERTS.md](docs/ALERTS.md).

## Using the data from your own program

`bedside summary --json`, `bedside export --csv` and the other reports
are made to be read by scripts. Programs can also talk to a daemon
directly: [bedside-client](crates/bedside-client/README.md) connects (local
socket, TCP with a token, or SSH), reads the info, live samples with typed
accessors, history, agents, alerts and listening sockets, and explains a
failed connection; [bedside-proto](crates/bedside-proto/README.md) is the
wire protocol alone. Both are on crates.io.
`cargo run --example remote_viewer -p bedside-client -- HOST` prints a
host's CPU, memory and power once a second.

## Footprint

Measured on the machines it was developed on (details in
[the Rust port's DEV-NOTES](https://github.com/theontho/bedside-testlangs/blob/main/testlangs/rust/docs/DEV-NOTES.md#footprint-measured);
[docs/FEATURES.md](docs/FEATURES.md) has the binary sizes and memory of
each feature set):

| | CPU (share of one core) | RSS |
|---|---|---|
| daemon, Linux (Ryzen 5600X + RTX 3090, loaded, job tracking on) | ≈0.15% | 13.4 MB, of which 4.5 MB anonymous |
| daemon, macOS (M1 Pro, 2 s interval) | ≈0.08% | 11.3 MB |
| daemon, Windows 11 (6-core VM on the Ryzen) | ≈0.06% | 8.5 MB working set, of which 2.3 MB private |
| TUI against the daemon, Linux | ≈0.03% | 4.0 MB |
| TUI against the daemon, Windows 11 over ssh | ≈0.04% | 8.7 MB working set |

## Documentation

- [INSTALL.md](INSTALL.md): installing, building, the service, the
  optional helpers.
- [docs/CLI.md](docs/CLI.md): every command, and how agents should use
  them.
- [docs/TUI.md](docs/TUI.md): the views, keys, layout, colours, mouse and
  privacy.
- [docs/METRICS.md](docs/METRICS.md): what is measured on Linux, macOS and
  Windows, and per process.
- [docs/CONFIG.md](docs/CONFIG.md): every configuration key.
- [docs/FLEET.md](docs/FLEET.md): hosts, the fleet view and finding hosts
  on the network; [docs/COLLECTOR.md](docs/COLLECTOR.md): the history
  collector.
- [docs/CODING-AGENTS.md](docs/CODING-AGENTS.md) and
  [docs/JOBS.md](docs/JOBS.md): agent and job tracking.
- [docs/ALERTS.md](docs/ALERTS.md): alert rules and notifications.
- [docs/SECURITY.md](docs/SECURITY.md): the local socket, API tokens,
  encryption and what the TCP API does and does not protect.
- [docs/STORAGE.md](docs/STORAGE.md): tiers, retention, budgets and the
  query cache.
- [docs/FEATURES.md](docs/FEATURES.md): the Cargo features, what a build
  without each one does, their measured cost, and the workspace's crates.
- [docs/FORMAT.md](docs/FORMAT.md) and [docs/PROTOCOL.md](docs/PROTOCOL.md):
  the on-disk format and the daemon's wire protocol.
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
picked after an eleven-language shootout ([docs/SHOOTOUT.md](docs/SHOOTOUT.md)).
The other implementations (Zig, the former reference, and ports to C, C++,
Odin, Go, Nim, Swift, Objective-C, Python and TypeScript), their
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

# vitals-rs

A Rust implementation of [vitals](https://github.com/theontho/vitals), a
small native system monitor for Linux and macOS. It uses the same on-disk
format and the same wire protocol, so either implementation can read the
other's data directory and talk to the other's daemon:

- Chunk files written by one implementation pass the other's `fsck`.
- The two produce identical `summary`, `export` and `jobs` output from the
  same data.
- Re-encoding a Zig chunk in Rust gives the same bytes.
- Each TUI works against the other's daemon.

The parity target is vitals `main` (December 2026, after the zig-fixes,
zig-panels and zig-mouse merges): the collectors, the process and sensors
boxes, the btop-style and fleet views, mouse and touch, the host cache,
auto-reconnect and the privacy levels are all ported, and `--dump WxH`
renders the same text as the Zig TUI for the same data. See
[docs/COMPARISON.md](docs/COMPARISON.md#feature-gap).

It has three parts:

- **`vitals-rs daemon`** samples the machine every second (every 2 s on
  macOS) and stores the samples in a compact columnar time-series store:
  - raw data for 30 days, 1-minute rollups for 2 years, 15-minute rollups
    for 10 years;
  - a write-ahead log, so a crash loses at most 5 s;
  - a read-only API on a Unix socket and optional TCP listeners.
- **`vitals-rs`** is a terminal UI:
  - a btop-style view (the default) or the classic one, themed from your
    btop setup;
  - it uses the local daemon, a remote one, or samples by itself, and
    reconnects on its own;
  - process and sensors boxes, clicks, the wheel and touch swipes;
  - a fleet view with every host at once;
  - history zoom (live/1h/1d/1w/1mo) with scrollback;
  - a per-job view;
  - a power and cost line.
- **`vitals-rs summary | jobs | export | status | fsck | import-host-telemetry`**
  report on the stored data.

What it measures:

- **Linux:**
  - from `/proc` and `/sys`: CPU, per-core load, frequency and
    temperatures, load averages, pressure (PSI), memory (used, kernel,
    cache, available), swap, zram, ZFS ARC, disk and network I/O and
    totals, filesystem space;
  - NVIDIA GPUs through NVML (loaded with dlopen at run time);
  - AMD `gpu_metrics`;
  - CPU package power from RAPL, through the existing `vitals-rapl`
    helper;
  - per-cgroup [agent-coord](https://github.com/theontho/skill-dump) job
    tracking, with apportioned energy.
- **macOS:** from Mach, IOKit, IOReport, IOHID and the SMC, all without
  sudo: CPU, E/P clusters, memory (app, wired, compressed, cached, free),
  disks and filesystem space, network, CPU/GPU/ANE/DRAM power, whole-system
  and display power, GPU utilization and memory, temperatures, battery and
  thermal pressure.

Optionally it polls a Shelly or Tasmota smart plug for power measured at
the wall.

## Side by side with vitals (Zig)

vitals-rs defaults to its own paths and port, so the two daemons can run on
the same machine without conflict:

| | vitals (Zig) | vitals-rs |
|---|---|---|
| binary | `vitals` | `vitals-rs` |
| config | `~/.config/vitals/config.toml` | `~/.config/vitals-rs/config.toml` |
| data | `~/.local/state/vitals` | `~/.local/state/vitals-rs` |
| socket | `$XDG_RUNTIME_DIR/vitals.sock` | `$XDG_RUNTIME_DIR/vitals-rs.sock` |
| TCP (`[api] listen`) | 7777 | 7778 (default port for host addresses without one) |

To use one implementation's client against the other's daemon, pass
`--socket` or `--host`. The daemon adds `impl=vitals-rs` to its info reply;
the protocol says clients ignore unknown keys.

## Install

Requires Rust 1.88 or newer. Development uses 1.96.1.

```sh
cargo build --release
install -m 0755 target/release/vitals-rs ~/.local/bin/vitals-rs
cargo test                       # unit tests
```

Dependencies:

- `libc`, for system calls;
- `lzma-rs`, the xz decoder for `import-host-telemetry`.

Everything else is written by hand, including CRC32, JSON, the terminal UI,
the plug's HTTP client and the macOS framework bindings.
[docs/DEV-NOTES.md](docs/DEV-NOTES.md) explains why.

### CPU power on Linux (optional)

vitals-rs uses the **same** `vitals-rapl` helper as vitals, with the same
pipe protocol. It looks for the helper next to its own binary, then in
`/usr/local/bin`. If vitals is installed, nothing more is needed. If not,
build the helper from the vitals repository and install it as that README
describes.

### Running the daemon as a user service

These examples are not installed for you.

Linux, `~/.config/systemd/user/vitals-rs.service`:

```ini
[Unit]
Description=vitals-rs system stats daemon
After=network-online.target
[Service]
ExecStart=%h/.local/bin/vitals-rs daemon
Restart=always
RestartSec=5
Nice=5
CPUWeight=20
IOWeight=10
[Install]
WantedBy=default.target
```

Then run `systemctl --user daemon-reload && systemctl --user enable --now vitals-rs`.

macOS, `~/Library/LaunchAgents/com.theontho.vitals-rs.plist`:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>com.theontho.vitals-rs</string>
  <key>ProgramArguments</key><array>
    <string>/Users/YOU/.local/bin/vitals-rs</string><string>daemon</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ProcessType</key><string>Standard</string>
  <key>StandardErrorPath</key><string>/Users/YOU/Library/Logs/vitals-rs.log</string>
</dict></plist>
```

Then run `launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.theontho.vitals-rs.plist`.

Only one daemon can use a data directory at a time; `<data>/lock` enforces
this. For tests, use `--data DIR --socket PATH`.

## Usage

```
vitals-rs [--host NAME|ADDR]                 TUI (local daemon by default)
          [--style btop|classic] [--fleet] [--privacy 1|2] [--no-mouse]
          [--dump WxH | --dump-ansi WxH] [--zoom N] [--jobs]
          [--keys STR] [--scroll N]          one frame as text (with colours), then exit
vitals-rs --version
vitals-rs daemon [--data DIR] [--socket P]   collector + read-only API
vitals-rs status                             daemon, storage use per tier, projection
vitals-rs summary --since 7d [--json]        avg/p5/p50/p95/max, time above thresholds,
                                             kWh, cost, idle floor and its yearly cost
vitals-rs jobs [--since 7d] [--by label|as|repo] [--json]
vitals-rs export --since 2h [--until T] [--step 1m] [--metrics a,b] [--wall] --csv
vitals-rs fsck                               verify every chunk (CRC and decode)
vitals-rs import-host-telemetry DIR          import the older Python collector's archives
```

Every command also accepts `--config PATH`, `--data DIR` and `--socket PATH`.

`--since` accepts `30m`, `12h`, `7d`, `2w`, `3mo`, `1y`, or a local time such
as `2026-12-01` or `2026-12-01 08:00`.

Unknown options are rejected. The TUI needs a terminal; without one, use
`--dump WxH`.

TUI keys:

| Key | Action |
|---|---|
| `q` | quit |
| `tab` / `shift-tab`, or `1`–`9` | switch host (in the fleet view, `1`–`9` opens that host) |
| `+` / `z` | zoom in |
| `-` / `Z` | zoom out (live → 1h → 1d → 1w → 1mo) |
| `←` / `→`, or `h` / `l` | scroll back and forth |
| `L` / `g` | back to live |
| `b` | switch between the btop-style and the classic view |
| `s` | one scale for download and upload (btop view) |
| `j` | jobs view |
| `f` | fleet view |
| `p` | privacy level for screenshots |
| `r` | reconnect now |
| `c` `m` `d` `n` `e` | sort the process box by CPU, memory, disk, network or energy (only the keys the host offers) |
| `↑` `↓` `PgUp` `PgDn` | scroll the process list while it is on screen, else a page taller than the window |
| `Home` `End`, `shift-↑` `shift-↓`, `shift-PgUp` `shift-PgDn` | scroll the page |
| `o` | show or hide the process and sensors boxes |

A narrow window too short for every box (a phone in portrait, a short
split) gets a page taller than the window instead of dropping or squeezing
boxes; the footer shows `▲ N rows` / `▼ N rows`. At either end of the
process list, `↑`/`↓` go on to scroll the page.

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

### btop-style view

The default view is modelled on [btop](https://github.com/aristocratos/btop).
It keeps vitals' own panels and adds a process box and a sensors box. `b` switches to the
classic layout; so do `--style classic` and `style = "classic"` in the
config.

- **cpu:** a braille graph of total CPU. On hosts with any GPU (discrete,
  Apple, or an APU's Radeon), the GPU total is mirrored below it; on other
  hosts, the CPU is. A centred info box holds:
  - the CPU row and per-core rows with history and %, plus temperatures
    where the host reports them per core;
  - load, GPU rows and the GPU detail line (NVIDIA clock and throttle
    reason, power against the limit, AMD shared memory);
  - E/P averages and the busiest core.

  The top border shows the host, clock, total power, battery and the sample
  interval.
- **mem:** a stacked bar and a stacked braille graph. macOS kinds are
  app/wired/comp/cache, Linux ones used/kernel/zram/cache, plus free and
  available. `mem_graphs = "split"` gives one graph per kind.
- **disks:** I/O rates, an `IO%` sparkline and Used/Free meters per
  filesystem, plus swap and disks without a filesystem.
- **net:** download above the centre line and upload below it, with a rates
  box.
- **power:** as in the classic view.
- **proc:** the top processes with pid, program and command line, user,
  CPU %, memory, disk and network rates and watts (measured on macOS, an
  estimate from CPU share of package power on Linux). Narrow boxes drop
  user, network, disk, energy and pid, never the sort column. The bottom
  border shows the position and how many processes could not be read.
- **sensors:** every temperature, fan, voltage, current and power reading,
  grouped and flowing down columns; when not all fit, each group shows its
  hottest readings and a "+N" count.

Wide terminals (150+ columns) put the processes on the right at full height
and the sensors beside power; medium ones (100–149) show them only after
`o`, in the net and disks areas; stacks and strips add them after the other
boxes. They appear only for daemons that advertise them (`procs=` and
`sensors=1` in the info reply), and are requested only while on screen.

The layout depends only on the terminal size, so values never move a box:

- under 24 rows the boxes sit side by side (a bottom pane);
- under 6 rows it becomes unboxed lines;
- narrow panes stack the boxes, down to 16 columns;
- under 40 columns each box keeps only its top rule.

Colours and options come from your btop setup: `color_theme` in
`~/.config/btop/btop.conf`, looked up in `~/.config/btop/themes/`,
`/usr/share`, `/usr/local/share` and `/opt/homebrew/share/btop/themes/`.
`theme_background`, `rounded_corners`, `cpu_single_graph`,
`cpu_invert_lower`, `show_coretemp`, `show_cpu_freq`, `show_battery`,
`show_uptime`, `net_sync`, `swap_disk` and `show_io_stat` are read too.
`btop_theme = "name or path"` in the config overrides the theme. Colours
are 24-bit when `COLORTERM` is `truecolor` or `24bit`; otherwise the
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

### Privacy for screenshots

`p` cycles the privacy level; `--privacy 1|2` sets it at start, and the
footer shows it.

- **Level 1** hides host names and IP addresses: hosts become `host 1`,
  `host 2` … by tab order, in every view and in status messages.
  The process box drops its user column and command lines.
- **Level 2** also hides CPU and GPU models, network interface names,
  disk and volume names (`disk1`, `vol1`), program names (`process 3`) and
  sensor labels (`cpu 2`).

Job labels are not masked.

## Configuration

`~/.config/vitals-rs/config.toml` uses the same keys as vitals. Every key is
optional:

```toml
price_per_kwh = 0.55          # enables cost figures
currency = "$"
baseline_watts = 30           # unmeasured parts, for the wall estimate
psu_efficiency = 0.9
style = "btop"                # TUI look: "btop" (default) or "classic"
mouse = true                  # TUI clicks, wheel and swipes (false: the terminal keeps its selection)
mem_graphs = "merged"         # btop memory box: "merged" or "split"
btop_theme = ""               # btop view theme name or path ("" = btop.conf's)

[retention]                   # days, or 30d / 2y
raw = 30
1m = 730
15m = 3650

[cache]
ttl = "15m"                   # TUI: how long a host you tab away from keeps its data

[api]
listen = ["100.64.0.1:7778"]  # read-only TCP API; retried every 30 s until it binds
proc_args = "local"           # process command lines: "local" (Unix socket only), "all", "none"

[hosts]                       # for the TUI (tab / 1-9) and --host
gpu-box = "100.64.0.2:7778"

[plug]                        # optional smart plug -> p.wall
type = "shelly"               # shelly | shelly1 | tasmota
url = "http://192.0.2.10"
```

## Documentation

- On-disk format and wire protocol: [FORMAT.md](https://github.com/theontho/vitals/blob/main/docs/FORMAT.md)
  and [PROTOCOL.md](https://github.com/theontho/vitals/blob/main/docs/PROTOCOL.md)
  in the vitals repository. Both implementations follow them.
- [docs/DEV-NOTES.md](docs/DEV-NOTES.md): build times, code size, tests,
  footprint, storage size, dependencies and bugs.
- [docs/COMPARISON.md](docs/COMPARISON.md): Zig vs Rust.

## License

MIT

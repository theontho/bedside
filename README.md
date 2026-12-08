# vitals

![vitals in ten pane sizes at once: btop style, classic style and fleet views, from a full window down to a phone-width column, a narrow sidebar and a bottom strip](docs/screenshot.png)

A small native system monitor for Linux and macOS, written in Zig with no
third-party dependencies. It has three parts:

- **`vitals daemon`** samples the machine every second (every 2 s on macOS)
  and stores samples in a compact columnar time-series store. It keeps raw
  data for 30 days, 1-minute rollups for 2 years and 15-minute rollups for 10
  years, and serves a read-only API.
- **`vitals`** is a terminal UI. It reads from the local daemon or a remote
  one, and falls back to sampling by itself. It has history zoom
  (live/1h/1d/1w/1mo) with scrollback, a per-job view, and a power and cost
  line.
- **`vitals summary | jobs | export | status | fsck`** report on the stored
  data.

On Linux it also tracks [agent-coord](https://github.com/theontho/skill-dump)
jobs per cgroup: CPU, memory, IO, pressure, GPU memory and utilization, and
apportioned energy. It compares what each job reserved with what it used.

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
- CPU: total, per core, and the user/system/iowait/nice split; 1/5/15-minute
  load; mean frequency and per-core temperatures (Intel coretemp) every 5 s;
  PSI pressure.
- Memory split like macOS: app, wired (unreclaimable kernel memory:
  SUnreclaim, kernel stacks, page tables, per-CPU), compressed (zram), cache
  and free; swap and zram; ZFS ARC.
- Devices: disk I/O (read/write rate, busy %), space per filesystem
  (`fs.<label>.used/size`, one entry per device, ZFS pool or APFS container,
  with the disks underneath it), and network rates and totals since boot. Tailscale is reported separately; virtual
  interfaces are skipped.
- Temperatures.
- NVIDIA GPUs through NVML, loaded with dlopen: utilization, memory, power,
  clocks, throttle reasons, per-process VRAM and SM use.
- AMD GPUs and APUs from `gpu_metrics`, including the APU CPU/SoC/GFX power
  split.
- CPU package power from RAPL, via the `vitals-rapl` helper.
- Process count and coding-agent process counts.
- Every hwmon sensor (temperatures, fans, voltages, currents, power) for the
  sensors box; chassis fans (`fan.N`), the hottest motherboard sensor
  (`t.board`) and battery power (`batt.w`) are also stored.

**macOS** (every 2 s, no sudo):
- CPU per core with efficiency/performance cluster averages; 1/5/15-minute
  load.
- Memory as Activity Monitor computes it, split into app, wired, compressed,
  cached files and free, and swap.
- Wi-Fi, Ethernet and Tailscale traffic, separately, with totals since boot.
- Disks.
- From IOReport: CPU, GPU, ANE and DRAM power, and GPU utilization.
- GPU unified memory in use and allocated (`AGXAccelerator` PerformanceStatistics).
- From the SMC (no sudo): whole-system power (`PSTR`, every sample) and
  built-in display power (`PDBR`/`PBwo`).
- Whole-machine power from the battery controller when the SMC is unavailable.
- Temperatures (IOHID sensors), thermal pressure, battery and AC state.
- Fans (`fan.N`) and battery power (`batt.w`, + charging / − discharging);
  for the sensors box every SMC temperature, power, voltage and current key
  and the battery's health, cycles, charge rate, time remaining and adapter
  watts.

**Processes** (both, on request only): the process box asks the daemon for
the top processes by CPU, memory, disk I/O, network (macOS) or energy; the
daemon reads them only while some client is asking (10 s after the last
request) and stores nothing. What each system can measure without root:

| sort key | Linux | macOS |
|----------|-------|-------|
| CPU % | every process (`/proc/<pid>/stat`) | own user's processes (`proc_pid_rusage`); others are counted as not readable |
| memory | every process (resident, `statm`) | own user's (physical footprint) |
| disk read/write | own user's (`/proc/<pid>/io` needs ptrace access) | own user's (`ri_diskio_*`) |
| network | n/a: Linux has no per-process byte counters without eBPF/root | every process, from one `nettop -L 1` run every 5 s, only while sorted by net |
| energy | estimate: CPU-time share × CPU package power (RAPL or APU), shown as `W est` | measured by the kernel (`ri_energy_nj`) for own user's processes |

Nothing spawns a process per sample. Optionally, a Shelly or Tasmota smart
plug gives power measured at the wall.

## Install

Requires Zig **0.17.1** (pinned in `mise.toml` and `build.zig.zon`).

```sh
mise install                      # or install zig 0.17.1 another way
zig build -Drelease               # ReleaseSafe; binaries in zig-out/bin
install -m 0755 zig-out/bin/vitals ~/.local/bin/
zig build test                    # unit tests
```

`zig build release` cross-compiles the Linux x86_64 binaries into
`zig-out/release/x86_64-linux`. Build the macOS binary natively on a Mac,
because it links the system IOKit and CoreFoundation frameworks.

### CPU power on Linux (optional)

Since 2020 the RAPL energy counters are readable by root only. `vitals-rapl`
is a tiny helper: it opens the counters, drops every capability, sets
`no_new_privs` and then only answers "read the counter" requests over a pipe
(protocol in [docs/PROTOCOL.md](docs/PROTOCOL.md#vitals-rapl-helper-protocol)).
Install it once:

```sh
sudo install -m 0755 zig-out/bin/vitals-rapl /usr/local/bin/vitals-rapl
sudo setcap cap_dac_read_search=ep /usr/local/bin/vitals-rapl
```

The daemon looks for the helper next to its own binary, then in
`/usr/local/bin`. Without the helper, power figures cover the GPUs only.

### Running the daemon

Run `vitals daemon` under your service manager. Two examples (not installed
by vitals):

```ini
# ~/.config/systemd/user/vitals.service
[Unit]
Description=vitals system stats daemon
[Service]
ExecStart=%h/.local/bin/vitals daemon
Restart=on-failure
Nice=5
[Install]
WantedBy=default.target
```

On macOS, use a LaunchAgent whose `ProgramArguments` is
`[".../vitals", "daemon"]` and has `KeepAlive` set.

Only one daemon can use a data directory at a time (it is guarded by
`<data>/lock`). For tests, use `--data DIR --socket PATH`.

## Usage

```
vitals [--host NAME|ADDR]                 TUI (local daemon by default)
vitals daemon [--data DIR] [--socket P]   collector + read-only API
vitals status                             daemon, storage use per tier, projection
vitals summary --since 7d [--json]        avg/p5/p50/p95/max, time above thresholds,
                                          kWh, cost, idle floor and its yearly cost
vitals jobs [--since 7d] [--by label|as|repo] [--json]
                                          reserved vs used cores, memory, GPU, energy
vitals export --since 2h [--until T] [--step 1m] [--metrics a,b] [--wall] --csv
vitals fsck                               verify every chunk (CRC and decode)
```

`--since` accepts `30m`, `12h`, `7d`, `2w`, `3mo`, `1y` or a local time
(`2026-12-01` or `2026-12-01 08:00`). `summary`, `jobs` and `export` use the
daemon, so the current hour is included. They also take `--host`. Without a
daemon they read the chunk files directly.

TUI keys: `q` quit · `tab`/`shift-tab` or `1`–`9` switch host · `-`/`+`
(or `Z`/`z`) zoom out/in: live ↔ 1h ↔ 1d ↔ 1w ↔ 1mo · `←`/`→` (`h`/`l`) scroll back
and forth · `L`/`g` back to live · `b` switch between the classic and the
btop-style view · `s` one scale for download and upload (btop view) · `j`
jobs view · `f` fleet view · `r` reconnect. With the process box on screen:
`c`/`m`/`d`/`n`/`e` sort by CPU, memory, disk, network or energy (only the
keys the host supports are shown in the box's border and respond), `↑`/`↓`
and `PgUp`/`PgDn` scroll; `o` shows or hides the process and sensors boxes.

A narrow window too short for every box (a phone in portrait, a short
split) gets a page taller than the window instead of dropping or squeezing
boxes: the footer then shows `▲ N rows` / `▼ N rows`, and `Home`/`End`,
`shift-↑`/`shift-↓`, `shift-PgUp`/`shift-PgDn`, the wheel or a swipe scroll
it. `↑`/`↓` and `PgUp`/`PgDn` scroll the process list while its box is on
screen (and the page at either end of the list), the page otherwise. When
everything fits nothing changes.

### Mouse and touch

The TUI turns on mouse reporting (SGR, xterm modes 1000/1002/1006) and
turns it off again on every exit, on `^Z` (back on with `fg`), on
`SIGTERM`/`SIGINT`/`SIGHUP` and on a crash. Every click target is something
on screen with a key:

- the wheel, a phone terminal's swipe (sent as wheel steps) or a drag with
  the left button scrolls: the fleet by card rows, the host view's page by
  3 rows, the process list when the pointer is over it;
- a click on a fleet card opens that host (as its number key; also hosts
  past 9);
- a click on a sort key in the process box's border sorts by it;
- a click on a footer hint that names a key acts as that key: `b`, `s`,
  `o`, `+`, `-`, `←`, `→`, `tab host`, `j jobs` (`j back` in the jobs view),
  `p privacy`, `f host view`, and the `▲`/`▼` counts (a page up or down).
  `q quits` is not a click target.

A click acts on release, where it was pressed; a press that moves is a
drag. Mouse reporting stops the terminal's own text selection: hold `Shift`
to select in most terminals (`Option` in iTerm2), or start with
`--no-mouse` (config `mouse = false`). Without mouse reporting, terminals
that turn the wheel into arrow keys in full-screen programs (xterm mode
1007, on by default in Rex) scroll through the same `↑`/`↓` keys.

### On a phone

<p>
<img src="docs/phone.png" width="260" alt="vitals on a phone in portrait: the host page, its boxes stacked into one column">
<img src="docs/phone-fleet.png" width="260" alt="the fleet view on a phone: one card per host">
<img src="docs/phone-scrolled.png" width="260" alt="the host page swiped down to memory, disks, network, power, processes and sensors">
</p>

From a phone, run the TUI in a terminal app over ssh (or open a Rex
session from the Rex phone app, e.g. one made by
`tools/showcase.sh --phone`). In portrait the host page stacks its boxes
into one column and becomes a page taller than the screen: swipe to scroll
it, tap a footer hint to act on it, and tap a fleet card to open that host.
The images here are renders, not photos of a phone: the real
`vitals-zig --privacy 2` in a 48×56 terminal (about what a 6.1" phone
shows in portrait at a 13 pt monospace font), captured from tmux and drawn
with xterm.js in a plain phone-shaped frame by `tools/shoot-phone.sh`: the
host page, the fleet view (`--fleet`) and the host page after a few swipes
down. A screenshot from a real phone can replace docs/phone.png as is.

### Fleet view

`f` (or `vitals --fleet`) shows every host in `[hosts]` at once, one box
each: CPU, GPU and RAM meters with short histories, a CPU graph (GPU
mirrored below) when there is room, power in the border, and network,
busiest disk, hottest sensor and load on one line. It opens its own
connection to each daemon while shown, retries unreachable hosts with the
same backoff as the main view, and fills the graphs with the last few
minutes on connect. A host listed twice (the local socket and its tailnet
address) is shown once, as its first entry in `[hosts]`. `1`–`9` (or a click on its card) opens that host in
the normal view; `f` goes back. With more hosts than fit (each card keeps at
least 5 rows: CPU, RAM and the info line) the view scrolls by card rows
with `↑`/`↓`, `PgUp`/`PgDn`, `Home`/`End`, the wheel or a swipe, and the
footer counts the hosts above and below (`▲ 3 more · ▼ 12 more`). It
shows up to 256 hosts; more are counted in the footer. `--dump WxH
--fleet` renders it as text.

`--dump` takes `--scroll N` (card rows in the fleet view, rows of a host
view page) and `--keys`, which also takes mouse reports, e.g.
`--keys $'\e[<65;10;5M'` for one wheel step down at column 10, row 5.

### Privacy for screenshots

`p` cycles the privacy level (also `--privacy 1|2`); the footer shows it.
Level 1 hides host names and IP addresses: hosts become `host 1`, `host 2`
… by tab order, in every view including fleet and status messages; the
process box drops its user column and command lines. Level 2 also hides
hardware and OS identity: CPU and GPU models, network interface names,
disk/volume names (`disk1`, `vol1`), program names (`process 3`) and sensor
labels (`cpu 2`). Job labels in the jobs view are not masked.

### btop-style view

The default view is modelled on [btop](https://github.com/aristocratos/btop),
keeping vitals' own panels and adding a sensors box. The original
layout is still there: `b` toggles it, or start with `--style classic` or
`style = "classic"` in the config. It adapts to the pane it is in: under 24
rows the boxes sit side by side in one row (a bottom pane, the footer goes
under 12 rows), under 6 rows it becomes unboxed CPU/RAM/GPU lines, and
narrow panes stack the boxes (a sidebar works down to 16 columns; under
40 columns each box keeps only its top rule and title, no sides or bottom). Linux
memory is labelled used/kernel/zram/cache/free/avail, macOS app/wired/
comp/cache/free. The btop view has:

- **cpu**: braille graph of total CPU, with the GPU total mirrored below
  (`total ▲▼ gpu-totals`) on hosts with any GPU (discrete, Apple, or an
  APU's integrated Radeon), or the CPU mirrored on hosts without one; a centred info box with the CPU row (meter,
  temperature history, °C, W), per-core rows in columns with history and
  % (and temperature where the host reports it per core), load and GPU
  rows, E/P averages and the busiest core. The top border holds the host,
  clock, total power, battery and the sample interval (`2s`, or `zoom 1h`
  when zoomed). Unlike btop, boxes carry no hotkey numbers and the interval
  has no -/+ marks: here +/- zoom the history, and no key selects a box.
  `s` in the net box's `sync` tag is a real key (one scale for both
  directions).
- **mem**: one stacked bar and one stacked braille graph of app, wired,
  compressed and cache (`mem_graphs = "split"` for a graph per kind).
- **disks**: per filesystem the I/O rates and size, an `IO%` sparkline of
  the disks underneath, and Used/Free meters as room allows; swap, and
  disks without a filesystem.
- **net**: download up and upload down around the centre with auto scale
  (`s` syncs the two scales), and a rates box with rate, top and total.
- the GPU is part of the **cpu** box: its total below the CPU graph, a GPU
  row (meter, %, history, memory, temperature, watts) and, when there is
  room, a detail line (NVIDIA clock and throttle reason, power against the
  limit, AMD shared memory). The **power** box is as in the classic view.
- **proc**: the top processes with pid, program and command line, user,
  CPU %, memory, disk and network rates and watts; columns the host cannot
  measure are left out, and narrow boxes drop user, network, disk, energy
  and pid (never the sort column). The top border holds the sort keys the
  host supports, the bottom one the scroll position and how many processes
  could not be read (other users' on macOS).
- **sensors**: every temperature, fan, voltage, current and power reading,
  grouped (cpu, gpu, soc, memory, drives, battery, fans, board, power, other,
  voltage, current) and flowing down columns. When not everything fits each
  group shows its hottest readings and how many more it has; when even that
  does not fit, one line per group with its hottest value.

Where they go: wide terminals (150+ columns) put processes on the right at
full height and sensors beside power; medium ones (100–149) keep the usual
boxes and `o` swaps processes into the net area and sensors into the disks
area; narrow stacks and strips add them after the other boxes when there is
room. `o` turns them off where they are on by default. They appear only for
daemons that offer them (older daemons are never asked), and are requested
only while on screen: processes every sample interval (at least 2 s; 4 s
on hosts with more than about 1,000 processes, where a scan costs twice as
much), sensors every 5 s.

The layout adapts (CPU across the top, then memory/disks/network, then
GPU/power; or everything stacked when narrow) and depends only on the
terminal size, which boxes the host has and `o`, so values never move it.

Colours and a few options come from your btop setup: `color_theme` in
`~/.config/btop/btop.conf` (looked up in `~/.config/btop/themes/`, then
`/usr/share`, `/usr/local/share` and `/opt/homebrew/share/btop/themes/`;
`Default` is btop's built-in palette), and `theme_background`,
`rounded_corners`, `cpu_single_graph`, `cpu_invert_lower`, `show_coretemp`,
`show_cpu_freq`, `show_battery`, `show_uptime`, `net_sync`, `swap_disk` and
`show_io_stat`. `btop_theme = "name or path"` in the vitals config picks a
theme regardless of btop.conf. The theme is the viewing machine's, also for
remote hosts. Graphs colour each row by its height on the theme's gradient
(cpu, download, upload), mini graphs and meters by value along their length;
memory kinds use used (app), available (wired), a used/cached blend
(compressed) and cached (cache). Without btop installed the default palette
is used. Colours use 24-bit SGR when `COLORTERM` is `truecolor` or `24bit`,
else the 256-colour palette. The btop view draws at any size down to
16×2 (see the layouts above); only `--style classic` or `b` selects classic.

## Configuration

`~/.config/vitals/config.toml` (every key is optional):

```toml
price_per_kwh = 0.55          # enables cost figures
currency = "$"
baseline_watts = 30           # added to measured parts for the wall estimate
psu_efficiency = 0.9
interval = 1                  # seconds (macOS default 2)
style = "btop"                # TUI look: "btop" (default) or "classic"
mouse = true                  # TUI clicks, wheel and swipes (false: --no-mouse)
mem_graphs = "merged"         # btop memory box: "merged" (stacked) or "split"
btop_theme = ""               # btop view theme name or path ("" = btop.conf's)
data_dir = "~/.local/state/vitals"

[retention]                   # bare numbers are days; 30d, 2y, ... also work
raw = 30
"1m" = "2y"
"15m" = "10y"
jobs = 180

[cache]
ttl = "15m"                   # TUI: a host you tab away from keeps its graphs
                              # and values this long; returning only fetches the gap

[api]
listen = ["100.x.y.z:7777"]   # read-only TCP listeners, e.g. on the tailnet address
proc_args = "local"           # process command lines: "local" (Unix socket only), "all", "none"

[hosts]                       # TUI tab / number keys, and --host NAME
gpu-box = "100.x.y.z:7777"
nas = "nas.example.ts.net:7777"

[plug]                        # optional smart plug -> p.wall
type = "shelly"               # shelly (Gen2+/Plus, falls back to Gen1) or tasmota
url = "http://192.0.2.10"
interval = 2
```

The TCP API is read-only and unauthenticated. Bind it to a private
interface, such as a Tailscale address, not to `0.0.0.0` on an untrusted
network.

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

Measured sizes, CPU and memory use, and the reasoning behind the encoding
(including why there is no general-purpose compressor) are in
[docs/DEV-NOTES.md](docs/DEV-NOTES.md).

## Footprint

Measured on the machines it was developed on (details in DEV-NOTES):

| | CPU (share of one core) | RSS |
|---|---|---|
| daemon, Linux (Ryzen 5600X + RTX 3090, heavily loaded) | ≈0.09% (0.13% with job tracking) | 12.8 MB, of which 4.5 MB anonymous |
| daemon, macOS (M1 Pro, 2 s interval) | ≈0.17% | 11.3 MB |
| TUI against the daemon, Linux | ≈0.03% | 3.1 MB |
| TUI sampling by itself, Linux | ≈0.27% | 29 MB (NVML loaded in-process) |

## Implementations

One repo holds every version while they are compared; one language will
be kept. They share the on-disk format and wire protocol (docs/), so any
TUI reads any daemon and the daemons can take over each other's data.
Each port defaults to its own config (`~/.config/vitals-<impl>/config.toml`),
data (`~/.local/state/vitals-<impl>`) and socket
(`$XDG_RUNTIME_DIR/vitals-<impl>.sock`, else `sock` in the data dir), so its
TUI and CLI exercise its own daemon; the Zig binary keeps `~/.config/vitals`
and `~/.local/state/vitals`.

| dir | language | binary | build |
|---|---|---|---|
| `src/` (root) | Zig | `vitals-zig` | `zig build -Drelease` |
| `rust/` | Rust | `vitals-rs` | `cd rust && cargo build --release` |
| `odin/` | Odin | `vitals-odin` | `cd odin && ./build.sh` |
| `c/` | C | `vitals-c` | `cd c && make` |
| `cpp/` | C++ | `vitals-cpp` | `cd cpp && make -j4` |
| `nim/` | Nim | `vitals-nim` | `cd nim && ./build.sh` |
| `objc/` | Objective-C | `vitals-objc` | see objc/README.md (GNUstep on Linux) |
| `swift/` | Swift | `vitals-swift` | `cd swift && swift build -c release` |
| `ts/` | TypeScript (Bun) | `vitals-ts` | see ts/README.md |
| `go/` | Go | `vitals-go` | `cd go && go build -o build/vitals-go ./cmd/vitals-go` |
| `python/` | Python (port; stdlib only) | `vitals-py` | none (`cd python && ./install.sh`) |
| `python/original/` | Python (the original, no daemon) | `vitals` | none |

Each port's README and docs/COMPARISON.md describe its build, install and
how it compares (size, CPU/RAM, safety, bugs found in the others).
docs/SHOOTOUT.md is the measured comparison of all eleven: idle and TUI
cost, latency, build time, size, parity, safety and development effort,
with a summary of which to keep.

To watch them side by side, `tools/wall.sh` opens every port's TUI in one
Rex tab, a 4×3 grid of equal panes, with
`tools/wall-mon.py` in the twelfth pane showing each TUI's and daemon's CPU
(over the last 5 s and since it started) and memory. `tools/wall.sh HOST`
opens them in a Rex session on HOST (a host from `rex hosts`, e.g. lin-gpu); `WALL_ARGS="--fleet" tools/wall.sh`
passes arguments to every TUI. The monitor also runs alone in any terminal:
`python3 tools/wall-mon.py`.

`tools/showcase.sh` shows how one TUI adapts to its pane: a Rex tab
"vitals showcase" with ten panes of deliberately different sizes and
views, each labelled with what it shows: a large btop style view, a
classic style view, the fleet view, a small btop style and a small classic
style pane, a tiny pane (unboxed CPU/RAM/GPU lines), a four-row fleet, a
phone-shaped portrait pane, a narrow sidebar and a short strip across
the bottom. Every pane runs with `--privacy 2`, so the tab can be
screenshotted as is. `VITALS=vitals-rs tools/showcase.sh` shows another
port; `tools/showcase.sh HOST` opens it in a Rex session on HOST.
`tools/showcase.sh --phone [HOST]` opens a Rex session "vitals phone" for
the Rex phone app (or any client) instead: tabs `vitals`, `fleet` and
`classic`, one full-screen pane each, sized by whichever client shows them.

## History

`python/original/vitals` is the original single-file Python monitor this
project started from, kept unchanged for comparison (see
python/original/README.md). It moved there from `python/vitals` when
`python/` became the full Python port (`vitals-py`: daemon, store, CLI and
TUI, standard library only; see python/README.md).

## License

MIT, see [LICENSE](LICENSE).

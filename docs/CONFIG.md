# Configuration reference

bedside reads one file, `~/.config/bedside/config.toml`
(`$XDG_CONFIG_HOME/bedside/config.toml` when that is set; on Windows
`%APPDATA%\bedside\config.toml`). `--config PATH` names another one. A
missing default file means the defaults; a missing `--config` file is an
error.

Every key is optional. The file is a small TOML subset: `[section]`,
`key = value` with numbers, `"strings"` or `'strings'`, `true`/`false`,
`["string", ...]` arrays, inline tables in `[hosts]`, and `#` comments. A
number that is not finite or is outside the key's range (such as
`scan_seconds = nan` or `psu_efficiency = 90`) is an error naming the line,
and so is a bad duration, size or rule. Unknown keys are ignored. `~/` at
the start of a path is your home directory (on Windows your profile
folder). Durations are written `30s`, `15m`, `12h`, `7d`; retentions also
take `2y` or a bare number of days; sizes take `500M`, `2G`, `800k`
(binary units) or a bare number of MB.

A setting that turns on a feature the build leaves out (docs/FEATURES.md)
is not an error: bedside prints a warning and the feature stays off.

The tests check that every key the parser reads is listed here
(`config::tests::every_config_key_is_documented`).

## Top level

```toml
price_per_kwh = 0.55          # enables cost figures (none by default)
currency = "$"
baseline_watts = 30           # unmeasured parts, added for the wall estimate
psu_efficiency = 0.9          # 0.1 to 1.0; the wall estimate divides by it
interval = 1                  # seconds between samples, 1 to 3600, or 0.1 0.125 0.2 0.25 0.5 (default 1, 2 on macOS)
fsync_seconds = 5             # how often the write-ahead log is synced, 1 to 86400
data_dir = "~/.local/state/bedside"
agents = true                 # coding-agent tracking (false: off)
jobs = true                   # agent-coord job tracking (false: off)
agent_coord_dir = "~/.local/state/agent-coord"
cgroup_root = "/sys/fs/cgroup/user.slice/user-1000.slice/user@1000.service"
style = "btop"                # TUI look; "classic" was removed and shows btop with a warning
mouse = true                  # TUI clicks, wheel and swipes (false: the terminal keeps its selection)
mem_graphs = "merged"         # btop memory box: "merged" or "split" (one graph per kind)
```

| Key | Default | Meaning |
|---|---|---|
| `price_per_kwh` | unset | Price of energy; with it `summary`, the power box and the fleet's period view show cost |
| `currency` | `"$"` | Prefix of every cost figure |
| `baseline_watts` | 30 | Watts of parts nothing measures (board, disks, fans), added for the wall estimate when no plug or whole-system sensor is there |
| `psu_efficiency` | 0.9 | The power supply's efficiency; the wall estimate divides by it |
| `interval` | 1 (2 on macOS) | Seconds between samples of the daemon, and of the TUI when it samples by itself; `--interval` overrides it. The daemon also takes a fraction of a second that divides it (0.1, 0.125, 0.2, 0.25 or 0.5): live clients then get that many samples a second, to the millisecond when they ask (docs/PROTOCOL.md, "Live sample times"), while the store keeps one a second (docs/FORMAT.md). Everything else (the TUI sampling by itself, `show`, `tail`) takes such a value as 1 |
| `fsync_seconds` | 5 | How often the daemon syncs the write-ahead log (the open hour) to disk |
| `data_dir` | `$XDG_STATE_HOME/bedside`, else `~/.local/state/bedside` (`%LOCALAPPDATA%\bedside` on Windows) | Where the store lives; `--data` overrides it. `dir` is an older spelling |
| `agents` | `true` | Coding-agent tracking (docs/CODING-AGENTS.md); `[agents] enabled` is the same switch |
| `jobs` | `true` | agent-coord job tracking (docs/JOBS.md) |
| `agent_coord_dir` | `~/.local/state/agent-coord` (`%LOCALAPPDATA%\agent-coord` on Windows) | Where agent-coord keeps its `state.json` |
| `cgroup_root` | `/sys/fs/cgroup/user.slice/user-UID.slice/user@UID.service` | Linux: the cgroup tree jobs' scopes are looked for in |
| `style` | `"btop"` | The TUI's look; `--style` overrides it |
| `mouse` | `true` | Mouse and touch reporting in the TUI; `--no-mouse` turns it off |
| `mem_graphs` | `"merged"` | The memory box: one stacked graph, or `"split"` for one graph per kind |

A `[power]` section is read like the top level (an older layout).

## `[retention]`

How long each tier is kept, in days or as `30d` / `2y`. Retention deletes
whole files once they are older than this (docs/STORAGE.md).

```toml
[retention]
raw = 30                      # 1-second (2 s on macOS) samples, hourly files
1m = 730                      # 1-minute rollups, daily files
15m = 3650                    # 15-minute rollups, weekly files
jobs = 180                    # per-job series and summaries (jobs/)
agents = 365                  # per-day agent rows kept, and how far back a first start reads agent logs
```

## `[budget]`

Size limits on top of the retention; unset means unlimited. After each
hourly retention pass a category over its budget loses its oldest whole
files until it fits (docs/STORAGE.md). Any other key is an error.

```toml
[budget]
raw = "500M"                  # 500M, 2G, 800k (binary units); a bare number is MB
1m = "1G"
15m = "250M"
jobs = "100M"
total = "2G"                  # raw + 1m + 15m + jobs together
```

`bedside reload` (or SIGHUP) makes a running daemon take new `[retention]`,
`[budget]` and `[alerts]` settings; every other setting needs a restart.

## `[api]`

The daemon's local socket and its TCP API (docs/SECURITY.md).

```toml
[api]
socket = "/run/user/1000/bedside.sock"   # default: $XDG_RUNTIME_DIR/bedside.sock, else sock in the data dir
listen = ["100.64.0.1:7777"]  # TCP listeners (none by default); retried every 30 s until they bind
auth = "required"             # "required" or "off"; see below
tokens = "~/.config/bedside/tokens"      # client tokens (bedside token add NAME), mode 0600
encrypt = "off"               # TCP encryption (encrypt feature): "off", "on" or "required"
proc_args = "local"           # process command lines: "local", "all" or "none"
agent_details = "local"       # agent repos, paths and titles: "local", "all" or "none"
```

| Key | Default | Meaning |
|---|---|---|
| `socket` | `$XDG_RUNTIME_DIR/bedside.sock`, else `sock` in the data directory; on Windows the pipe `\\.\pipe\bedside-<your SID>` | The local socket; `--socket` overrides it |
| `listen` | none | Addresses the read-only TCP API listens on (port 7777 by convention). Each is retried every 30 s until it binds |
| `auth` | unset | `"required"`: TCP clients must hold a token. `"off"`: no tokens. Unset: required when the tokens file exists; without one, a listener reachable from the network stops the daemon with a config error and a loopback-only one runs with a warning. Anything else is an error |
| `tokens` | `~/.config/bedside/tokens` | The daemon's tokens file (`bedside token`) |
| `encrypt` | `"off"` | Encrypted TCP connections, keyed by the tokens (builds with the `encrypt` feature; docs/SECURITY.md, "Encryption"). `"on"`: clients that ask for it are encrypted, others are served as before. `"required"`: only encrypted clients. Needs `auth = "required"`. `"on"` in a build without the feature is a warning and stays off; `"required"` there stops the daemon |
| `proc_args` | `"local"` | Who gets process command lines: local clients only, every client, or none (TCP clients then get program names). The environment variables a listening-sockets request names follow it too, but never go to TCP clients, even with `"all"` |
| `agent_details` | `"local"` | Who gets coding-agent session ids, repositories, paths and titles |

## `[hosts]`

Other daemons, for the TUI (tab, fleet view), `--host` and the collector.
An address without a port gets 7777; a path is a Unix socket.

```toml
[hosts]
gpu-box = "100.64.0.2:7777"   # no token
nas = { addr = "nas.example.ts.net:7777", token = "file:~/.config/bedside/keys/nas" }
lab = { addr = "lab.lan:7777", token = "file:~/.config/bedside/keys/lab", encrypt = "required" }
```

`token` is `"file:PATH"` (a file holding `NAME SECRET`, readable only by
you) or `"env:VAR"`. `encrypt` (builds with the `encrypt` feature;
docs/SECURITY.md, "Encryption") is `"off"` (the default), `"on"`
(encrypt where the daemon offers it, else the plain token handshake) or
`"required"` (refuse a daemon that does not offer it; the only setting
that protects against an impostor daemon); it needs a token. The
collector uses a host's `[hosts]` setting. An entry that is this machine is skipped. See
docs/FLEET.md and docs/SECURITY.md.

## `[cache]`

```toml
[cache]
ttl = "15m"                   # TUI: how long a host you tab away from keeps its data
```

## `[discovery]`

Finding daemons on the local network (multicast DNS; docs/FLEET.md). All
off by default.

```toml
[discovery]
advertise = false             # daemon: answer for _bedside._tcp (needs an [api] listen beyond loopback)
browse = false                # TUI: the fleet view also shows the daemons it finds (--discover)
name = ""                     # the name advertised ("": the host name); one DNS label, at most 63 bytes
token = ""                    # "file:PATH" or "env:VAR": for found hosts without a key file
keys = "~/.config/bedside/keys"   # a found host NAME's token is read from keys/NAME
```

`advertise` and `browse` take only `true` or `false`.

## `[collector]` and `[collector.host.NAME]`

One daemon keeps a copy of other hosts' history. docs/COLLECTOR.md has the
details.

```toml
[collector]
enabled = true          # default: on when hosts or a [collector.host.NAME] names a host
hosts = ["nas", "gpu-box"]   # [hosts] names to pull; default: every [hosts] entry
every = "15m"           # time between rounds (1m to 1d)
concurrency = 4         # hosts pulled at once (1 to 64)
budget = "2G"           # disk for every host's copy together
retention_1m = "90d"    # how long each tier is kept ("0": not pulled)
retention_15m = "5y"
catchup = "7d"          # the most 1-minute history pulled from a host in one round (1h to 1y)
pause_ms = 50           # pause between two requests to a host (0 to 60000)
dir = "~/collected"     # default: collector/ in the data directory

[collector.host.pi]
ssh = "pi.lan"          # pull over `ssh pi.lan bedside connect --stdio`
addr = "203.0.113.5:7777"   # or TCP, with
token = "file:~/.config/bedside/keys/pi"
retention_1m = "30d"    # this host's own retention
retention_15m = "0"
```

## `[agents]`

Coding-agent tracking (docs/CODING-AGENTS.md).

```toml
[agents]
enabled = true                # the same as agents at the top level
scan_seconds = 5              # how often appended log bytes are read (1 to 3600)
read_kib = 4096               # at most this much log per pass (64 to 1048576; a backlog is read over several)
watch = true                  # learn of log changes from inotify / FSEvents (false: poll)
```

## `[agent_prices]`

Price overrides in USD per million tokens, after `prices.toml`
(docs/CODING-AGENTS.md#prices): `"in, out, cache read[, cache write 5m,
cache write 1h]"`. The longest model-name prefix wins.

```toml
[agent_prices]
"claude-opus-5-5" = "4, 20, 0.2"
```

## `[thresholds]`

`summary`'s "% of time above". Keys are series names or globs; an exact
name wins over a glob, else the first match in file order. Unset series
keep the built-in defaults: `cpu` 90, `cpu.max` 95, `t.cpu` 85,
`mem.press` 1, `mem.press.pct` 50, `gN.t` 80, `gN.u` 90, `psi.mem` 10,
`psi.io` 20, `d.<disk>.u` 90. `"off"` (or `false`) turns one off.

```toml
[thresholds]
cpu = 90
"t.cpu" = 85
"g*.t" = 80
"d.*.u" = "off"
```

## `[alerts]` and `[alerts.rules]`

Alert rules and their notifications (docs/ALERTS.md has the rule syntax
and the metrics).

```toml
[alerts]
enabled = true                # default: on when there are rules
desktop = true                # macOS: osascript; Linux: notify-send if installed
command = "~/bin/bedside-alert"   # run by the shell (cmd /C on Windows) for each notification
notify_clear = true           # notify when an alert clears too
min_gap = "15m"               # an alert firing again within this of its last notification is not notified (at most 7d)
max_per_hour = 20             # notifications in any hour, all alerts together (1 to 3600)
quiet = "22:30-07:00"         # local time without notifications ("" or "off": none)
history = 200                 # cleared alerts kept in the history file (0 to 1000)
host_check = "30s"            # how often host.NAME.up rules ask the [hosts] (5s to 1h)

[alerts.rules]
cpu_busy = "cpu > 90 for 5m clear 80"
```

## `[plug]`

A smart plug measuring the machine at the wall (`p.wall`), polled over its
local HTTP API by the daemon. `[power.plug]` is an older name for it.

```toml
[plug]
type = "shelly"               # shelly (Gen2+, Switch.GetStatus), shelly1 (Gen1, /meter/N) or tasmota
url = "http://192.0.2.10"
channel = 0                   # the switch or meter number (0 to 255)
interval = 10                 # seconds between polls (1 to 3600)
```

## `[btop]`

The TUI's host-view options. bedside writes this section itself when you
change an option in the `?` overlay or toggle a panel, and
`bedside import-btop` fills it from btop's `btop.conf`; the names are
btop's where btop has the option. Booleans are `true`/`false`.

| Key | Default | Meaning |
|---|---|---|
| `panels` | every box but `gpu` | The host view's boxes that are on: `cpu mem disks net power proc sensors gpu` (keys `1`–`8`) |
| `theme_background` | `true` | Paint the theme's background (off: the terminal's own background and text colour) |
| `rounded_corners` | `true` | Rounded box corners |
| `graph_symbol` | `"braille"` | `braille`, `block` or `tty` |
| `force_tty` | `false` | 16-colour output (`low_color` is the same) |
| `temp_scale` | `"celsius"` | `celsius`, `fahrenheit` or `kelvin` |
| `base_10_sizes` | `false` | Sizes in units of 1000 rather than 1024 |
| `vim_keys` | `false` | `j`/`k` move in lists and the options overlay |
| `proc_per_core` | `true` | Process CPU % of one core (`true`) or of all cores (`C`) |
| `cpu_single_graph` | `false` | One CPU graph, without the lower half |
| `cpu_invert_lower` | `true` | Draw the lower CPU graph upside down |
| `cpu_graph_upper` | `"total"` | `total`, `user`, `system` or `iowait` |
| `cpu_graph_lower` | `"auto"` | `auto` (the GPU total where there is a GPU), `gpu`, `total`, `user`, `system` or `iowait` |
| `show_coretemp` | `true` | Per-core temperatures in the CPU box |
| `show_cpu_freq` | `true` | The CPU clock in the CPU box |
| `show_battery` | `true` | The battery in the top border |
| `show_battery_watts` | `true` | The battery's watts with it |
| `show_uptime` | `true` | Uptime in the CPU box |
| `net_sync` | `true` | One scale for download and upload (`s` toggles it) |
| `net_auto` | `true` | Scale the network graphs to the traffic; `false` uses `net_download` and `net_upload` |
| `net_download`, `net_upload` | 100 | Fixed graph ceilings in Mbit/s |
| `net_iface` | `""` | The interface the net box starts on (`i` cycles) |
| `swap_disk` | `true` | Swap as a disk in the disks box |
| `zfs_arc_cached` | `true` | Count the ZFS ARC as cache, not used memory |
| `show_io_stat` | `true` | I/O rates in the disks box |
| `io_mode` | `false` | Mirrored read/write graphs per disk (`I` toggles it) |
| `disks_filter` | `""` | Only these filesystems in the disks box, by label or mount point, separated by spaces; `exclude=` first: all but these |
| `custom_cpu_name` | `""` | A CPU name to show instead of the model |
| `update_ms` | auto | Redraw period in ms (200 to 60000); `0` or `"auto"` follows the host's sample interval |
| `agent_rate` | `"all"` | Token kinds the agents view's tokens/min and graphs count: `all`, or a list of `input`, `cached`, `output` (`i` cycles) |
| `agent_days` | 0 | The agents view's custom period in days (`D` sets it; 0: none) |
| `job_days` | 0 | The jobs view's custom period in days (`D` sets it; 0: none) |
| `follow_btop` | `"auto"` | Take options and palette from btop's own config, live; `auto` does so under Omarchy |

## `[theme]`

The palette. With no `[theme]` the palette is `auto`: btop's `default` on
a dark terminal background and `light` on a light one (docs/TUI.md#colours).

```toml
[theme]
preset = "auto"               # auto, default, dark, light, dusk or mono (Theme in the ? overlay saves it)
dark = "default"              # with auto: the preset for a dark background
light = "light"               # ... and for a light one
cpu_box = "#556d59"           # colour keys override the preset
```

Colour keys take `"#rrggbb"`, `"#gg"` (grey) or `"r g b"` (decimal), as
btop's themes do: `main_bg`, `main_fg`, `title`, `hi_fg`, `inactive_fg`,
`graph_text`, `meter_bg`, `div_line`, `cpu_box`, `mem_box`, `net_box`,
`proc_box`, and the gradients `temp`, `cpu`, `free`, `cached`,
`available`, `used`, `download`, `upload` and `process`, each as
`NAME_start`, `NAME_mid` and `NAME_end` (an unset mid makes a two-stop
gradient, an unset end a flat colour).

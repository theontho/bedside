# Configuration reference

bedside reads one file, `~/.config/bedside/config.toml`
(`$XDG_CONFIG_HOME/bedside/config.toml` when that is set; on Windows
`%APPDATA%\bedside\config.toml`). `--config PATH` names another one. A
missing default file means the defaults; a missing `--config` file is an
error.

Every key is optional. The file is a small TOML subset: `[section]`,
`key = value` with numbers, `"strings"` (where `\\` and `\"` are escapes
and any other backslash stays, so a Windows path can be written as it is)
or `'strings'` (as written), `true`/`false`, `["string", ...]`
arrays, inline tables in `[hosts]`, and `#` comments. A number that is not
finite or is outside the key's range (such as `interval = nan` or
`psu_efficiency = 90`) is an error naming the line, and so is a boolean
other than `true` or `false`, or a bad duration or size. An unknown
key or section is a warning naming the line, and is ignored. `~/` at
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
interval = 1                  # seconds between samples: a divisor of 3600, or 0.1 0.125 0.2 0.25 0.5 (default 1, 2 on macOS)
fsync_seconds = 30            # how often the write-ahead log is synced, 1 to 86400
data_dir = "~/.local/state/bedside"
mouse = true                  # TUI clicks, wheel and swipes (false: the terminal keeps its selection)
mem_graphs = "merged"         # btop memory box: "merged" or "split" (one graph per kind)
tz = "local"                  # the zone days and times are shown in: local, host, UTC, an IANA name, +05:30
```

| Key | Default | Meaning |
|---|---|---|
| `price_per_kwh` | unset | Price of energy; with it `summary`, the power box and the fleet's period view show cost |
| `currency` | `"$"` | Prefix of every cost figure |
| `baseline_watts` | 30 | Watts of parts nothing measures (board, disks, fans), added for the wall estimate when no whole-system sensor is there |
| `psu_efficiency` | 0.9 | The power supply's efficiency; the wall estimate divides by it |
| `interval` | 1 (2 on macOS) | Seconds between samples of the daemon, and of the TUI when it samples by itself; `--interval` overrides it. A whole number must divide 3600 (1, 2, 3, 4, 5, 6, 8, 9, 10, 12, 15, 20, 30, 60, ...), so that each hour of the store holds a whole number of samples. The daemon also takes a fraction of a second that divides it (0.1, 0.125, 0.2, 0.25 or 0.5): live clients then get that many samples a second, to the millisecond when they ask (docs/PROTOCOL.md, "Live sample times"), while the store keeps one a second (docs/FORMAT.md). Everything else (the TUI sampling by itself, `show`, `tail`) takes such a value as 1 |
| `fsync_seconds` | 30 | How often the daemon syncs the write-ahead log (the open hour) to disk |
| `data_dir` | `$XDG_STATE_HOME/bedside`, else `~/.local/state/bedside` (`%LOCALAPPDATA%\bedside` on Windows) | Where the store lives; `--data` overrides it |
| `mouse` | `true` | Mouse and touch reporting in the TUI; `--no-mouse` turns it off |
| `mem_graphs` | `"merged"` | The memory box: one stacked graph, or `"split"` for one graph per kind (any other value is an error) |
| `tz` | `"local"` | The zone the TUI, `summary` and `export` show days and times in: `"local"` (this machine's), `"host"` (the host's), `"UTC"`, an IANA name (`"Asia/Kolkata"`) or an offset (`"+05:30"`); `--tz` overrides it (docs/CLI.md) |

## `[retention]`

How long each tier is kept, in days or as `30d` / `2y`. Retention deletes
whole files once they are older than this (docs/STORAGE.md).

With `[budget] total` "auto" (the default), a tier with no line here, or
whose line ends with the comment `# auto`, is the storage planner's: the
daemon sets its retention from the room the limit leaves, at least the
default below (raw 30 d, 1m 2 y, 15m 10 y) and at most raw 1 y, 1m 10 y,
15m 50 y; its files then go when the limit needs the room
(docs/STORAGE.md, "The planner's split"). A line without the mark is yours
and is kept exactly. With `total` a size or `"off"` every line is applied
as written, marked or not, and a tier with no line has the default
(docs/STORAGE.md, "What the config file says").

```toml
[retention]
raw = 30                      # 1-second (2 s on macOS) samples, hourly files
1m = 730                      # 1-minute rollups, daily files
15m = 3650                    # 15-minute rollups, weekly files
```

## `[budget]`

Size limits on top of the retention. After each hourly retention pass a
category over its budget loses its oldest whole files until it fits
(docs/STORAGE.md). Any other key is ignored with a warning, as everywhere
in the file.

`total` is `"auto"` unless set: the limit the planner recommends for this
machine from the disk the data is on and how fast the history grows,
capped at 256M (a lower recommendation stays lower), re-evaluated by the
daemon at start, on reload and daily (it logs a change); the planner
also sets the budgets and retention marked `# auto`. Sizes are binary:
`M` is MiB, `G` GiB. Write a size to fix it, or `"off"` for no limit:
then every `[retention]` and `[budget]` line is applied as written (none
is replanned) and `total` limits them together. It is a limit, not a
reservation: nothing is preallocated. A category budget unset means none
of its own.

```toml
[budget]
raw = "512M"                  # 512M, 2G, 800k (binary: MiB, GiB, KiB); a bare number is MiB
1m = "1G"
15m = "256M"
total = "2G"                  # raw + 1m + 15m together; "auto" (the default) or "off"
```

`bedside reload` (or SIGHUP) makes a running daemon take new `[retention]`
and `[budget]` settings; every other setting needs a restart.

The TUI's storage page and `bedside storage --target` write these keys
for you (docs/STORAGE.md, "One disk limit per machine"), changing nothing
else in the file. A row edit on the page writes every row and the limit
as their sum (`total = "505M"`); a limit edit writes every row scaled to
it; ★auto writes `total = "auto"` and marks every row `# auto`. A row
line they wrote without your setting it carries `# auto` (as does a
category with no line): under `total = "auto"` the daemon replans it as
the limit and the growth change, the value written being what it was
then; under a size it only tells the page the row was not set by you.
Remove the mark (or set the row on the page) to keep a value of your own,
and write `"off"` for a budget of none.

## `[api]`

The daemon's local socket and its TCP API (docs/SECURITY.md).

```toml
[api]
socket = "/run/user/1000/bedside.sock"   # default: $XDG_RUNTIME_DIR/bedside.sock, else sock in the data dir
listen = ["100.64.0.1:7777"]  # TCP listeners (none by default); retried every 30 s until they bind
auth = "required"             # "required" or "off"; see below
tokens = "~/.config/bedside/tokens"      # client tokens (bedside token add NAME), mode 0600
proc_args = "auto"            # process command lines: "auto", "local", "all" or "none"
proc_env = "auto"             # environment variables a listening request names: the same values
```

| Key | Default | Meaning |
|---|---|---|
| `socket` | `$XDG_RUNTIME_DIR/bedside.sock`, else `sock` in the data directory; on Windows the pipe `\\.\pipe\bedside-<your SID>` | The local socket; `--socket` overrides it |
| `listen` | none | Addresses the read-only TCP API listens on (port 7777 by convention). Each is retried every 30 s until it binds |
| `auth` | unset | `"required"`: TCP clients must hold a token. `"off"`: no tokens. Unset: required when the tokens file exists; without one, a listener reachable from the network stops the daemon with a config error and a loopback-only one runs with a warning until the file appears, then requires tokens. Anything else is an error |
| `tokens` | `~/.config/bedside/tokens` | The daemon's tokens file (`bedside token`) |
| `proc_args` | `"auto"` | Who gets process command lines (in the process list and the listening sockets); the others get program names. See the table below |
| `proc_env` | `"auto"` | Who gets the environment variables a listening-sockets request names (only those it names); the others get `env=withheld`. See the table below |

Who gets the details under each value of `proc_args` and `proc_env`
(each is set on its own). A local client is one of the
local socket or named pipe, `bedside connect --stdio` included (SSH
authenticates and encrypts that hop). A TCP client with a token is
always on an encrypted session (docs/SECURITY.md, "Encryption"). Any
other value is a config error.

| Value | Local | TCP, token (encrypted) | TCP, `auth = "off"` |
|---|---|---|---|
| `"auto"` (default) | yes | yes | no |
| `"local"` | yes | no | no |
| `"all"` | yes | yes | yes; `proc_env`: no |
| `"none"` | no | no | no |

`"all"` is the owner's explicit choice to send the details in the clear
to clients of `auth = "off"`; even then environment variables, which hold
secrets more often than command lines, never go to a client that did not
authenticate.

`encrypt`, the setting of bedside 0.3, was removed in 0.4.0: a TCP
connection with a token is always encrypted, one without never is. A
config with `encrypt` (here or on a host) does not load; delete the
line.

## `[hosts]`

Other daemons, for the TUI (tab, fleet view), `--host` and the collector.
An address without a port gets 7777; a path is a Unix socket.

```toml
[hosts]
gpu-box = "100.64.0.2:7777"   # no token
nas = { addr = "nas.example.ts.net:7777", token = "file:~/.config/bedside/keys/nas" }
minipc = { addr = "100.64.0.4:7777", token = "file:~/.config/bedside/keys/fleet", machine = "gpu-box" }
lin-big = { addr = "100.64.0.5:7777", token = "file:~/.config/bedside/keys/fleet", machine = "gpu-box" }
spare = { addr = "100.64.0.6:7777", disconnected = true }
```

| Key | Default | Meaning |
|---|---|---|
| `addr` | required (in an inline table) | TCP `host[:port]` (port `7777` if omitted) or Unix socket path; a bare string value sets `addr` alone |
| `token` | unset | `"file:PATH"` (a file holding `NAME SECRET`, readable only by you) or `"env:VAR"`; a host with a token is always read over an encrypted session, and refused if its daemon asks for no token (it would serve the token's holder in the clear) |
| `machine` | unset | Physical-machine group name for multi-boot OS profiles sharing hardware (2, 3, or more OSes — e.g. `"gpu-box"` on Windows, Linux, and macOS entries). Siblings sharing a `machine` group are clustered together with a visual connector in both the `H` Hosts settings overlay and the fleet view, and get a combined physical-machine energy/cost rollup row in the fleet period view (`e`). While another host with the same `machine` is live, offline siblings stay in quiet paused standby (zero background probes) and fold into the compact offline strip (`o` toggles); if the active sibling goes down, non-disconnected siblings wake immediately to detect a reboot into another OS. Press `m` on any remote host in the `H` Hosts overlay to edit or clear `machine` inline (persisted to `config.toml` while preserving comments and other keys; clearing removes `machine`) |
| `disconnected` | `false` | `true` or `false`; keeps the TUI from connecting or auto-reconnecting to the host (in both fleet and single-host views) and skips it on `tab`/`shift-tab` until you manually reconnect it (from `H` hosts settings, `D` on a picked fleet host, or `r` while viewing that host). Toggling in the TUI rewrites only that `[hosts]` entry in `config.toml` (keeping comments and other keys; a bare string becomes an inline table when disconnected, and reconnecting drops `disconnected = true`) |

The collector and CLI `--host` commands still use a host's `[hosts]`
address and token even when `disconnected = true`. An entry that is this
machine is skipped. See docs/FLEET.md and docs/SECURITY.md.

## `[cache]`

```toml
[cache]
ttl = "15m"                   # TUI: how long a host you tab away from keeps its data
```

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
ssh_shell = "auto"      # remote shell: "auto" (POSIX, then Windows cmd / PowerShell), "posix", "cmd", "powershell"
ssh_bin = "/usr/local/bin/bedside"  # optional path to bedside / bedside.exe on the remote host
addr = "203.0.113.5:7777"   # or TCP, with
token = "file:~/.config/bedside/keys/pi"
retention_1m = "30d"    # this host's own retention
retention_15m = "0"
```

## `[custom]`

The daemon records the numbers in the files of one directory as the series
`x.<name>` (docs/METRICS.md, "Custom metrics"). Off unless `dir` is set;
a change takes a restart.

```toml
[custom]
dir = "~/.config/bedside/metrics.d"   # files of "name value" lines (an absolute path)
max_age = "5m"          # a file not written for this long is ignored (20s to 1y)
```

## `[cgroups]`

Linux only (cgroup v2). Opt-in historical series (`cg.<label>.cpu`, `.mem`,
`.r`, `.w`) for selected systemd units or cgroup v2 paths
(docs/METRICS.md, "Linux container and cgroup v2 quotas"). Off unless `units`,
`paths`, or `auto_top` is set; a change takes a restart.

```toml
[cgroups]
units = ["postgresql", "caddy.service"]   # systemd unit names (resolved under /sys/fs/cgroup)
paths = ["/docker/0123456789ab"]          # explicit cgroup v2 relative paths
auto_top = 0                              # also discover up to N busiest units/containers (0..=32)
every = "10s"                             # sampling interval (2s to 5m; sparse storage)
```

## `[top_procs]`

Periodic recorded top-process snapshots (`bedside top`; docs/METRICS.md,
"Processes"). Enabled by default with bounded compact storage under
`<data_dir>/top_procs/YYYY-MM-DD.tsv`. Setting `enabled = false` or
`retention = "0"` disables recording with zero overhead.

```toml
[top_procs]
enabled = true        # record periodic top-process snapshots
every = "60s"         # sampling interval (10s to 1h)
top_n = 8             # max processes per snapshot (1..=32)
retention = "7d"      # how long daily snapshot files are kept ("0" disables)
budget = "32MiB"      # max total size of top_procs/ ("off" for unlimited)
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

## `[btop]`

The TUI's host-view options. bedside writes this section itself when you
change an option in the `?` overlay or toggle a panel, and
`bedside import-btop` fills it from btop's `btop.conf`; the names are
btop's where btop has the option. Booleans are `true`/`false`.

Whatever writes the config (the TUI, `bedside storage`, the daemon,
`import-btop`) changes only the keys that changed, in their lines:
comments, other sections and keys bedside does not know stay. A config
that is a symlink stays one (the file it points to is written), and keeps
its permissions. A file that is not UTF-8, or that does not load, is
reported and left as it is.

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
| `cpu_graph_upper` | `"total"` | `total`, `user`, `system`, `nice` or `iowait` |
| `cpu_graph_lower` | `"auto"` | `auto` (the GPU total where there is a GPU), `gpu`, `total`, `user`, `system`, `nice` or `iowait` |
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
| `disks_filter` | `""` | Only these filesystems (and their disks) in the disks box, by label (`data`) or mount point (`/mnt/data`), separated by spaces; `exclude=` first: all but these |
| `custom_cpu_name` | `""` | A CPU name to show instead of the model |
| `update_ms` | auto | Redraw period in ms (200 to 60000); `0` or `"auto"` follows the host's sample interval |
| `follow_btop` | `"auto"` | Take options and palette from btop's own config, live; `auto` does so under Omarchy. An option changed in bedside meanwhile holds until bedside exits |

## `[theme]`

The palette. With no `[theme]` the palette is `auto`: btop's `default` on
a dark terminal background and `light` on a light one (docs/TUI.md#colours).

```toml
[theme]
preset = "auto"               # auto, default, dark, light, dusk, mono or colorblind (Theme in the ? overlay saves it)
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

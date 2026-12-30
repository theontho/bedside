# The fleet

bedside shows many machines from one terminal. Each machine runs its own
daemon; the TUI on your machine lists them under `[hosts]` and reads
them over TCP (with a token per client; through an SSH tunnel if you like).
The history collector and programs built on bedside-client can also reach a
host with `ssh HOST bedside connect --stdio`, without a TCP listener. One
daemon can also keep a copy of every host's history.

## Hosts

```toml
[hosts]                       # for the TUI (tab / fleet) and --host; port 7777 if none
gpu-box = "100.64.0.2:7777"   # no token
nas = { addr = "nas.example.ts.net:7777", token = "file:~/.config/bedside/keys/nas" }
minipc = { addr = "100.64.0.4:7777", token = "file:~/.config/bedside/keys/fleet", machine = "gpu-box" }
lin-big = { addr = "100.64.0.5:7777", token = "file:~/.config/bedside/keys/fleet", machine = "gpu-box" }
spare = { addr = "100.64.0.6:7777", disconnected = true }
```

On each of those machines the daemon listens on TCP (`[api] listen`) and
holds a token for this client: `bedside token add laptop` there prints the
line to save in the key file here ([SECURITY.md](SECURITY.md#api-tokens)
has the steps). `tab` and `shift-tab` step through the hosts in the TUI
(skipping manually disconnected ones), `--host NAME` opens one, and every
report command (`summary`, `export`, `ports`, `show`, `tail`) takes
`--host` too.

Two optional inline-table keys help with powered-off and multi-boot
machines ([CONFIG.md](CONFIG.md#hosts)):

- `machine = "NAME"` groups multi-boot OS profiles of the same physical
  computer (2, 3, or more OSes sharing hardware). Siblings are clustered
  together with a visual bracket/badge in both `H` hosts settings and the
  fleet view, and get a physical-machine energy/cost subtotal row in the
  period view (`e`). While one sibling is live in the fleet view, any offline
  siblings stay in quiet paused standby (zero background probes) rather
  than showing as broken; when the active OS drops or reboots, all
  non-disconnected siblings wake immediately to detect the newly booted OS.
  You can also edit or clear `machine` directly in the `H` hosts overlay
  with `m` (auto-saved to `config.toml` without disturbing comments or
  other keys).
- `disconnected = true` stops the TUI from connecting or auto-reconnecting
  to a host until you reconnect it manually (via `H` hosts settings, `D`
  on a picked host in fleet view, or `r` while viewing that host). Toggling
  it in the TUI saves the change to `config.toml` across restarts without
  disturbing comments or other keys.

A host entry with a token is always encrypted, keyed by the token: its
connections from the TUI, the fleet view, `--host` and the collector. A
daemon that asks for no token is refused rather than read in the clear
([SECURITY.md](SECURITY.md#encryption)).

Every host must run the same protocol version as the client: a host of
bedside 0.3 shows "protocol 3: upgrade bedside there" in the fleet view
(and an error that says so elsewhere), and a 0.3 client reading a 0.4
host is told to upgrade itself.

## The fleet view

`f` (or `--fleet`) shows every host in `[hosts]` at once, one box each:
CPU, GPU and RAM meters with short histories, a CPU graph with the GPU
mirrored below when there is room, power, battery, any active hardware,
storage, thermal or privileged-helper health alert (`!ZFS`, `!RAID`,
`!SMART`, `!UV`, `!THRM`, `!DISK` for filesystems `>= 95%` full, `!HELPER`,
degrading or dropping cleanly on narrow cards so power and utilization are
never crowded out) and the live
graph timespan (`live 2m36s`, computed from the rendered graph width and that
host's own sample interval, degrading cleanly on narrow cards) in the
top border, the CPU and GPU models in the bottom one (`Ryzen 5 5600X
6-Core · RTX 3090`; the CPU's alone when both do not fit; offline
collector-copy and paused/stale cards show their graph's timespan on the
right of the bottom border, replaced while hovering), and a
line with network, near-full filesystem usage (`>= 95%`), busiest disk,
hottest sensor, load and the busiest
process. The arrow keys pick a host (`▶`, in the cards, the table and the
period view) and `Enter` opens it; `Enter` also opens the only host a
filter leaves. The view keeps its own connections with backoff from 2 s doubling up to
5 minutes plus up to a quarter jitter (so hosts lost together do not come
back at once, and powered-off machines are not hammered every few
seconds). Offline multi-boot siblings (`machine`) stay paused with zero
background probes while a sibling OS is live, and wake immediately if that
active sibling drops so rebooting into another OS is picked up right away. It connects on a thread (one per host at
a time), tries every address and fills the graphs with the last few
minutes on connect. A host listed twice is shown once. In short panes the
hosts sit side by side. Cards keep at least 5 rows; with more hosts than
fit the view scrolls by card rows and the footer counts the hosts above
and below. Up to 256 hosts are shown; more are counted.

Long-offline hosts (past the first few retries, at 16 s backoff, unless a
collector copy is shown), offline multi-boot siblings with a live `machine`
partner (including remembered standby siblings while the active OS dials,
even with a collector copy on disk), and manually disconnected hosts stay
folded into a 1-row compact offline strip above the footer from frame 0 (for
example, `offline (2): lin-big (minipc on) · spare (disconnected)`, or
`offline (2): arch-box, ubu-box (win-box on)` for 3+ OSes) unless
a `/` filter is active (filters still match folded hosts) or folding would
leave no visible hosts. Leaving Fleet remembers which OS is active per
multi-boot `machine` so `Tab`/`Shift-Tab` in Host view skip expected-offline
dual-boot siblings, direct visits stay in quiet standby (`r` probes on
demand), and reopening Fleet dials only the active OS first (waking siblings
immediately if it fails). Clicking any warning badge on a Fleet card or table
row (or pressing `!`) explains the warning in a 1-line top alert bar (`Esc`
or `×` dismisses it). On mobile viewports, Fleet cards scroll line by line
to match the rest of the TUI. Press `o` (or
click the strip) to expand or fold them inline (keeping multi-boot siblings
clustered side-by-side with a visual connector and badge), and `r` to retry
every non-disconnected, non-standby offline host immediately (manually
disconnected hosts and paused standby siblings of a live host stay quiet). Press `H` (also available from `?` help and the mobile touch
menu) to open the Hosts settings overlay, inspect every host's status
(including live health warnings such as `live (!SMART)`, `live (!THRM)`,
`live (!DISK)` or `live (!HELPER)` in warning colour), edit a remote host's multi-boot
`machine` group inline (`m`, `Enter` saves & re-clusters immediately,
empty clears, `Esc` cancels; disabled at privacy `>= 1`), and
disconnect or reconnect remote hosts (`Enter`/`Space` toggles, `d`
disconnects, `c` reconnects, `r` retries offline, or click/tap a row);
`D` toggles disconnect/reconnect directly for the picked host (`▶`).

When the cards do not fit, the view shows a table instead, one line per
host: a state dot, its number (`1`-`9` open it), state (showing `!ZFS`,
`!RAID`, `!SMRT`, `!UV`, `!THRM`, `!DSK` or `!HLPR` in warning colour when a live host reports
an alert, `other` for a multi-boot standby sibling, `disc` for a manually
disconnected host, and sorting alerting hosts above healthy ones under state sort `s`),
CPU, memory, power (showing `GPU 29W` in the table and `↯GPU 29W` on cards
when only discrete GPU board power is measured, never presenting GPU-only
watts as whole-host draw),
busiest GPU, load, uptime and, on wide screens, a CPU history (showing
its timespan in the column header when every host shares the same
interval); columns drop out as the window narrows, and a value too wide
for its column shows as `###`. `v` picks cards or the table by hand. The hosts
sort by any column (`n` `s` `c` `m` `w` `g` `l` `u` for name, state, CPU,
memory, power, GPU, load and uptime; `<` / `>` step through every column; a
click on a heading; the same key again reverses the order) and `/` filters
them by name, in the cards as in the table. The table asks each host for
nothing the cards do not.

`e` shows the fleet's period view (`d` steps through today, 7 and 30
days, `n` `w` `c` sort by name, kWh and cost): per host the energy at the wall (kWh, average watts and the hours
with samples, by the same rules as `summary`) and its cost at that host's
`price_per_kwh`, over today or the last 7 or 30 days (calendar days,
today included), with the fleet's totals below. When a multi-boot
`machine` group has 2 or more visible hosts in the period view, a
physical-machine subtotal row (`└ Σ <machine> (N OS)`, masked to
`└ Σ machine N (N OS)` at privacy `>= 1`) appears directly below the
cluster with summed kWh, summed cost, summed active hours, and the
time-weighted average watts across the group's OSes; the fleet `Σ` grand
total row never double-counts these subtotals. Hosts with GPU-only power
show true GPU board energy (`GPU 0.05` kWh, `GPU 50W`, `-` cost) without
desktop baseline inflation and are excluded from the fleet's whole-host
`Σ` totals (`Σ N/M hosts`). It is built from the power
series' rollups that every daemon already keeps, asked for once a minute.

## The history collector

One daemon can keep a copy of the other hosts' history, so it outlives a
host that is down, switched off or wiped: with `[collector]` in its config
it pulls each host's 1-minute and 15-minute buckets over the protocol
every 15 minutes (TCP with the `[hosts]` tokens, or `ssh HOST bedside
connect --stdio`; nothing new listens on the hosts), catches up after an
outage, and keeps them under its own size budget. On that machine,
`summary --host H`, `export --host H`, `marks --host H`, and `top --host H`
read the copy when H does not answer, and the fleet view shows the copy's
CPU history and period energy for such a host, marked `(copy)`. `bedside
status` lists each host's copy.

```toml
[collector]
enabled = true          # every [hosts] entry; or hosts = ["nas", "pi"]
budget = "2G"
[collector.host.pi]
ssh = "pi.lan"
```

Settings, behaviour, the files and measurements:
[COLLECTOR.md](COLLECTOR.md).

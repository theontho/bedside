# The terminal UI

`bedside` with no command opens the TUI on the local daemon (or another
one with `--host`); while no daemon runs it samples the machine by itself.
It has these views:

- **the host view** (below): CPU, memory, disks, network, power,
  processes, sensors and GPUs of one host, live or zoomed out to a year,
  with scrollback;
- **the fleet view** (`f`, `--fleet`): every host at once, as cards (each
  showing its graph timespan in the border, e.g. `live 2m36s` or an
  offline collector copy's span) or a table, and a period view of energy
  and cost per host (docs/FLEET.md);
- **the ports view** (`b`): what listens on the host, socket by socket,
  with the process holding it (below);
- **the storage page** (`S` in the `?` overlay, docs/STORAGE.md).

The days of the fleet's period view are those of the zone `--tz` (or the
config's `tz`) names: this machine's by default, `host` for each host's
own (docs/CLI.md, "Time zones").

`?` over any view lists the keys of that view and the options, which are
saved to `[btop]` in the config file as you change them. In windows under
66 columns the keys follow the options in one list that scrolls. Its banner,
where there is room for it, shows the version; a development build shows `v0.4.0dev`, `dev` in the theme's
highlight colour, with the branch it was built from under it (docs/CLI.md,
`--version`).

A development build (see `bedside --version`) puts an amber bar on the top
row: `DEV  branch - commit · YYYY-MM-DD HH:MM (age ago)` in local time (or
`--tz`'s zone), with the build age updating live. Windows under 6 rows give
that row back to the view.

## Keys

| Key | Action |
|---|---|
| `q` | quit |
| `?` | help and options over any view: the keys of the view shown and the options (saved on change); in it `0` `1` `2` pick a panel preset (defaults, CPU and processes, everything but processes and sensors), `H` manages hosts (disconnect/reconnect), and `S` opens the storage page |
| `tab` / `shift-tab` | switch host, skipping manually disconnected hosts (or press `f` for fleet view, where `1`–`9`, a click, or the arrows and `Enter` open a host) |
| `+` / `z` | zoom in; with the pointer on a zoomed graph, on the time under it (so do a click there and `Enter`) |
| `-` / `Z` | zoom out (live → 1h → 1d → 1w → 1mo → 3mo → 1y; a level reads the coarsest tier with a value per graph dot: on windows up to 336 columns the 1-minute tier for 1d and the 15-minute one from 1w on). Not past the level that already shows all of the host's history: the status line says when it starts, and a window that starts before the data says `since 11-04` in its label |
| `←` / `→`, or `h` / `l` | scroll back and forth |
| `@` | go to a time in the history: type `2026-12-01` (that day), `2026-12-01 14:30`, `14:30` (the last one) or `3h` (that long ago) and `Enter`; `Esc` cancels. `bedside --at T` starts there |
| `L` / `g` | back to live |
| `s` | one scale for download and upload (btop view) |
| `b` | ports view: every listening TCP and UDP socket with its pid, program and command line (in it, `o` `n` sort by port or program, the same key again reverses; `/` filters as you type, on what is shown; `Esc` clears the filter, then goes back) |
| `f` | fleet view |
| `v` | fleet view: cards or a table with one line per host; by default the table when the cards do not fit (`v` picks the other one, `v` again goes back to choosing by size) |
| `o` | fleet view: toggle showing long-offline, manually disconnected, and multi-boot standby hosts inline vs folded into the compact offline strip |
| `H` | hosts settings (from fleet view, `?` help, or the touch menu): inspect every host's state and live health warnings (`live (!SMART)`, `live (!THRM)`, `live (!DISK)`, `live (!HELPER)`), edit multi-boot `machine` groups inline (`m` on a remote host, `Enter` saves, empty clears, `Esc` cancels; disabled at privacy `>= 1`), and disconnect or manually reconnect remote hosts (`Enter`/`Space` toggles, `d` disconnects, `c` reconnects, `r` retries offline, or click/tap a row; auto-saved in `config.toml`) |
| `D` | fleet view: disconnect or manually reconnect the picked host (`▶`) |
| `n` `s` `c` `m` `w` `g` `l` `u` | fleet view: sort the hosts (cards and table) by name, state, CPU, memory, power, GPU, load or uptime; `<` / `>` step through every column, a click on a table heading sorts by it; the same key again reverses the order |
| `/` | fleet view: show only hosts whose name holds the text typed (`Enter` keeps it, `Esc` clears it) |
| `e` | fleet view: energy and cost per host over a period, with physical-machine subtotal rows for multi-boot `machine` groups (in it, `d` switches between today and the last 7 or 30 days, `n` `w` `c` sort by name, kWh, cost) |
| `↑` `↓` `←` `→`, `Enter` | fleet view: pick a host (`▶`), open it; `Esc` drops the pick |
| `!` | top alert explanation bar: show or cycle through active warning/error explanations (`!ZFS`, `!RAID`, `!SMART`, `!UV`, `!THRM`, `!DISK`, `!HELPER`, `!AUTH`, `!VERS`, `!DOWN`, `!STALE`), or click any warning badge on a Fleet card/table row; `Esc` (or clicking `Esc ×`) dismisses until the alert set changes |
| `p` | privacy level for screenshots |
| `r` | reconnect now (in fleet view: immediately retry all non-disconnected offline hosts; on a disconnected single host: reconnect it) |
| `c` `m` `d` `n` `e` | sort the process box by CPU, memory, disk, network or energy; `T` by cumulative CPU time, TIME+ (only the keys the host offers); the active key again (or a tap on its tag) reverses the order |
| `Enter` | detail card of the selected process (or selected group in Group mode): totals (TIME+, disk and network bytes), per-process GPU % and VRAM (`gpu_mem`), Linux cgroup/systemd unit (`cgroup`) or Windows service host (`service <name>`), the ports it listens on (`listens tcp :80 · udp 127.0.0.1:53`, in boxes 16 rows or taller) and, on the local host, nice, open files and sockets (or Windows handles, working set, private working set, swap/commit and context switches), memory split (Linux private/file/shared/swap; macOS resident/footprint, threads and context switches), architecture (Apple/Rosetta 2 on macOS; ARM64/Prism/x64/x86 on Windows) and idle wakeups (macOS); in Group mode shows summed metrics and top member PIDs |
| `K` / `X` | local host only, after a `y`: SIGTERM the selected process / signal menu (`1`–`6` TERM KILL HUP INT STOP CONT, `0` any other signal, typed by name or number and `Enter`, `+`/`-` renice by 5; on Windows end, suspend, resume and priority) |
| `O` | local host only, for your own processes: the selected process's threads (`t`), open files (`f`) and environment (`e`) ([below](#inside-a-process)) |
| `o` / `H` / `C` | process box: only your own processes / hide the Linux kernel threads / CPU% of one core or of all cores (`proc_per_core`, saved) |
| `/` `t` `G` `x` | process box: filter by name, command line, user, cgroup or pid (text in any case, or a regular expression after a `!`: `!^(node\|python)`; at privacy 1 and 2 only by what is shown) / tree view / group view (`Grp`, rolls up by Linux cgroup/container/systemd unit, macOS `.app` bundle, Windows `svc:<name>`, or program name fallback) / collapse children in tree or expand/fold members in group view |
| `U` / `V` | process box: toggle Linux configured `[cgroups]` unit history view (`U`); sort zoomed recorded top processes by GPU (`V`, alongside `c`/`m`/`d`) |
| `Space` `u` `%` | process box: pause the list / keep the order (lazy sort) / memory as % |
| `i` / `I` | net box: cycle the interface shown / disk box: mirrored read and write graphs |
| `↑` `↓` `PgUp` `PgDn` | scroll the process list while it is on screen, else a page taller than the window |
| `Home` `End`, `shift-↑` `shift-↓`, `shift-PgUp` `shift-PgDn` | scroll the page |
| `1`–`8` | show or hide individual panels in the btop view (`¹cpu`, `²mem`, `³disks`, `⁴net`, `⁵power`, `⁶proc`, `⁷sensors`, `⁸gpu`); saved as `panels` in `[btop]`. While zoomed into a full-screen solo panel, `1`–`8` switches directly to that panel (pressing the same number again exits) without changing your saved panel toggles |
| `M` / `[` `]` / click title | zoom any single panel to full-screen solo view (`M` toggles, `[`/`]` steps through available panels, or click any box title tag like `⁶proc` / `⁷sensors`; `Esc` returns to the dashboard). In solo `⁷sensors`, `↑`/`↓`/`j`/`k`/`PgUp`/`PgDn`/wheel scroll through every sensor reading, `g`/`G` (or clicking a group tab) filters by group, `d` toggles Simple vs All sensors, `/` filters by group or name, and `s` cycles sorting (`group`, `hot`, `name`). Solo `¹cpu`, `⁴net`, and `⁶proc` also expand with extra telemetry, a clickable per-interface table, and `Gpu%`/`Thr` columns |

Which panels show is up to you (`1`–`8`, `0` in `?` for the defaults, or
`panels` in `[btop]`, docs/CONFIG.md#btop), never the window size. When the panels you have on
need more rows than the window has, each keeps a readable height and the
host page scrolls: `PgUp`/`PgDn`, `Home`/`End`, `shift-↑`/`shift-↓`, the
wheel or a swipe anywhere but the process list, and `↑`/`↓` while the
process list is not on screen (or at either end of it). The footer shows
`▲ N rows` / `▼ N rows, M panels` and a thumb on the right border shows
where you are.

A filter in the tree also finds processes under a collapsed row; a match
whose parent does not match hangs on its nearest ancestor that does. Every
number of a group, or of a collapsed row, is the sum of its processes.
The filter knows literals, `.`, `[a-z]`, `[^a-z]`, `^`, `$`, `|`, `( )`,
`*`, `+`, `?`, `\d`, `\w` and `\s`, and ignores case.

The daemon sends at most 500 processes, the top ones by the sort key. What
works on that list (filter, scope, tree, groups, reversed order) says so
when the host has more: `top 500/812`. A filter that
is no regular expression is also looked for in the names and pids of all
the others, though not in their command lines. The selected process is
followed even when it falls out of the top: it is then asked for by its pid.

### Inside a process

`O` opens a page on the selected process: `t` its threads (id, state, CPU
time, name), `f` its open files, `e` its environment, `r` reads the page
again, `q` or `Esc` closes it. It works for your own processes on this
machine only. The TUI reads each page once, when you ask for it; nothing of
it goes to the daemon, over the network or to disk, and it is forgotten
when the page closes. An environment often holds passwords and keys, so it
is read and shown only after `e`. At privacy 1 and 2 the page does not open.

| | threads | open files | environment |
|---|---|---|---|
| Linux | yes | yes, with paths; sockets by inode | yes, as the process was started with |
| macOS | yes | yes, with paths; sockets, pipes and the rest by kind only | only to root: the system withholds it, and the page says so |
| Windows | yes, with thread descriptions | yes, disk paths plus pipe, socket and console handles | yes, for own processes (from the PEB) |

On Linux a process that guards itself (it changed user, or is not dumpable)
counts as root's, so the page does not open for it.

## The host view

The host view is modelled on [btop](https://github.com/aristocratos/btop),
with bedside's power, process, sensors and GPU panels integrated into the
same adaptive layout.

- **cpu:** a braille graph of total CPU. On hosts with any GPU (discrete,
  Apple, or an APU's Radeon), the GPU total is mirrored below it, the
  divider naming a lone GPU's model (`total ▲▼ RTX 3090`; `gpu-totals`
  for several); on other hosts, the CPU is. A centred info box, titled
  with the CPU model and clock, holds:
  - the CPU row and per-core rows with history and %, plus temperatures
    where the host reports them per core;
  - load, with the runnable and blocked tasks on Linux (`run 45 blk 1`),
    GPU rows, an NPU row on Windows hosts with an MCDM/DXCore NPU (`npu.u`,
    memory and `p.npu`), and the GPU detail line (NVIDIA clock and throttle
    reason, power against the limit, AMD shared memory, Apple Silicon ANE and
    video encoder/decoder residency). A GPU row is labelled
    with its model where there is room (`RTX 3090`, `Apple M1 Pro GPU`,
    shortened to `M1 Pro GPU` when tight, in place of the row's small
    histories), else `GPU` / `GPU0`;
  - on Linux hosts with PSI, a pressure line under the load: the share of
    time tasks stalled on CPU, memory and I/O, the largest stall in ms/s,
    and the non-zero "full" shares (every task stalled), as far as they
    fit (`pressure  cpu 2%  mem 0%  io 0%  stall cpu 2ms/s`); hosts
    without PSI (macOS) have none;
  - where the CPU time goes: `usr 5%  sys 22%  nice 63%  iow 1%  irq 1%`
    (`nice`: niced user time; `iow`: Linux only; `irq`: Linux and Windows
    DPC/interrupt time). The graph's `cpu_graph_upper` and `cpu_graph_lower`
    draw any one of them;
  - E/P averages and the busiest core.

  With the GPU box on, the GPU rows and the mirrored GPU graph move there.
  The top border shows the host, clock, total power, battery and the live
  graph timespan (`live 2m`, or `zoom 1h` when zoomed). Rows the cores leave
  free take the pressure line, then the CPU split; a box without spare rows
  drops them (in the narrow layout, while the graph keeps three rows).
- **gpu** (`8`, off by default; GPU hosts only): one section per GPU with
  its name, utilization, temperature and power, a utilization history
  graph, a memory meter with its history, and a line of clocks, fan,
  encoder/decoder use, power against the limit and P-state, as far as the
  GPU reports them. A GPU with utilization only (such as a Raspberry Pi's
  V3D) gets the graph alone; when the box is too short, each GPU gets one
  row. Four GPUs are shown; the title says how many more there are
  (`+2 GPUs`).
- **mem:** a stacked bar and a stacked braille graph. macOS kinds are
  app/wired/comp/cache, Linux ones used/kernel/zram/cache, plus free and
  available. Under the legend, paging: pages swapped in and out a second,
  major faults (macOS: page-ins), the compressor against what it holds
  (`comp 6.7G (15G, 2.2×)`; Linux `zram`) and macOS decompressions
  (`dcmp 120/s`), from the left as far as they fit, wrapping onto a
  second row in a tall box. `mem_graphs = "split"` gives one graph per
  kind.
- **disks:** I/O rates, an `IO%` sparkline and Used/Free meters per
  filesystem, SMART health/wear badges (`ok 8%w`, `SMART WARN`) attached to
  volumes via their backing physical disk(s), ZFS pool and mdraid array
  health badges, plus swap (with pages in and out a second) and disks without
  a filesystem.
- **net:** download above the centre line and upload below it, with a rates
  box.
- **power:** total watts and what they cover, the battery, a power graph,
  each part against its limit or its share of the total, and the energy
  cost line.
- **proc:** the top processes with pid, program and command line, user,
  CPU %, memory, disk and network rates and watts (measured on macOS, an
  estimate from CPU share of package power on Linux and Windows). While
  zoomed into history on a daemon with `[top_procs]`, the box switches to
  recorded historical top processes (`c`/`m`/`d`/`V` sort by CPU, memory,
  disk, or GPU). On Linux hosts with `[cgroups]` configured, `U` toggles the
  per-unit historical series view. Pressing `G` (or
  tapping `Grp` in the box header) switches to **Group mode**, rolling up
  processes by Linux cgroup v2 container/systemd unit (`docker:<id>`,
  `podman:<id>`, `ctr:<id>`, `crio:<id>`, `lxc:<name>`, `nspawn:<name>`,
  `foo.service`, `session-2.scope`), macOS `.app` bundle, or Windows service
  host (`svc:<name>`), and falling back cleanly to program
  name for ungrouped processes — summing CPU %,
  memory, disk, net, watts, GPU %, VRAM, threads, and TIME+ with member
  counts (`x` expands members inline; `Enter` opens the group summary card
  with member PIDs; on hosts with more than 500 readable processes, the
  footer and detail card mark rollups as `top 500/<total>`). Pressing `Enter` in flat/tree mode opens the process
  detail card with cumulative totals, Linux cgroup/unit label, listening
  ports, and cross-platform per-process GPU % and VRAM (NVIDIA NVML on
  Linux and Windows, Linux DRM `fdinfo` for AMD/Intel, Apple GPU on
  macOS). Narrow boxes drop user, network, disk, energy and pid, never
  the sort column. The bottom border shows the position and how many
  processes could not be read.
- **sensors:** every temperature, fan, voltage, current and power reading,
  grouped and flowing down columns; when not all fit, each group shows its
  most urgent readings (an active alarm, the hottest, those nearest their
  limit) and a "+N" count.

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

## The ports view

`b` lists what listens on the host shown: one row per socket and the
process holding it, from the daemon's `t` request every 5 s (read here
while no daemon runs), as `bedside ports` prints it:

```
gpu-box · ports · 80 listening · 364 processes not readable
PROTO ADDRESS                   ▼PORT     PID PROGRAM         COMMAND
tcp   0.0.0.0                      22       - -
tcp   ::                         7443 4113604 demo-remote-con serve --state-dir /home/sam/.local/state/…
tcp   203.0.113.7                7777 1078135 bedside         daemon
udp   0.0.0.0                    5353       - -
```

- The title says how many sockets there are, and how many processes the
  daemon could not look into (another user's, without root): on Linux
  their sockets show without a process (`-`), on macOS without the root
  helper they are missing.
- `o` sorts by port (the default), `n` by program; the same key again
  reverses. `/` filters as you type on what the row shows (protocol,
  address, port, pid, program, command line); `Enter` keeps the filter,
  `Esc` clears it, and `Esc` again goes back.
- Narrow windows narrow the address and program columns, then leave out
  the command line (under about 70 columns) and the pid (under 56).
- At privacy 1 programs show as the process box shows them, command lines
  are left out, and addresses other than the wildcard and loopback ones
  are `addr 1`, `addr 2` …; at 2 every program is `process N`.

The process detail card (`Enter` on a process) lists the ports that
process listens on, from the same answers.

## The storage page

`S` in the `?` overlay opens the storage page for the host shown: its
disk limit on a slider, and the rows it is split into (docs/STORAGE.md,
"One disk limit per machine"):

```
╭─┐S storage · gpu-box┌───────────────────────────────────────────────┐× close┌╮
│ disk limit ‹ 256M ★auto ›   using 15.6 MiB now · levels off at ~256.0 MiB    │
│       ▼ now                      ◆      ★ 512M recommended                   │
│ ━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━━●──────┼─────┼──────┼──────┼─────┼──────┼ ∞ │
│ 8M    16M   32M    64M    128M  256M   512M   1G     2G     4G    8G         │
│ a limit, not reserved · auto caps at 256M (512M recommended for /)           │
│                                                                              │
│ detail          goes back          uses                                      │
│ every 2 s          7 days        21 MiB     auto                             │
│ every minute    1.4 years       151 MiB     auto                             │
│ every 15 min     10 years        76 MiB     auto                             │
│ ←→ scales every row · a row edit sets the limit                              │
│ ←→ change  ↑↓ row  tab goes back/uses  a auto  Enter review & apply  q close │
╰──────────────────────────────────────────────────────────────────────────────╯
```

- The top line is the disk limit, opened on the one in use: `256M ★auto`
  (the default: the recommended notch, `★`, or 256M when that is lower)
  unless one was set. `←`/`→` (or a click, a tap, or a drag along the
  slider) move it between 8M, 16M, 32M, 64M, 128M, 256M, 512M, 1G, 2G, 4G,
  8G (MiB and GiB) and no limit (`∞`), and every row's size scales with
  it by the same ratio, each within its minimum and ceiling; when every
  row is at an edge the limit stops there and the page says so ("disk
  limit can't go below 57M: every row at its minimum"). Coming back to
  where the edits started restores those settings, ★auto included. Above
  the slider, `▼` marks the use now, `◆` the size the settings shown
  settle at and `★` the recommended notch; the line below says why
  ("auto caps at 256M (512M recommended for /)"), or warns when the rows
  need more than the limit or the limit is below the minimum retention.
  The limit is a limit, not reserved space.
- Below it one row each for "every 2 s" (raw samples, named by the
  daemon's raw interval), "every minute" and "every 15 min": how
  far it goes back, what it uses, and whether it was set (`set`) or is the
  planner's (`auto`). `↓` moves into the rows, `tab` switches between
  "goes back" and "uses" (the focused one is shown `‹ … ›`), and `←`/`→`
  step it through its notches; the other value follows from the row's
  growth at once. A row edit sets that row, keeps the others, and makes
  the disk limit their sum: "disk limit 505M (set by every 2 s 90 d)".
  `a` on a row gives it back to the planner within the limit; `a` on the
  limit gives everything back (★auto). Tapping a value selects it,
  tapping it again steps it up, and the `‹` `›` around the selected value
  step it down and up. Below 80 columns the notch labels go first.
- `Enter` shows what changes and what would be deleted at once ("every
  2 s: goes back 30 days → 7 days; uses 90 MiB → 21 MiB; deletes 69.0 MiB
  older than 7 d", "disk limit: 256M ★auto → 505M (set by every 2 s 90 d);
  levels off at ~256.0 MiB → ~504.3 MiB"); `y` applies it, `n` or `Esc`
  goes back. `Esc` or `q` on the page closes it without writing anything.

Applying writes `[retention]` and `[budget]` into the host's config file,
nothing else in it, and the daemon reloads them. A daemon that says
`storage_cfg=1` in its info writes its own file when asked over its local
socket (docs/PROTOCOL.md, "Storage settings"), so this works for a host
reached through its socket, including a forwarded one; with an older
local daemon, or none, the TUI measures the files and writes the file
itself. Over TCP the page is read-only and names the command to run on
that host (`bedside storage --target auto`). A daemon built without
storage keeps its history in memory and has nothing to set; a bedside
built without the `storage` feature has no storage page.

## Colours

Colours and btop-view options live in bedside's own `~/.config/bedside/config.toml`
(`[btop]` and `[theme]` sections, docs/CONFIG.md#btop). The TUI reads
btop's own files only with `follow_btop` (by default, under Omarchy, whose
theme switcher changes btop's theme).
To import an existing `btop.conf` and its theme palette into `config.toml` once,
run `bedside import-btop` (unsupported `btop.conf` keys are reported and skipped).
It sets what `btop.conf` sets and keeps the rest; a theme it cannot find is
an error, and nothing is written. While btop's config is followed, an
option you change in bedside holds until bedside exits.

Built-in palettes: `default` (btop's), `dark`, `light`, `dusk`, `mono`
and `colorblind` (blue, yellow and orange, for red-green colour blindness),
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
Colours are 24-bit when `COLORTERM` is `truecolor` or `24bit`, and on
Windows also when it is not set; otherwise the 256-colour palette is used.
With `NO_COLOR` set (to anything but an empty value) the TUI draws without
colours, only bold and dim text; `--dump-ansi` keeps them.

## Hosts, cache and reconnecting

- Switching back to a host within `[cache] ttl` (15 minutes) shows its last
  graphs and values at once, marked "cached Ns ago", and fetches only the
  gap.
- A host whose data has not arrived yet shows "loading…", never the
  previous host's values.
- A dropped, silent or refused connection is retried with backoff from 1 s
  to 10 s in the single-host view, and from 2 s up to 5 minutes in the
  fleet view (offline multi-boot `machine` siblings stay paused with zero
  background probes while another OS profile of that machine is live, and
  wake immediately when the active OS drops). Long-offline, standby, and
  manually disconnected fleet hosts fold into a 1-row offline strip above
  the footer (`o` or click expands/hides them; `r` retries non-disconnected
  offline hosts). A connection the daemon refuses for too many failed
  attempts is tried again after 1 minute, then 2, up to 5; a rejected or
  missing token only when you press `r`. While the local daemon is down,
  the TUI samples by itself.
- Manually disconnected hosts (`disconnected = true` in `[hosts]`, toggled
  and auto-saved via `H` hosts settings or `D` on a picked fleet host) do
  not connect or auto-reconnect in either view, are skipped by
  `tab`/`shift-tab`, and stay off across restarts until manually
  reconnected (from `H`, `D`, or `r` while viewing that host).
- A `[hosts]` entry that is this machine is skipped, since the local socket
  already shows it.

## The terminal

Each frame is one write of what changed since the last, as a synchronized
update (mode 2026) where the terminal knows it. A live sample waits up to
0.1 s for the process and sensor rows that go with it, the fleet's hosts
share a frame when their samples arrive within 0.15 s, a moving pointer
redraws at most 30 times a second, and a window being resized is drawn once
it has kept its size for 40 ms. While a zoomed window's history is on its way,
the label says `loading 1w…` and no energy or cost is given. Samples that
never came (the host slept) are gaps in the live graphs. `BEDSIDE_STATS=1`
prints frames, bytes and CPU time on exit. Windows larger than 900 columns by
1000 rows are drawn up to that size. Accents that follow their letter as separate characters (macOS
stores file names so) are joined to it.

Pasted text (bracketed paste, mode 2004) is typed into the filter or prompt
that is open, up to its first line end, and otherwise dropped: it never runs
as keys.

While zoomed, the CPU graph's top row carries a tick (`▾`) for each of the
host's marks in the window: boots, daemon starts, suspends and the notes of
`bedside mark` (these in the highlight colour). With the pointer on its
column the graph says what it is; at privacy 1 and above a note's text is
not shown.

## Mouse and touch

Mouse reporting (SGR, xterm modes 1000/1002/1003/1006) is on only when the
output is a terminal, and turned off again on every exit, on `^Z` (back on
with `fg`), on `SIGTERM`/`SIGINT`/`SIGHUP`/`SIGQUIT`, on a crash signal and
on a panic.

- **Graph hover inspection:** moving the pointer over any graph or sparkline in
  both the single-host view (CPU/GPU, CPU/per-core/GPU temperature and
  utilization sparklines, dedicated GPU and VRAM sparklines, Memory
  stacked/split/pressure, Disk `IO%` sparklines and mirrored Disk I/O graphs,
  Network, Power, Ticker sparklines, and the Process detail CPU% sparkline) and
  the Fleet view (host card CPU/GPU graphs, collector-copy graphs, CPU/GPU row
  sparklines, and Fleet table CPU history sparklines) draws a single-column
  vertical crosshair (`┆`, or `|` in `tty` mode; `┼` / `+` on split dividers)
  highlighting the hovered Braille/Block column and displays the exact
  timestamp or relative age plus metric values at that column (using each
  host's own sample interval and staleness in Fleet, both live and zoomed
  history in single-host mode, showing `-` on gaps, and respecting privacy mode
  `p`). Moving the pointer off all graphs, pressing `Esc`, switching hosts or
  Fleet view modes (`e`, `v`, sort, filter), zooming/panning, scrolling, or
  opening an overlay clears the crosshair. Moving outside graphs or vertically
  within the same hovered column does not trigger a redraw.
- **Scrolling and clicks:** the wheel, a phone's swipe or a left-button drag
  scrolls (the fleet by card rows, the host page by 3 rows, the process list
  when the pointer is over it, and option lists in `?` / storage overlays). A
  click acts on release over the target it was pressed on: fleet cards open
  their host, the sort keys in the process box's border sort, and footer hints
  that name a key act as that key (`q quits` does not). Hold `Shift` to select
  text, or start with `--no-mouse` (config `mouse = false`).

`--dump` takes `--scroll N` (card rows in the fleet view, rows of a host
page) and `--keys`, which also takes mouse reports, e.g.
`--keys $'\e[<65;10;5M'` for one wheel step down at column 10, row 5, or
`--keys $'\e[<35;20;6M'` to inspect a graph column by hover.

## On a phone

<img src="phone.png" width="300" align="right" alt="bedside on an iPhone in the Rex app, portrait: the host page with CPU, memory, disks, network and power boxes stacked into one column">

From a phone, run the TUI in a terminal app over ssh, or open a Rex
session from the Rex phone app (e.g. one made by
`tools/showcase.sh --phone`). In portrait the host page stacks its boxes
into one column and becomes a page taller than the screen: swipe to scroll
it, tap a footer hint to act on it, and tap a fleet card to open that host.
The screenshot is `bedside --privacy 2` in the Rex iPhone app.

<br clear="right">

## Privacy for screenshots

`p` cycles the privacy level; `--privacy 1|2` sets it at start, and the
footer shows it.

- **Level 1** hides host names and IP addresses: hosts become `host 1`,
  `host 2` … by tab order, in every view and in status messages. It also
  shows everything that names the work as generic labels:

  | What | Shown as | Where |
  | --- | --- | --- |
  | programs started from a home directory (by their path or their command line's first word) | `process 1` … (other paths: the program's own name, `python3`) | process box, detail card, fleet cards' busiest program |
  | command lines and arguments, users | not shown | process box, detail card (`python3 (arguments hidden by privacy mode)`), ports view |
  | addresses a socket listens on, but the wildcard and loopback ones | `addr 1` … | ports view, detail card's ports |
  | filesystems mounted in a home directory | `fs 1` … | disks box, storage page |
  | other paths in a home directory (with spaces: up to their closing quote or the end of the clause) | `path 1` … | status line, storage page messages |
  | cgroup, container and systemd unit names | `group 1` … | process box (Group mode), detail card |
  | the dev build's branch | `development build` in the dev bar, nothing in the `?` banner | the dev bar, the `?` banner |

  Numbers are handed out the first time a value is seen and kept while
  the TUI runs, one count per kind: a host stays `host 2` and a program
  stays `process 1` across refreshes and views. Turning privacy off and on
  again keeps them. CPU, memory, cost, energy and durations stay visible.
- **Level 2** also hides CPU and GPU models, network interface names,
  disk and volume names (`disk1`), every program name
  (`process 3`, one number per name) and sensor labels (`cpu 2`, the second reading of its group); the
  Tailscale traffic label in the net box reads `vpn`.

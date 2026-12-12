# The terminal UI

`bedside` with no command opens the TUI on the local daemon (or another
one with `--host`); while no daemon runs it samples the machine by itself.
It has these views:

- **the host view** (below): CPU, memory, disks, network, power,
  processes, sensors and GPUs of one host, live or zoomed out to a month,
  with scrollback;
- **the fleet view** (`f`, `--fleet`): every host at once, as cards or a
  table, and a period view of energy, cost and tokens per host
  (docs/FLEET.md);
- **the jobs view** (`j`): agent-coord jobs, what they reserved and what
  they used (docs/JOBS.md);
- **the agents view** (`a`): coding-agent sessions and their tokens and
  cost (docs/CODING-AGENTS.md);
- **the alerts list** (`!`, docs/ALERTS.md) and **the storage page** (`S`
  in the `?` overlay, docs/STORAGE.md).

`?` over any view lists the keys of that view and the options, which are
saved to `[btop]` in the config file as you change them.

## Keys

| Key | Action |
|---|---|
| `q` | quit |
| `?` | help and options over any view: the keys of the view shown and the options (saved on change); in it `0` `1` `2` pick a panel preset (defaults, CPU and processes, everything but processes) and `S` opens the storage page |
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
| `/` `t` `x` | process box: filter by name / tree view / collapse the selected process's children in the tree |
| `Space` `u` `%` | process box: pause the list / keep the order (lazy sort) / memory as % |
| `i` / `I` | net box: cycle the interface shown / disk box: mirrored read and write graphs |
| `!` | the host's alerts, on hosts with alert rules (docs/ALERTS.md) |
| `↑` `↓` `PgUp` `PgDn` | scroll the jobs or agents list, else the process list while it is on screen, else a page taller than the window |
| `Home` `End`, `shift-↑` `shift-↓`, `shift-PgUp` `shift-PgDn` | scroll the page |
| `1`–`8` | show or hide individual panels in the btop view (`¹cpu`, `²mem`, `³disks`, `⁴net`, `⁵power`, `⁶proc`, `⁷sensors`, `⁸gpu`); saved as `panels` in `[btop]` |

Which panels show is up to you (`1`–`8`, `0` in `?` for the defaults, or
`panels` in `[btop]`, docs/CONFIG.md#btop), never the window size. When the panels you have on
need more rows than the window has, each keeps a readable height and the
host page scrolls: `PgUp`/`PgDn`, `Home`/`End`, `shift-↑`/`shift-↓`, the
wheel or a swipe anywhere but the process list, and `↑`/`↓` while the
process list is not on screen (or at either end of it). The footer shows
`▲ N rows` / `▼ N rows, M panels` and a thumb on the right border shows
where you are.

## The host view

The default view is modelled on [btop](https://github.com/aristocratos/btop).
It keeps bedside's own panels and adds a process box and a sensors box. It is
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
  The top border shows the host, clock, total power, battery and the sample
  interval, and `!2 alerts` while the host has active alerts.
- **gpu** (`8`, off by default; GPU hosts only): one section per GPU with
  its name, utilization, temperature and power, a utilization history
  graph, a memory meter with its history, and a line of clocks, fan,
  encoder/decoder use, power against the limit and P-state, as far as the
  GPU reports them. A GPU with utilization only (such as a Raspberry Pi's
  V3D) gets the graph alone; when the box is too short, each GPU gets one
  row.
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

## Colours

Colours and btop-view options live in bedside's own `~/.config/bedside/config.toml`
(`[btop]` and `[theme]` sections, docs/CONFIG.md#btop). The TUI reads
btop's own files only with `follow_btop` (by default, under Omarchy, whose
theme switcher changes btop's theme).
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

## Hosts, cache and reconnecting

- Switching back to a host within `[cache] ttl` (15 minutes) shows its last
  graphs and values at once, marked "cached Ns ago", and fetches only the
  gap.
- A host whose data has not arrived yet shows "loading…", never the
  previous host's values.
- A dropped, silent or refused connection is retried with backoff from 1 s
  to 10 s. While the local daemon is down, the TUI samples by itself.
- A `[hosts]` entry that is this machine is skipped, since the local socket
  already shows it.

## Mouse and touch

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
  `host 2` … by tab order, in every view and in status messages.
  The process box drops its user column and command lines.
- **Level 2** also hides CPU and GPU models, network interface names,
  disk and volume names (`disk1`, `vol1`), program names (`process 3`) and
  sensor labels (`cpu 2`); the Tailscale traffic label in the net box
  reads `vpn`.

Job labels are not masked. In the agents view and `bedside agents`, level 1
and above hide repository paths, worktrees, branches and session titles; the
client asks the daemon not to send them at all.

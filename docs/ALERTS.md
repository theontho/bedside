# Alerts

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

The metric is any series name ([PROTOCOL.md](PROTOCOL.md#series)) or a glob of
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
for the alerts with the `w` request ([PROTOCOL.md](PROTOCOL.md#alerts-w--w);
`bedside_client::Client::alerts`).

The `alerts` Cargo feature builds this in (docs/FEATURES.md); the
`bedside-lite` build includes it. Every key of `[alerts]` is in
[CONFIG.md](CONFIG.md#alerts-and-alertsrules).

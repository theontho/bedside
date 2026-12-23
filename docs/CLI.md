# Command line

`bedside --help` prints the same list. Running `bedside` with no command
starts the TUI (docs/TUI.md).

```
bedside [--host NAME|ADDR] [--token file:PATH|env:VAR]   TUI (local daemon by default)
       [--fleet] [--privacy 1|2] [--no-mouse] [--interval SECONDS]
       [--at T] [--zoom N]                          the history around T, at a zoom level (below)
       [--dump WxH | --dump-ansi WxH] [--ports]
       [--keys STR] [--scroll ROWS]                 one frame as text (with colours), then exit
       [--tz local|host|UTC|ZONE]                   time zone for days and times (config: tz)
bedside --version | --help
bedside daemon [--interval SECONDS] [--log FILE] [--windows-service]
                                                  collector + read-only API; --log: messages to
                                                  FILE (kept under 1 MiB), not stderr;
                                                  --windows-service: SCM mode on Windows
bedside status [--json]                           daemon, storage use per tier, projection;
                                                  exit status 1 when no daemon answers
bedside reload                                    daemon re-reads [retention], [budget] (or SIGHUP)
bedside storage [--target SIZE|auto|off] [--dry-run]
                                                  one total size for this machine's history (below)
bedside show [-n 30] [--until T] [--json | --ndjson]
                                                  the latest samples (up to T), one line each
bedside tail [-n 10] [--ndjson]                   the same, then follow new samples
bedside summary --since 7d [--until T] [--metrics a,b] [--json] [--tz Z]
                                                  avg/p5/p50/p95/max, time above thresholds,
                                                  kWh, cost, idle floor and its yearly cost,
                                                  cpu/load1/mem.used by local hour of day
bedside ports [--json] [--env A,B]                listening TCP and UDP sockets and their processes
bedside top [--at T | --since 1h] [--until T] [--sort cpu|mem|disk|gpu] [-n 10]
       [--json] [--tz ZONE]                       recorded top processes at a past time or over a range
bedside mark TEXT                                 keep TEXT as a note on now, with the history
bedside marks [--since 7d] [--until T] [--json] [--tz Z]
                                                  those notes, and the boots, suspends and
                                                  daemon starts
bedside export --since 2h [--until T] [--step 1m] [--metrics a,b] [--wall] [--tz Z]
       [--csv | --json | --ndjson]                  the recorded series (CSV unless asked)
bedside export --prom [--metrics a,b] [--wall]    the newest values as Prometheus text
bedside fsck [--repair]                           verify every chunk (CRC and decode); --repair: move
                                                  damaged ones aside (.vch.bad) and rebuild rollups from
                                                  finer data (the daemon must be stopped)
bedside connect --stdio                           the local daemon's protocol on stdin/stdout
bedside token add NAME | list | revoke NAME       API client tokens (docs/SECURITY.md)
bedside import-btop [--from PATH] [--theme T] [--dry-run]
                                                  import btop.conf + theme into config.toml
bedside service enable | disable | status | helper-plist [--system | --helper] [--dry-run] [--allow-env]
                                                  the daemon as a user service (or --system / --helper
                                                  Windows Service)
bedside macos-helper [--socket P] [--uid U] [--gid G] [--allow-env]
                                                  optional read-only root helper (macOS)
bedside win-helper [--socket P] [--windows-service]
                                                  optional read-only PerfLib V2 helper (Windows)
bedside completions bash|zsh|fish|powershell      a completion script for the shell
bedside man                                       this list as a man page (roff)
```

`bedside COMMAND --help` prints one command's lines and options. Options
may stand anywhere; `--` ends them, so that what follows is an argument.
Completions: `source <(bedside completions bash)` in `~/.bashrc`, the
same with `zsh` in `~/.zshrc`, `bedside completions fish >
~/.config/fish/completions/bedside.fish`, or `bedside completions
powershell | Out-String | Invoke-Expression` in the PowerShell profile.
The man page: `bedside man > ~/.local/share/man/man1/bedside.1`.

Every command except `import-btop`, `macos-helper`, `win-helper`,
`completions` and `man` also accepts
`--config PATH`, `--data DIR` and `--socket PATH`. The TUI, `show`, `tail`,
`summary`, `ports`, `top`, `marks` and `export`
also take `--host NAME|ADDR` (a `[hosts]` name or an address) and `--token
file:PATH|env:VAR` (the token for that `--host`, else its `[hosts]`
entry's).

`bedside --version` prints `bedside 0.4.0`, with `(without …)` naming any
Cargo features the build leaves out. A development build (built from a git
checkout that is not at the release tag; INSTALL.md, "Build from source")
prints `bedside 0.4.0dev`, `dev` in colour on a terminal unless `NO_COLOR`
is set, and the branch it was built from on the next line (the commit on a
detached HEAD, else the build time):

```
bedside 0.4.0dev
dev-build-version
```

`--since` and `--until` accept `30m`, `12h`, `7d`, `2w`, `3mo`, `1y`, or a
local time such as `2026-12-01`, `"2026-12-01 08:00"` or
`2026-12-01T08:00:30` (two digits each; anything else is an error).
Without them `summary` covers the last 7 days and `export` the last day,
both up to now.

**Time zones.** `--tz` (the TUI, `summary`, `export`, `marks`, `top`; the
config's `tz` sets the default) names the zone days and times are shown
in: `local` (this machine's, the default), `host` (the host's: its
daemon's `tz`, else its UTC offset), `UTC`, an IANA name
(`Asia/Kolkata`) or an offset (`+05:30`). A `--since`/`--until` date or
time is read in it. `summary` shows its range and the hour-of-day table
in it; `export` writes its `time` column as ISO 8601 with the offset
(`2026-12-08T14:00:05+01:00`) in it.

Each command takes only the options listed for it: an unknown option, one
the command does not use, a bad value (`--interval abc`, `-n 0`,
`--privacy 3`), an option given twice or one missing its value is an error (exit code 2)
that lists the options the command takes. A command that needs a Cargo
feature the build leaves out exits with code 2 and names the feature. The
TUI needs a terminal; without one, use `--dump WxH`.

`bedside --at T` opens the TUI with the history around T in the middle:
`2026-12-01` (that day), `"2026-12-01 14:30"`, `14:30` (the last one) or
`3h` (that long ago), in this machine's time, as the `@` prompt in the TUI
takes it. It shows a day as a day and a time in an hour, or at the level
`--zoom N` names (0 live, 1 an hour, 2 a day, 3 a week, 4 30 days, 5 90
days, 6 a year). A time still to come is an error (exit code 2).

`show`, `tail`, `summary` and `export` read through the daemon (the local
socket, or `--host`), which includes the current hour. Without a running
daemon they read the data directory directly, the current hour from the
write-ahead log, so right after a crash and reboot `bedside show` prints the
last seconds before it. On a machine running the history collector
(docs/COLLECTOR.md), `summary --host H`, `export --host H`, `marks --host H`,
and `top --host H` read the copy when H does not answer. `show` prints:

```
time      cpu% core% busy     u/s/io%  load availG swapG stall m/io disk r/w MB/s net rx/tx MB/s  tCPU      W   gpu W/°C/%
-- 2026-12-08
14:00:05    46   100    3     30/12/3   7.3   20.0   0.5     12/240       1.5/2.0        3.0/0.1    71     88    312/66/98
```

`core%` is the busiest core and `busy` the cores at or above 80 %;
`stall m/io` is memory and I/O stall in ms per second (Linux; on macOS the
column is `mem press`, the memory-pressure percentage); disk and network
are summed over physical disks and interfaces (not Tailscale or VPNs); `W`
is the whole Mac or the CPU package; the GPU is the first one.

`show -n` takes up to 100000 samples. `show --until T` prints the samples
up to a time, for a look at what led to an incident (`show --until
"2026-12-08 13:40" -n 60`); past the raw retention they are the 1-minute
averages. `tail` waits for the daemon when it stops answering (a restart,
an upgrade), says so once on stderr, and goes on from the last sample it
printed.

`summary` works on at most 50 000 buckets: the percentiles and "time
above" of a longer range are of the buckets' means, and the output names
their length. A short peak is averaged away in them, so where it matters
the line also says how much the time above can be at most: the time in
buckets whose maximum was above. A bucket is a whole number of the stored
tier's slots (docs/STORAGE.md), so energy and cost do not depend on the
tier. `summary --metrics` picks the series shown; the coverage and the
energy stay those of the machine. Series are those recorded in the time
asked for, also of a disk or GPU that is gone now (from a daemon that
cannot say what was recorded then, those it has now).

## export

`export` writes a `time` column (ISO 8601 with the UTC offset, in
the `--tz` zone) and a `unix` column, then one column per series: all
recorded in that time, also of devices gone since, but the per-core
`c.N`, or those `--metrics` names (names and globs, `cpu,g0.*`; `'*'` is
every series). A name that is no series and has no data in the range is
an error; a glob may match nothing.
`--wall` adds a `wall_w` column, the estimated power at the wall.

`--step` averages the samples into buckets of that size. One export
writes at most 200 000 rows: a `--step` that makes more is an error that
names the smallest that does not, and without `--step` the finest that
fits is used. A `--step` finer than what is stored for that time (the
sampling interval, or 1 or 15 minutes past the retention) gives a row per
stored value, and says so on stderr.

The forms (one of them; CSV without any):

- `--csv`: a header line, then a line per bucket with data; a series
  without a value there is an empty field.
- `--ndjson`: one JSON object a line: `time`, `unix`, each series by name
  (`null` without a value), and `wall_w` with `--wall`.
- `--json`: one document: `host`, `start`, `end` (Unix seconds), `step`,
  `tz`, `series` (each `name` and `unit`) and `rows`, the objects of
  `--ndjson`.
- `--prom`: the newest value of each series in Prometheus' text format
  (no `--since`, `--until` or `--step`): `bedside_series{host,series,unit}`,
  `bedside_sample_time_seconds{host}` and, with `--wall`,
  `bedside_wall_watts{host}`. It is for node_exporter's textfile
  collector; bedside listens on nothing for it. With no sample in the last
  two minutes it fails and writes nothing. Run it from a timer, through a
  temporary file so that a half-written one is never read:

```sh
d=/var/lib/node_exporter/textfile
bedside export --prom > "$d/.bedside.tmp" && mv "$d/.bedside.tmp" "$d/bedside.prom" || rm -f "$d/bedside.prom"
```

## storage

`bedside storage` shows how this machine's history is kept, in the
storage page's words: where the data directory is and how big its
filesystem is, the recommended disk limit and why, the limit in use
(`★auto` by default: the recommended one capped at 256M, followed as the
disk and growth change), and per row ("every 2 s", "every minute", "every
15 min") its use, growth per day, how far it goes back, what it
uses and whether it was set by hand (`set`) or not (`auto`). `--target`
edits the limit the way the TUI's storage page does (docs/STORAGE.md,
"One disk limit per machine"): `auto` gives the limit and every row back
to the planner; a size (512M, 2G; binary units) scales every row's size
by the same ratio, each within its minimum and ceiling (the limit stops
where every row is at one, and says so); `off` (no limit) keeps the rows.
It prints what changes and what would be deleted at once, then has the
local daemon write its config file and reload; `--dry-run` stops before
that.

```
$ bedside storage --target 1G --dry-run
data         /home/me/.local/state/bedside (on /: 1.8 TiB, 234.6 GiB free)
config       /home/me/.config/bedside/config.toml
recommended  data on / (1.8 TiB, 234.6 GiB free) → 512M; at default retention it needs ~385.7 MiB, estimated until growth is measured; auto caps at 256M
disk limit   256M ★auto → 1G, levels off at ~1022.0 MiB (a limit, not reserved)
detail              used     per day                goes back                  uses        now
every 2 s            0 B    ~3.0 MiB         7 days → 28 days       21 MiB → 84 MiB  auto
every minute         0 B  ~307.2 KiB    1.4 years → 5.8 years     158 MiB → 632 MiB  auto
every 15 min         0 B   ~21.5 KiB    10 years → 39.9 years      77 MiB → 306 MiB  auto
the open hour (the WAL) is outside the limit

dry run: nothing written
```

It works on the machine it runs on: over ssh, `ssh HOST bedside storage
--target 1G`. With no daemon running it writes the config file for the
daemon's next start; with a daemon that does not serve storage settings
(no `storage_cfg=1` in its info), it writes the file and runs `bedside
reload`. On Windows, storage planning, the TUI storage page, `reload` and
`mark` use only the configured pipe, never the monitoring fallback. Without a
per-user daemon, `storage --target` still writes your own config for next
start. To administer the system service, use an elevated shell and specify
`--socket \\.\pipe\bedside-system`; a reader gets `AdminRequired` instead of
a local file edit.

## Scripting and diagnostics

When diagnosing slowness, crashes, thermal or memory pressure or power use
on a host that runs the daemon, read what it recorded instead of sampling
in a loop:

- `bedside status`: is the daemon running, since when, how much is stored;
  in a script, its exit status (0: a daemon answered) or `--json`.
- `bedside show -n 30`: the last 30 samples, for a quick look at what is
  happening now (or, after a crash, what happened just before it).
- `bedside tail`: the same, then each new sample as it comes; for watching a
  workload run. Stop it with Ctrl-C.
- `bedside summary --since 24h --json`: per-series avg/p50/p95/max, % of
  time above thresholds, energy and cost, and cpu/load/memory by local hour,
  for "how has this machine been doing". Use `--since 7d` for longer
  patterns.
- `bedside export --since 2h --metrics 'cpu,cpu.max,stall.*' --csv`: the
  raw series of a window, for a closer look at one incident (`--since` and
  `--until` take local times such as `"2026-12-08 13:40"`).
- `bedside mark "new kernel"`: a note on this moment, so that a later look
  at the history says what changed then. The local daemon keeps it (one
  line, at most 200 bytes) as long as the longest `[retention]`.
- `bedside top [--at T | --since 1h] [--until T] [--sort cpu|mem|disk|gpu] [-n 10] [--json]`:
  query periodic recorded top-process snapshots (`[top_procs]`, on by default
  every 60 s). `--at T` shows the nearest recorded snapshot to `T` (e.g.
  `--at 03:00` or `--at "2026-12-08 13:40"`); `--since`/`--until` summarizes
  peak and average CPU, memory, disk I/O and GPU usage per `(user, name)` over
  the range. Reads from the daemon (`j`/`J`), local `top_procs/` files when no
  daemon runs, or the collector copy for an offline `--host`.
- `bedside marks --since 7d`: those notes, with the marks the daemon makes
  itself: the machine's boots, suspends of a minute or longer, and the
  daemon's own starts. Without a daemon it reads the file (or the collector
  copy for an offline `--host`). `--json`:
  `{"host", "marks": [{"t", "end", "kind", "text"}]}` (`end` is null except
  for a suspend).
- `bedside ports`: what listens on the host (each listening TCP socket and
  bound UDP socket, with its process and command line), from the daemon
  or, with none running, read in place; no `lsof` or `ss` needed. Other
  users' processes need a root daemon (or the macOS helper); without one
  the output says how many it could not read. `--env NAME,NAME` adds
  those environment variables of each process (an `ENV` column, `-`
  where they could not be read; values percent-encode `%`, spaces and
  control characters): from a local daemon, or over TCP from one whose
  `[api] proc_env` allows it (by default: with a token; docs/CONFIG.md); on
  macOS only for the daemon's own process unless the root helper runs with `--allow-env`,
  and then for its user's processes; on Windows for accessible own-user processes (from the PEB).

Add `--host NAME` to ask another machine's daemon. Running the daemon is
opt-in (`bedside service enable`); do not enable or disable it, change its
retention or delete its data unless asked.

## JSON output

Fields may be added; a consumer should ignore those it does not know. A
number that is not known is `null`. Times are Unix seconds.

`status` can still report the holders of a full daemon's slots on a trusted
local connection. It retries briefly if the diagnostic connection is busy.
If that fails, look for `connection refused (Full)` in the daemon log.

`status --json` (exit status as `status`: 0 when a daemon answered with
INFO, including `clients.full=1` on the diagnostic connection, else 1):

| Field | |
|---|---|
| `socket` | local address; on Windows, the pipe actually used on a successful connection, including fallback to the system service |
| `running` | a daemon accepted the connection on `socket` |
| `answered` | it gave its info; false also for a daemon of another protocol version |
| `error` | why not |
| `info` | the daemon's info, every key and value as strings; trusted local clients see slot usage and leading local PIDs in `info.clients` (docs/PROTOCOL.md) |
| `data_dir`, `wal_bytes` | the store read here, and its open hour's size |
| `storage` | `limit_bytes` (`null`: no limit), `limit_auto`, `bytes`, `steady_bytes`, and `tiers`: `tier` (`raw`, `1m`, `15m`), `files`, `bytes`, `bytes_per_day`, `oldest`, `retention_s`, `budget_bytes`, `goes_back_days`, `set` (by hand). `null` when nothing is on disk, or this build cannot read it |
| `collector` | with a collector: per host `host`, `configured`, `pulled`, `until`, `files`, `bytes`, `error` |

`summary --json`:

| Field | |
|---|---|
| `host`, `start`, `end`, `start_iso`, `end_iso`, `tz` | the range (`start` aligned down to a bucket) |
| `step`, `tier`, `coverage_pct` | the buckets' seconds, the tier read, the share of `cpu` samples there |
| `series` | `name`, `unit`, `avg`, `p5`, `p50`, `p95`, `max`, `threshold`, `above_pct` (share of time above it, by the buckets' means), `above_max_pct` (share in buckets whose maximum was above: the most it can be) |
| `energy` | `kwh`, `avg_w`, `covered_s`, `cost`, `currency`, `idle_w`, `idle_kwh_year`, `idle_cost_year`, `method` (`system`, `estimate`, `none`) |
| `by_hour` | per series (`cpu`, `load1`, `mem.used`) 24 means by hour of day |
| `thresholds` | the `[thresholds]` in effect: `pattern`, `limit` |

`ports --json`: `t`, `complete` (every process could be read),
`unreadable` (how many could not), `more` (sockets left out), `source`,
and `listening`, each with `proto`, `addr`, `port`, `pid`, `ppid`, `uid`,
`name`, `args`, and with `--env` an `env` object; `env` at the top says
whether they were sent.

`show --json`: `host`, `interval` and `samples`; `show --ndjson` and `tail
--ndjson` write the samples one a line. Each has `time`, `unix` and the
series the table is made of, by name.

`top --json`: `host`, `start`, `end`, and `snapshots`, each with `t` and
`procs` (`pid`, `user`, `name`, `cpu`, `mem`, `rd`, `wr`, `gpu`, `gpu_mem`).

## Over SSH

`bedside connect --stdio` carries the protocol between its stdin and stdout
and the host's local daemon socket. A client that already reaches a host
over SSH runs `ssh HOST bedside connect --stdio` and talks to that host's
daemon through it: no TCP listener, no token, and SSH authenticates and
encrypts the traffic. It ends when the client closes its end. The history
collector (`ssh` in `[collector.host.NAME]`) and programs built on
bedside-client use it; INSTALL.md says how to make `bedside` reachable in
the non-interactive shell ssh starts.

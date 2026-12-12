# Command line

`bedside --help` prints the same list. Running `bedside` with no command
starts the TUI (docs/TUI.md).

```
bedside [--host NAME|ADDR] [--token file:PATH|env:VAR]   TUI (local daemon by default)
       [--fleet] [--discover] [--privacy 1|2] [--no-mouse] [--interval SECONDS] [--style btop]
       [--dump WxH | --dump-ansi WxH] [--zoom N] [--jobs | --agents]
       [--keys STR] [--scroll ROWS]                 one frame as text (with colours), then exit
bedside --version | --help
bedside daemon [--interval SECONDS] [--log FILE]  collector + read-only API; --log: messages to
                                                  FILE (kept under 1 MiB), not stderr
bedside status                                    daemon, storage use per tier, projection
bedside reload                                    daemon re-reads [retention], [budget], [alerts] (or SIGHUP)
bedside show [-n 30]                              the latest samples, one line each
bedside tail [-n 10]                              the same, then follow new samples
bedside summary --since 7d [--json]               avg/p5/p50/p95/max, time above thresholds,
                                                  kWh, cost, idle floor and its yearly cost,
                                                  cpu/load1/mem.used by local hour of day
bedside jobs [--since 7d] [--by label|as|repo] [--json]
bedside agents [--since 7d] [--by kind|repo|model|day] [--json] [--privacy 1]
bedside agents --live [--json] [--privacy 1]      running coding-agent sessions
bedside agents-backfill [--since 30d] [--apply] [--days-only]
                                                  rebuild the tok.*/ses.* series from the agents' logs
bedside prices [--defaults]                       the agent price table in use, or the default file
bedside alerts [--json]                           active and recent alerts (docs/ALERTS.md)
bedside ports [--json] [--env A,B]                listening TCP and UDP sockets and their processes
bedside discover [--json]                         daemons on the local network that advertise themselves
bedside export --since 2h [--until T] [--step 1m] [--metrics a,b] [--wall] --csv
bedside fsck                                      verify every chunk (CRC and decode)
bedside connect --stdio                           the local daemon's protocol on stdin/stdout
bedside token add NAME | list | revoke NAME       API client tokens (docs/SECURITY.md)
bedside import-btop [--from PATH] [--theme T] [--dry-run]
                                                  import btop.conf + theme into config.toml
bedside service enable | disable | status | helper-plist [--dry-run]
                                                  the daemon as a user service (opt-in)
bedside macos-helper [--socket P] [--uid U] [--gid G]   optional read-only root helper (macOS)
```

Every command except `import-btop` and `macos-helper` also accepts
`--config PATH`, `--data DIR` and `--socket PATH`. The TUI, `show`, `tail`,
`summary`, `jobs`, `agents`, `alerts`, `ports` and `export` also take
`--host NAME|ADDR` (a `[hosts]` name or an address) and `--token
file:PATH|env:VAR` (the token for that `--host`, else its `[hosts]`
entry's).

`--since` and `--until` accept `30m`, `12h`, `7d`, `2w`, `3mo`, `1y`, or a
local time such as `2026-12-01` or `"2026-12-01 08:00"`.

Each command takes only the options listed for it: an unknown option, one
the command does not use, a bad value (`--interval abc`, `-n 0`,
`--privacy 3`) or an option missing its value is an error (exit code 2)
that lists the options the command takes. A command that needs a Cargo
feature the build leaves out exits with code 2 and names the feature. The
TUI needs a terminal; without one, use `--dump WxH`.

`show`, `tail`, `summary` and `export` read through the daemon (the local
socket, or `--host`), which includes the current hour. Without a running
daemon they read the data directory directly, the current hour from the
write-ahead log, so right after a crash and reboot `bedside show` prints the
last seconds before it. On a machine running the history collector
(docs/COLLECTOR.md), `summary --host H` and `export --host H` read the copy
when H does not answer. `show` prints:

```
time      cpu% core% busy     u/s/io%  load availG swapG stall m/io disk r/w MB/s net rx/tx MB/s  tCPU      W   gpu W/°C/%
-- 2026-12-08
14:00:05    46   100    3     30/12/3   7.3   20.0   0.5     12/240       1.5/2.0        3.0/0.1    71     88    312/66/98
```

`core%` is the busiest core and `busy` the cores at or above 80 %;
`stall m/io` is memory and I/O stall in ms per second (Linux; on macOS the
column is `mem press`, the memory-pressure percentage); disk and network
are summed over physical disks and interfaces (not Tailscale or VPNs); `W`
is the plug, the whole Mac, or the CPU package; the GPU is the first one.

`export --wall` adds a `wall_w` column, the estimated power at the wall.
`--step` averages the samples into buckets of that size.

## For agents

When diagnosing slowness, crashes, thermal or memory pressure or power use
on a host that runs the daemon, read what it recorded instead of sampling
in a loop:

- `bedside status`: is the daemon running, since when, how much is stored.
- `bedside show -n 30`: the last 30 samples, for a quick look at what is
  happening now (or, after a crash, what happened just before it).
- `bedside tail`: the same, then each new sample as it comes; for watching a
  job run. Stop it with Ctrl-C.
- `bedside summary --since 24h --json`: per-series avg/p50/p95/max, % of
  time above thresholds, energy and cost, and cpu/load/memory by local hour,
  for "how has this machine been doing". Use `--since 7d` for longer
  patterns.
- `bedside export --since 2h --metrics 'cpu,cpu.max,stall.*' --csv`: the
  raw series of a window, for a closer look at one incident (`--since` and
  `--until` take local times such as `"2026-12-08 13:40"`).
- `bedside jobs --since 7d`: what each agent-coord job reserved and what it
  used (cores, memory, GPU, energy), to size `--cores`/`--mem`.
- `bedside agents --since 7d --by repo`: coding-agent tokens and estimated
  cost per repository (or `--by kind|model|day`); `bedside agents --live`:
  the sessions running now.
- `bedside alerts`: the alerts that are active and those that fired lately,
  on hosts with alert rules.
- `bedside ports`: what listens on the host (each listening TCP socket and
  bound UDP socket, with its process and command line), from the daemon
  or, with none running, read in place; no `lsof` or `ss` needed. Other
  users' processes need a root daemon (or the macOS helper); without one
  the output says how many it could not read. `--env NAME,NAME` adds
  those environment variables of each process (an `ENV` column, `-`
  where they could not be read; values percent-encode `%`, spaces and
  control characters): from a local daemon only, never over TCP; on
  macOS only for the daemon's own process unless the root helper runs,
  and then for its user's processes; not on Windows.
- `bedside agents-backfill --since 30d`: compare the stored token series
  with a fresh count of the agents' logs; `--apply` (daemon stopped)
  rewrites them from the logs, filling hours the daemon missed and dropping
  what a tracker bug counted. Rewritten chunks are copied to
  `<data>/backfill-backup-<time>/` first. It also adds the per-day totals
  of days before the oldest one kept, from the logs still on disk;
  `--since 400d --days-only` does only that (no token series).

Add `--host NAME` to ask another machine's daemon. Running the daemon is
opt-in (`bedside service enable`); do not enable or disable it, change its
retention or delete its data unless asked.

## Over SSH

`bedside connect --stdio` carries the protocol between its stdin and stdout
and the host's local daemon socket. A client that already reaches a host
over SSH runs `ssh HOST bedside connect --stdio` and talks to that host's
daemon through it: no TCP listener, no token, and SSH authenticates and
encrypts the traffic. It ends when the client closes its end. The history
collector (`ssh` in `[collector.host.NAME]`) and programs built on
bedside-client use it; INSTALL.md says how to make `bedside` reachable in
the non-interactive shell ssh starts.

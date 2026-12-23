# The history collector

Every bedside daemon keeps only its own history. A host that is switched
off, down or wiped takes its history with it, and `summary --host`,
`export --host` and the fleet view's graphs and period totals have nothing
to show for it. The collector (#134) is an optional mode of one daemon: it
pulls the other hosts' history over the ordinary protocol, keeps a copy in
its own store, and the commands and the fleet view on that machine read
the copy when a host does not answer.

It is built in by default (Cargo feature `collector`, docs/FEATURES.md)
and off unless `[collector]` turns it on.

## Configuration

```toml
[collector]
enabled = true          # default: on when `hosts` or a [collector.host.NAME] names a host
hosts = ["nas", "gpu-box"]   # names to pull; default: every [hosts] entry and [collector.host.NAME]
every = "15m"           # time between rounds (1m to 1d)
concurrency = 4         # hosts pulled at once, one connection each (1 to 64)
budget = "2G"           # disk for every host's copy together ("off": none)
retention_1m = "90d"    # how long each tier is kept ("0": not pulled)
retention_15m = "5y"
catchup = "7d"          # the most 1-minute history pulled from a host in one round
pause_ms = 50           # pause between two requests to a host
# dir = "~/collected"   # default: collector/ in the data directory

# per host: how to reach it, and its own retention
[collector.host.pi]
ssh = "pi.lan"          # pull over `ssh pi.lan bedside connect --stdio`
retention_15m = "0"

[collector.host.winbox]
ssh = "user@winbox"
ssh_shell = "auto"      # "auto" (default: POSIX, then cmd, then PowerShell), "posix", "cmd" or "powershell"
# ssh_bin = "C:\\Tools\\bedside.exe"

[collector.host.far]    # a host that is not in [hosts]
addr = "203.0.113.5:7777"
token = "file:~/.config/bedside/keys/far"
```

A host is reached as its `[collector.host.NAME]` section says (`ssh`, or
`addr` and `token`), else as its `[hosts]` entry says (TCP with its token,
or a socket path), else by its name as an address. A host's TCP connection
with a token is encrypted (docs/SECURITY.md, "Encryption"), also when
`[collector.host.NAME]` gives another `addr`. No new listener is
needed on the hosts: TCP uses the daemon's `[api] listen` and the token
the TUI already uses, and `ssh` needs nothing but bedside installed there
(docs/PROTOCOL.md, "Over a byte stream"). This daemon itself is left out:
an entry for its own socket, or for an address of this machine on a port
it listens on (a `[hosts]` entry for the machine's tailnet address).
Of two names that differ only in letter case (`Pi` and `pi`) the second
is left out with a message: their copies would be one directory on a
volume that ignores case. Settings are read at start; change them with a
restart (`bedside reload` re-reads only `[retention]` and `[budget]`).

## What a round does

Every `every` seconds (the first round at start) each host is pulled, at
most `concurrency` at once, each over one connection that is closed at the
end of its pull:

1. The info (`i`): its `proto` must be this build's, its `machine_id`
   (when it sends one) that of the machine the copy is of, so that a name
   pointed at another machine does not mix two histories; and it is kept as the
   copy's `info` (sampling interval, power parameters, GPU names, and any
   Linux container quota keys such as `container`, `cgroup.cpu_quota` and
   `cgroup.mem_limit`; when a Linux container has cgroup v2 quotas, the
   pulled `cpu` and `mem.*` series already reflect those container limits).
2. A subscription (`s`) for the directory (the series to pull) and one live
   sample, whose time is the host's clock: a bucket is complete when its end
   has passed there (minus two sampling intervals), so a clock a little off
   this machine's does not cut buckets short. A host whose clock is more
   than 5 minutes off (and two sampling intervals) is not pulled until it
   agrees, with the error in `bedside status`.
3. History queries (`c`) of each tier the host is kept for: 1-minute
   buckets (`step` 60) and 15-minute buckets (`step` 900), from where the
   last round got to up to the last complete bucket. A query covers at most
   one chunk of the tier (a day, a week) and as many series as fit in an
   8 MiB answer, so a big host takes several queries, never one over the
   daemon's 16 MiB limit; `pause_ms` lies between two queries.
4. The answers are merged into rollup chunks of the copy (below). A bucket
   the host has no data for keeps what the copy has, so a host that lost
   or wiped its history does not erase the copy. A 1-minute query that the
   host answered from its 15-minute tier (older than its own 1-minute
   retention) is not stored: the 15-minute pull has that span. An answer
   that does not match its query in any other way is an error, and the span
   is asked for again.
5. When the host advertises `marks` or `top-procs`, the collector also pulls
   its marks (`m`) and recorded top-process snapshots (`j`) into the copy
   (`marks` and `top_procs/YYYY-MM-DD.tsv`), deduplicated on disk and expired
   by retention in the same pass as series chunks.
6. The `state` file records where each tier (and `next.top`) got to after
   every chunk, so an interrupted round resumes where it stopped. Each tier
   is pulled by itself: an error in one does not hold up the other.

The first pull of a host looks for where its history starts (one query of
`cpu` and `mem.total` in day buckets over the retention) and starts there,
so a host with a week of history costs a week, not the 90 days of the
retention. After an outage (the host's or the collector's) a round pulls
at most `catchup` of 1-minute history and 15 times as much of the
15-minute tier per host, oldest first; the rest follows in the next
rounds. `bedside status` shows each host's progress.

A host that fails is tried again in the next round; from the second
failure in a row on, after twice as long each time, up to an hour (or
every round, when rounds are further apart). Its error goes to the log
when it changes, not every round. A request is given up after 60 s of
silence or 10 minutes in all, the wait for a host's first sample after at
most 60 s, so a host that hangs does not hold up the others for long.

### Multi-boot siblings and manually disconnected hosts

The collector honours `[hosts]` `disconnected = true` and `machine = "..."`
groups (docs/CONFIG.md, docs/FLEET.md):

- **Manually disconnected (`disconnected = true`)**: never dialed by the
  collector (no connection attempts or error logs), while any previously
  pulled copy keeps its configured retention and budget accounting.
- **Multi-boot groups (`machine = "..."` with 2, 3, or more hosts)**:
  all targets sharing a non-empty `machine` group are scheduled together so
  siblings never race under `concurrency`. Once one OS in the group is
  successfully pulled, its offline siblings are skipped on subsequent rounds
  (zero dials, zero error logs, and their `state` files stay clean). When the
  active OS becomes unreachable (for example, rebooting Windows to Linux),
  the collector immediately probes the remaining non-`disconnected` siblings
  in that same round (bypassing prior backoff) so collection fails over
  without missing a round. On a fresh daemon start, the collector probes the
  most recently pulled sibling first. Single-host `machine` entries behave
  like ordinary ungrouped hosts.
- **Copy safety (`machine_id`) stays separate**: each OS profile still keeps
  its own copy directory and daemon `machine_id` check (`state`'s `machine`
  key); a `machine_id` mismatch or other post-connect error is always
  recorded and reported, never hidden as standby.

After every round the retention of each copy (its host's, or the defaults
for a copy whose host is no longer configured) and then the `budget` are
enforced: while all copies together are over it, the oldest file of the
host and tier that is furthest through its retention is deleted, as
`[budget] total` does in the store (docs/FORMAT.md); the newest file of a
host's tier and any file whose span reaches the present are never deleted.
When those alone are over the budget, the log says so once. As in the
store, after a gap of a week or more in what all the copies hold, time
retention goes by the time before the gap until a day of history is stored
after it: a clock that jumped ahead does not empty the copies.

To pull a host's whole history again (its past changed, say from a
restored backup), delete its `state` file: the next round starts from the
beginning of what the host has. Buckets the host no longer has stay in the
copy. The same makes the collector accept another machine under the name;
to keep the two apart, move the host's directory away instead.

Bounds: at most `concurrency` connections are open at once and one per
host (a fleet of thousands of hosts stays far under a TCP connection
budget); memory is one answer per pulled host (at most 8 MiB, typically
3 MB for a day of 130 series) plus the chunk being rewritten; disk is the
budget.

## On disk

```
<data>/collector/<host>/        <host>: the config's name, every byte but
                                letters, digits, `_`, `-` (and `.` after
                                the first) as `%XX`
  1m/<start>.vch                1-minute rollup chunks (one day each)
  15m/<start>.vch               15-minute rollup chunks (one week each)
  marks                         the host's marks (when the host serves them)
  top_procs/YYYY-MM-DD.tsv      recorded top-process snapshots (when served)
  info                          the host's info at the last pull
  state                         next.1m, next.15m, next.top (the next cursor),
                                ok, tried (Unix seconds), err, host,
                                machine (the host's machine_id), bytes
```

The chunks are the store's own rollup chunks (docs/FORMAT.md), written
atomically the same way, so `bedside chunk-stats` reads them and the
store's query code serves them. The copy has no raw tier: it is read at
1-minute resolution at best.

## Reading the copy

On the collector's machine (the same config):

- `bedside summary --host H`, `bedside export --host H`, `bedside marks --host H`,
  and `bedside top --host H`, when H does not answer, say so on stderr and read
  the copy; the report's host line reads `H (collector copy, pulled 12m ago)`.
  Without a copy they fail as before. The step is at least the copy's tier at
  the start of the range (1 or 15 minutes).
- The fleet view shows a card for a host that does not answer (or stopped
  answering while the view was open) with the
  copy's last hours of CPU history and when it was pulled; the table its
  CPU history; and the period view (`e`) its energy and cost over the
  period from the copy. Such a host is marked `(copy)` by its name.

## Measured

2026-12-12, a scratch collector on the Mac (M1 Pro) pulling the running
daemons of a desktop (Ryzen 5600X, 136 series) and a mini PC (Ryzen
5350GE, 102 series) over `ssh HOST bedside connect --stdio` on the tailnet,
plus a scratch daemon on the Mac (68 series), into a scratch data
directory:

- First round (each host's whole history, 6.5 days): 3 hosts in 2.5 s, 26
  queries, 40 MiB of answers (`C` frames; less on the wire): about 600
  series-days per second, mostly ssh and the answers' transfer.
- Each later round: 2 queries per host, a few KB.
- On disk: 0.43 MB per host-day for a desktop and 0.35 MB for
  a mini PC (the 1-minute tier; the 15-minute tier adds about 15 KB a
  day), the same size as the hosts' own 1-minute chunks. The copy's
  buckets are the host's: `export --step 1m` from the copy and from the
  host give identical CSV.
- Cost on the pulled daemons: five back-to-back full pulls (6.5 days each)
  added 0.24 s of CPU on a desktop and 0.18 s on a mini PC over
  their idle use in the same time: about 0.04–0.05 s per full history;
  an incremental round is below what `/proc/PID/stat` resolves.

## Not done (yet)

- The copy is read on the collector's machine only; other machines' TUIs
  and the protocol cannot ask a collector for another host's history.
- The single-host view (`--host H` of the TUI) does not fall back to the
  copy; the fleet view and the reports do.
- Series a host no longer has in its directory (a disk removed before the
  host was first pulled) are not pulled from its past.
- No raw tier: the copy has 1-minute buckets at best.

# bedside storage format (version 1)

This document specifies everything bedside writes to disk, precisely enough to
re-implement a compatible reader or writer in another language. All integers
are **little-endian**. "varint" is unsigned LEB128 (7 bits per byte, low
groups first, high bit = continuation, at most 10 bytes, value < 2^64).
"svarint" is a varint of the zigzag-encoded signed value. CRC32 is the IEEE
802.3 polynomial (reflected 0xEDB88320, init 0xFFFFFFFF, final xor
0xFFFFFFFF; the zlib/PNG CRC).

```
zigzag(v)   = (v << 1) ^ (v >> 63)            (arithmetic shift, 64-bit)
unzigzag(u) = (u >> 1) ^ -(u & 1)
```

## Data model

A **series** is a named sequence of samples, e.g. `cpu`, `g0.pw`,
`n.eth0.rx`. Each series has a fixed integer **scale**; a stored value `s`
means the real value `s / scale` (for example `cpu` has scale 10, so `457`
is 45.7%). Values are signed 64-bit integers in files and are limited to the
i32 range on the wire and in the WAL. A slot may be **missing** (not
measured). Series names and units are listed in
[PROTOCOL.md](PROTOCOL.md#series). A new series is only a new name in the
files (an entry in chunks, a `D` record in the WAL): files written before
it existed simply have no entry for it and read as missing there, and older
readers skip names they do not know, so adding series never changes the
format version.

What is stored and what is not: temperatures, fans (`fan.N`), battery
power (`batt.w`) and the hottest motherboard sensor (`t.board`) are series.
The full sensor list (every voltage, current and SMC/hwmon reading) and the
process list are **live only**, served on request (`n`, `p`) and never
written: processes are an unbounded set of short-lived string keys (a
series per pid would grow the directory without limit and mostly store
zeros), and per-rail readings are noisy, numerous (hundreds of SMC keys on a
Mac) and mostly unchanging, so storing them would multiply the size of the
raw tier for little history worth having. The slow-moving readings people
look back on (fans, board and battery) are stored.

Time is Unix seconds (UTC). Data are kept in three **tiers**, each split into
fixed, epoch-aligned **chunks** (`chunk_start = t - t mod chunk_secs`):

| tier  | slot interval        | chunk length | default retention | columns per series   |
|-------|----------------------|--------------|-------------------|----------------------|
| `raw` | sampling interval (2 s macOS, else 1 s; 1 s when it is under a second) | 3600 s (1 h) | 30 days  | 1: value      |
| `1m`  | 60 s                 | 86400 s (1 day) | 2 years       | 4: n, min, avg, max  |
| `15m` | 900 s                | 604800 s (7 days) | 10 years    | 4: n, min, avg, max  |

A daemon whose `interval` is under a second (0.1 to 0.5 s) still stores
one sample a second: the first of each second, at its slot's time, with
the readings a later sample of that second has and the first lacks (a
collector takes some only now and then, such as the process count every
30 s). Times stay
whole seconds everywhere in the store, so the files, the WAL and history
queries are the same at any interval. The faster samples go to live
clients only, with their milliseconds (docs/PROTOCOL.md, "Live sample
times"): storing them would multiply the raw tier's size by up to ten for
readings few look back on at that grain, and every reader of the store
(rollups, queries, `fsck`, the collector) would need finer slots. The
stored sample's rates cover the sample period before it (a quarter of a
second at 0.25), not the whole second, so they are noisier than at 1 s.

Retention is configurable (`[retention]` in the config). A chunk is deleted
when its whole span is older than `now - retention`.
Size budgets (`[budget]`; none by default) then delete whole files, oldest
first, from a tier or jobs/ over its budget, and while all four together
are over `total`, the oldest deletable file of the category whose oldest
file is furthest through its retention (`(now - start) / retention`, ties in
raw, 1m, 15m, jobs order). The newest file of each kind and any file whose
span reaches `now` are never deleted (`src/budget.rs`).

## Directory layout

```
<data>/                      default $XDG_STATE_HOME/bedside or ~/.local/state/bedside
  lock                       flock(2) held by the running daemon
  wal                        write-ahead log of the open raw chunk
  wal.<n>                    WAL of a sealed hour not yet stored (a full disk)
  generation                 counts changes to sealed chunk files (one byte each)
  raw/<start>.vch            sealed raw chunks (start = Unix seconds, decimal)
  1m/<start>.vch             1-minute rollup chunks
  15m/<start>.vch            15-minute rollup chunks
  *.vch.bad                  chunks that failed to decode, moved aside (never read)
  jobs/<day_start>.vjs       per-job series blocks (agent-coord leases)
  jobs/YYYY-MM.jsonl         per-job summaries, one JSON object per line
  jobs/live.state            accumulators of running jobs (text)
  agents/state               coding-agent log offsets and per-day totals (text)
  agents/journal             changes since agents/state was written (text)
  agents/seen                Claude responses already counted (text)
  agents/days                per-day totals older than three days (text)
  agents/cold                logs not written for a week (text)
  alerts                     active and recently cleared alerts (text)
  collector/<host>/          another host's history, pulled by the collector
                             (docs/COLLECTOR.md): 1m/ and 15m/ rollup chunks
                             as above, `info` and `state` (text)
```

Every complete file is written atomically: write `.tmp-<name>`, fsync,
rename over `<name>`, fsync the directory. Readers ignore `.tmp-*`; one left
by a crash is an unfinished write and may be deleted.

"fsync" here and below means `fcntl(F_FULLFSYNC)` on macOS (falling back to
`fsync()` where the file system refuses it), since a plain `fsync()` there
leaves the data in the drive's write cache, and `fsync()` elsewhere. bedside
syncs at these points: the WAL every `fsync_seconds`, each
atomically written file and then its directory, and each append to a job
file (`.vjs`, `.jsonl`). The WAL is the exception on macOS: it uses
`fcntl(F_BARRIERFSYNC)`, a write barrier without the full drive cache
flush, since its replay drops a torn tail anyway; a power loss can cost
the last seconds of the open hour, as a crash can.

## Chunk file (`.vch`)

```
offset size  field
0      4     magic "VTLC"
4      2     u16 version = 1
6      1     u8 kind: 0 = raw, 1 = rollup
7      1     u8 reserved = 0
8      8     i64 start          chunk start, Unix seconds
16     4     u32 interval       seconds per slot
20     4     u32 slots          slots per column (chunk_secs / interval)
24     4     u32 nseries
28     ...   nseries entries
end-4  4     u32 CRC32 of every preceding byte of the file
```

Entry:

```
varint name_len, name bytes (UTF-8; a reader should not reject a chunk
                              only because a name is not valid UTF-8)
varint scale                  (>= 1)
u8     ncols                  1 for raw, 4 for rollup
varint body_len
body   ncols encoded columns, back to back (column encoding below)
```

Readers must check magic, version, CRC, `ncols` against `kind`, and that
every column decodes to exactly `slots` slots. Entry order is not significant;
names are unique within a file. Writers may omit series that have no present
value in the chunk; readers treat an absent series as all-missing.

### Rollup columns

For bucket `b` (time `start + b*interval`), the four columns hold:

- `n`: number of raw samples aggregated (0 or missing means no data).
- `min`, `max`: minimum and maximum raw stored value.
- `avg`: arithmetic mean of the raw stored values, rounded half up:
  `floor((2*sum + n) / (2*n))`.

All four are in the series' scale. If a raw window was recorded with a
different scale than the rollup chunk, values are converted with
`round(v * to_scale / from_scale)`. Rollups are always computed from raw data
(both `1m` and `15m` are built from the sealed raw hour, not from each other).
A bucket is written by exactly one raw hour, because hour boundaries are also
1-minute and 15-minute boundaries.

## Column encoding

A column encodes `slots` slots, each a signed 64-bit value or missing.

```
presence:  varint nruns, then nruns varints: run lengths that alternate
           present, missing, present, ... starting with PRESENT
           (the first run may be 0). Runs sum to `slots`.
mode:      u8
payload:   depends on mode; covers only the present values, in order
```

Let `v[0..k)` be the present values.

| mode | name              | payload |
|------|-------------------|---------|
| 0    | empty             | nothing (k must be 0) |
| 1    | constant          | svarint `v[0]` (all values equal) |
| 2    | frame-of-reference| svarint `lo = min(v)`; words of `u[i] = v[i] - lo` (as unsigned) for i in 0..k |
| 3    | delta             | svarint `v[0]`; words of `zigzag(v[i] - v[i-1])` for i in 1..k |
| 4    | delta-of-delta    | svarint `v[0]`; if k >= 2: svarint `d1 = v[1] - v[0]`, then words of `zigzag(d[i] - d[i-1])` for i in 2..k with `d[i] = v[i] - v[i-1]` |

"words of x" is: `varint nwords`, then `nwords` u64 **Simple-8b** words that
decode to exactly the listed number of values (which may be 0, giving
`nwords = 0`). In mode 4 with k = 1 the word count is still present (0).
Arithmetic is wrapping 64-bit. The encoder tries modes 2, 3 and 4 and keeps
the shortest (ties: the earlier mode); any mode is valid to a reader.

### Simple-8b

Each u64 word: selector in bits 60..63, payload in bits 0..59. Values are
packed starting at bit 0 (value j occupies bits `[j*bits, (j+1)*bits)`).

| selector | 0   | 1   | 2  | 3  | 4  | 5  | 6  | 7  | 8 | 9 | 10 | 11 | 12 | 13 | 14 | 15 |
|----------|-----|-----|----|----|----|----|----|----|---|---|----|----|----|----|----|----|
| count    | 240 | 120 | 60 | 30 | 20 | 15 | 12 | 10 | 8 | 7 | 6  | 5  | 4  | 3  | 2  | 1  |
| bits     | 0   | 0   | 1  | 2  | 3  | 4  | 5  | 6  | 7 | 8 | 10 | 12 | 15 | 20 | 30 | 60 |

Selectors 0 and 1 are runs of 240 / 120 zeros and are only used for full
runs. The last word of a sequence may be partially used (selector >= 2): the
decoder takes `min(count, remaining)` values from it. Values must be
< 2^60; a column whose values cannot be expressed that way is not encodable
(bedside never produces one: stored values are within i32 range).

The encoder picks, for each word, the first selector whose count (limited to
the remaining values) all fit in its bit width.

## Write-ahead log (`wal`)

The open (current) raw hour lives in memory and in `wal`. The WAL is a
sequence of records:

```
u32 len, u32 crc32(payload), payload[len]
```

Payload, first byte = type:

| type | contents | meaning |
|------|----------|---------|
| `H`  | i64 chunk start, u32 interval | starts a new open chunk; resets ids and previous values |
| `D`  | varint id, varint scale, varint name_len + name | defines WAL series id `id` (ids are dense: 0, 1, 2, ... in order of definition) |
| `S`  | varint slot, varint n, then n varints | one sample at `start + slot*interval`, for series ids 0..n-1 |

In an `S` record each value is `0` (missing) or `zigzag(value - prev[id]) + 1`,
where `prev[id]` is the last present value of that id since the `H` record
(initially 0). Values are clamped to `[i32::MIN + 1, i32::MAX]` (i32::MIN is
the protocol's "no value"), so every delta a writer produces fits easily in
64 bits. `prev` is an i64; a reader must not trap on a CRC-valid but corrupt
record whose deltas overflow it (wrap, or stop the replay there).

Records are appended every tick and the file is fsynced every 5 s (so a crash
loses at most ~5 s). On start, the daemon replays the WAL: it stops at the
first record that is short or fails its CRC (a torn tail; it is dropped and
the WAL rewritten). If the WAL's chunk is not the current hour (it is over,
or ahead of a clock that was set back), or a raw chunk file for that hour
exists already, it is sealed. When an hour ends the open chunk is sealed and
the WAL restarts with a new `H` record. When the clock is set back before
the open hour, that hour is sealed too and the hour of the new time is opened.

Sealing an hour stores it in this order:

1. Time retention and `[budget]` limits run first, so that a full disk can
   free the space the seal needs.
2. If a raw chunk file for the hour exists already (sealed before a crash
   cut the WAL short, or an hour reopened after the clock was set back), the
   two are merged: each slot keeps the sealed hour's value and takes the
   file's only where the sealed hour has none. A file there that does not
   decode is moved aside (`.vch.bad`).
3. The `1m` and `15m` rollups are written.
4. The raw chunk file is written.
5. One byte is appended to `generation`, also when a step failed.

Rollups come before the raw chunk, so an existing raw chunk means its
rollups were written; writing them again (step 3 after a crash) is harmless,
since an hour only overwrites its own buckets.

If any step fails (a full disk), the hour stays queued in memory and its WAL
is renamed `wal.<n>` (n counts up), so that a crash does not lose it. The
daemon keeps collecting the next hour in a fresh `wal` and retries the queue,
oldest first, about once a minute; a stored hour's `wal.<n>` is deleted. On
start, each `wal.<n>` is replayed like `wal` and queued in order of n before
the current WAL. Until stored, a queued hour is missing from query results.

A WAL write that fails part way is cut back to the last complete record
before the next write, so that a torn record never sits in front of good ones.

## Generation (`generation`)

The daemon keeps the chunk files that queries read, and the series decoded
from them, in memory (64 MiB at most; the chunks read least recently go
first). Every writer that rewrites, moves aside or deletes sealed chunk
files appends one byte (any byte) to `generation` after the change, never
before: the daemon's seal and its retention and `[budget]` passes, and
`bedside agents-backfill --apply` (when it ends, even on an error). The
file's length counts the changes; appends are atomic, so writers in
several processes never lose a count. Its contents mean nothing and it is
never truncated (a few bytes per stored hour: tens of KB a year).

Before each query the daemon stats `generation` and drops everything it
holds when the length or modification time differ from the last query's.
Its own writes drop only the files they rewrote: it appends, and keeps the
rest when the length then is exactly one more than it saw last. Each held
chunk is also checked against its file's length and modification time
(chunk files are replaced by rename, never written in place), so a writer
that does not count its change (an older bedside) is still seen. A missing
`generation` counts as length 0. A tool that edits chunk files by hand
should append to `generation` afterwards, or restart the daemon.

## Job files (`jobs/`)

### `<day_start>.vjs`: series blocks

`day_start` = start of the UTC day (Unix seconds) of the block's start. The
file is a sequence of frames `u32 len, u32 crc32(payload), payload`; a reader
stops at the first short or bad frame. Each payload is one 5-minute block of
one job:

```
varint+bytes lease id     (e.g. "L37498"; may be empty)
varint+bytes unit         (Linux: cgroup leaf name, e.g. "agent-coord-L37498-1234.scope";
                          macOS: the lease's launchd unit, else "pid-<root pid>")
i64          block start  (Unix seconds, multiple of the interval)
u32          interval     (2)
u32          slots        (150)
varint       nseries
nseries times: varint+bytes name, varint scale, one encoded column of `slots` slots
```

Job series (scale in parentheses): `cpu` cores used (100), `cpu.sys` (100),
`mem` memory.current MiB (1), `io.r`/`io.w` KiB/s (1, 2 significant
digits), `psi.cpu`/`psi.mem`/`psi.io` % of time stalled (1), `vram` MiB (1),
`sm` % GPU busy (1: NVIDIA SM utilization, other GPUs engine busy time),
`w` apportioned watts (10). On macOS `mem` is the process tree's
phys_footprint, `io.*` its disk bytes, `w` its measured energy
(`ri_energy_nj`) plus its share of GPU power, `sm` its Apple GPU busy %,
and the `psi.*` and `vram` series have no data.

### `YYYY-MM.jsonl`: summaries

One JSON object per finished job, appended when its cgroup (macOS: its
process tree, or its lease) disappears (UTC month of the end time). Fields: `v` (1), `lease`, `unit`, `label`, `as`
(requester), `repo`, `locks` (comma-separated), `start`, `end`, `wall` (s),
`res_cores`, `res_mem` (bytes) — the reservation from agent-coord —
`cpu_user_s`, `cpu_sys_s` (cgroup lifetime), `cpu_seen_s` (observed by
bedside), `cores_avg`, `cores_p95`, `cores_max`, `mem_peak`, `mem_avg`
(bytes), `io_r`, `io_w` (bytes), `psi_cpu_s`, `psi_mem_s`, `psi_io_s`
(stalled seconds), `vram_peak` (bytes), `sm_avg` (%), `gpu_active_s`,
`e_cpu_wh`, `e_gpu_wh`, `e_wh` (apportioned energy). A field that the host
cannot measure is `null`: on macOS `psi_cpu_s`, `psi_mem_s`, `psi_io_s`,
`vram_peak`, and `sm_avg` and `gpu_active_s` on a Mac without an Apple GPU.
`sm_avg` is the mean GPU busy % over the samples in which the job had a GPU
client; `gpu_active_s` the seconds in which it was above 0.

Per-process GPU use is read every 10 s while a job is alive (values held in
between):

- NVIDIA (Linux): NVML per-process used memory and SM utilization, mapped
  pid → cgroup.
- Other Linux GPUs (amdgpu, i915, xe and any driver with the standard DRM
  fdinfo keys): the DRM file descriptors of the processes in each job's
  `cgroup.procs`, from `/proc/PID/fdinfo/FD`. Busy % is the growth of the
  compute/render engines' `drm-engine-<name>` ns (divided by
  `drm-engine-capacity-<name>`; video, copy and DMA engines are left out),
  or of `drm-cycles-<name>` against `drm-total-cycles-<name>` (xe), over
  the wall time, summed over the job's clients and capped at 100. VRAM is
  the `drm-resident-` (else `drm-memory-`, else `drm-total-`) size of the
  `vram*`/`local*` regions. `drm-client-id` (with `drm-pdev`) counts a
  client shared by several fds or processes once. Only processes directly
  in the job's cgroup are read (not nested child cgroups). Work submitted
  through ROCm's `/dev/kfd` user queues is not in the DRM engine counters.
- macOS (Apple GPU): the `AGXDeviceUserClient` entries under
  `AGXAccelerator`, whose `IOUserClientCreator` names the pid; the
  `accumulatedGPUTime` (ns) of their `AppUsage` entries summed per process
  of the job's tree. No per-process VRAM (unified memory).

For DRM and Apple GPU clients, a client that appeared since the job's
previous read (or since the job was found) counts from zero, and its busy %
also fills the 2 s ticks since then, so a short job's GPU time does not
depend on where the 10 s reads fall. GPU time of a client that closes
between two reads is lost for that interval, and the clients of a job that
was already running when the daemon started only set the baseline at the
first read.

Energy apportioning (Linux): CPU package energy over each 2 s tick is split
by each job's share of busy CPU time; GPU energy is split by per-process GPU
busy % (SM utilization or DRM engine time), or evenly among jobs holding the
`gpu` lock when no utilization is reported. GPU energy comes from NVML power
readings, so a GPU without them (an AMD APU) gives `e_gpu_wh` 0. macOS: GPU
power over each tick goes to each job in proportion to its GPU busy %
(shares scaled down when they add up past 100%).

macOS (no cgroups): a job is a lease of agent-coord's `state.json` with a
`pid` (`run`, `hold --pid`, and `--pidfile`/`--unit` leases, whose pid
agent-coord keeps current; a lease without a pid is not tracked). Every 2 s
the daemon takes one process table snapshot (`sysctl KERN_PROC_ALL`), walks
each lease's descendants by parent pid and sums `proc_pid_rusage`
(`RUSAGE_INFO_V6`, V4 before macOS 14, then without energy): user and
system CPU time, `phys_footprint` (the same memory figure agent-coord
reports as `mem_used`), disk bytes read and written, and `ri_energy_nj`
(`e_cpu_wh`; `e_gpu_wh` is the GPU power share above). The totals are monotonic: a process that
leaves the tree stops adding. CPU of children that exit between samples is
counted exactly when a tree member reaps them (the reaper's
`ri_child_user/system_time` grows by their total; the part already counted
is subtracted). Disk bytes and energy have no child totals, so a child's
use after its last sample, and all of a child that lived less than one
tick, is not counted (an undercount for jobs of many short processes).
`cpu_user_s`/`cpu_sys_s` cover the tree since its root started, unless the
root is older than the grant (`hold --pid` of a shell): then they count
from when bedside first saw it. When the lease's pid changes (a restarted
unit), the job follows the new tree and keeps its totals. GPU time per
process comes from the Apple GPU clients above (src/jobgpu.rs); there is no
per-process VRAM.

### `live.state`

Text, one line per running job (macOS: the same with its unit name):
`unit start e_cpu_j e_gpu_j cores_max mem_peak vram_peak sm_sum sm_n gpu_active_s`,
so a daemon restart keeps accumulated energy and peaks.

Job files are deleted after `[retention] jobs` (default 180 days), or
earlier by a `[budget] jobs` or `total` limit (oldest day or month file
first; today's `.vjs`, this month's `.jsonl`, the newest of each and
`live.state` are kept).

## Coding-agent state (`agents/state`)

Text, written atomically at a compaction (below). The first line is
`bedside-agents 2`, the second `G generation day` (a number raised at
each compaction, and the local day it was written); then tab-separated lines (strings are JSON strings):

- `F kind dev ino offset mtime last_day last_minute path ctx`: one per
  session log: the identity and the offset of the first byte not yet
  counted, so a restart reads only what was appended (a file with another
  inode, or shorter than the offset, is read from 0). `ctx` is a JSON object
  of what later lines need (session id, working directory, model, title,
  the last request id, Codex's cumulative totals, whether a turn is in
  progress, Copilot's running subagents; for Claude, the
  estimated cost per model, the last `cost-state` figure per model and what
  it has added to the day rows).
- `D day kind model repo in out cache_r cache_w reason cost reqs sessions active_min`:
  per local day, agent, model and git root (`cost` is `-` when unknown).
- `U day kind model repo tokens`: after a `D` line whose row has tokens of
  responses without a cost (a model with no price, even where other
  responses of the row logged one); they name the model in the `g`
  answer's `unpriced`. Older builds skip it.
- `L kind name used_pct resets_at ts`: the latest plan-limit reading.
- `O path cursor ids`: one per OpenCode database. `cursor` is the latest
  completion time (Unix ms) of a message counted; `ids` is a JSON array of
  `[completed_ms, message_id]` for the messages counted in the 5 minutes
  before it, which the next query (it looks 5 minutes back) skips. OpenCode
  sessions are `F` lines of kind `opencode` with the path `<db>#<session>`,
  dev, inode and offset 0, and the time of the session's last message as
  mtime; they are dropped once older than `[retention] agents`.
- `S path head minutes`: a log's tokens per minute over the last hour
  (`minute:tokens,...`, Unix minutes) and `head`, the hex FNV-1a hash of
  its first line (at most 512 bytes): a log replaced by a file that starts
  the same (a sync, an editor) is read on from its offset, not counted
  again. `P minutes`: the host's tokens per minute. Both keep the graphs
  and tokens/min across a restart.

**Journal (`agents/journal`).** Every 5 minutes when something changed,
and at shutdown, only what changed since the last save is appended to
`agents/journal` (and fsync'ed): the `F` and `S` lines of the logs that
changed, the changed `D` rows of the last three days with their `U` lines,
when any of them changed, an `M` line followed by every `P`, `L` and
`O` line (they replace the earlier ones), and the `K` lines of the Claude
responses counted since the last save (see `agents/seen`). The file starts
with the same first line and `G generation` of the state file it
completes; then batches,
one per save, each ended by `E lines hash`: the number of lines before it
in the batch and the hex FNV-1a 64-bit hash of their bytes. Loading reads
the state file, then applies the journal's batches in order (a later line
replaces an earlier one of the same log or day row). A batch without its
`E` line or whose count or hash differs (a crash during an append) ends
the replay: it and anything after it are ignored, and the next save
compacts. A journal whose `G` differs from the state file's is not read.

A compaction appends the journal's `K` lines to `agents/seen`, writes the
whole state file (atomically, under the next generation), then a new
journal with only its two header lines, so a crash between them leaves
an old-generation journal that is ignored. It happens at the first save
after a start without a usable journal, at the first save on another
local day than the state file's `G` line (a restart included), when the journal grows past the state
file (and 64 KiB), when logs leave the state file (moved to `agents/cold`,
deleted) and when day rows are dropped by the retention.
`bedside agents-backfill` reads the state with the journal folded in: a
dry run compacts a copy, `--apply` compacts in place before it edits the
state file, and either stops before writing anything when a file is a
newer build's or the compaction fails.

Claude responses already counted are in `agents/seen`, the same header and
`K day hashes` lines, so a copy of one in another log (a forked or resumed
subagent, a session moved to the background) is not counted again. `day`
is the Unix time of the UTC day of the response; `hashes` is a
comma-separated list of hex FNV-1a 64-bit hashes of
`<message id>/<request id>`. New keys go into the journal with the
offsets that counted them, and are appended here at the next compaction
(a journal batch left out takes its keys with it, so its responses are
counted when read again); the file is rewritten when keys older than 7 days are dropped (at most daily). An
older version kept the `K` lines in `agents/state`; they are read from
there and moved.

`D` rows older than the last three days are in `agents/days` (the same
header and `D` lines): they rarely change, so it is rewritten only when
they do, not at every save. Rows of a day in both files are read from
`agents/state`.

Logs not written for 7 days (read to their end, no cost figure waiting to
be reconciled) are in `agents/cold` instead of `agents/state`, the same
header and one line each:

- `C kind dev ino offset mtime head last_day last_minute path ctx`: the
  fields of the `F` line, with the `S` line's `head` after the mtime (a
  quiet log has no minutes of the last hour). The whole context is kept,
  so a session resumed after weeks reads on from its offset (Codex's
  cumulative totals and Claude's logged cost included) and counts nothing
  twice.

The logs in it are chosen at the first save after a start, then at most
daily (sooner when 256 quiet logs wait in `agents/state`, as on a first
start), and the file is written only when that choice differs from what
it holds. A log in it that changes again goes back to `agents/state`
right away; when a log is in both files the `agents/state` line wins. A
deleted log leaves `agents/cold` at its next write. An older version's
state file (every log an `F` line) is read as it is, and its quiet logs
move at the first save. A version from before `agents/cold` does not read
it: going back to one reads those logs again from their start.

**Format version.** The number on the first line of `agents/state`,
`agents/cold`, `agents/days`, `agents/seen` and `agents/journal` is the
format version. `1`: before the journal (files of version 1 load as they
are, and are written as version 2 at the next save). `2`: the state file
is completed by the journal; a version-1 build would read only the state
file and count again what the journal holds. It goes up only with a
change an older build would misread like that; new line kinds an older
build can skip, and new fields at the end of a line, keep it. A build
that finds a higher version in any of the five files reads none of them
and never writes them: it logs why once (`bedside: agents: ... is format
N, newer than this build's 2 ...`), counts from scratch in memory, and its
`g` answer carries `"unsaved"` with that reason. `bedside agents-backfill`
refuses to run on them. Going back to an older build after a format
change is safe: it saves nothing, and the newer build, once back, reads
the logs on from its own offsets.

Unknown or malformed lines are skipped. `D` rows older than
`[retention] agents` (default 365 days) are dropped. The file holds paths of
session logs and repositories; it lives in the data directory like
everything else and is not served except through `g`
([CODING-AGENTS.md](CODING-AGENTS.md)).

## Alerts history (`alerts`)

Text, written atomically after a sample in which an alert fired or
cleared, and at shutdown (src/alerts/mod.rs). A first line
`# bedside alerts: active, then cleared (newest first)`, then one line per
alert in the layout of the `W` answer's lines
([PROTOCOL.md](PROTOCOL.md#alerts-w--w)): tab-separated `key=value`
fields, active alerts first, then cleared ones, newest first. At most
`[alerts] history` cleared alerts are kept (default 200, at most 1000);
rule names, subjects and messages are cut to 512 bytes. Lines starting
with `#` and unknown keys are skipped. At start an active alert whose
rule still exists goes on (cleared if its series does not come back within
10 minutes); one whose rule is gone is cleared.

## Size

Measured sizes are in [DEV-NOTES.md](DEV-NOTES.md#storage-size). The
reasoning behind the encoding was written with the original Zig
implementation, in
[testlangs/zig/docs/DEV-NOTES.md](https://github.com/theontho/bedside-testlangs/blob/main/testlangs/zig/docs/DEV-NOTES.md#storage-size).

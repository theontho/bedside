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
| `raw` | sampling interval (1 s Linux, 2 s macOS) | 3600 s (1 h) | 30 days  | 1: value      |
| `1m`  | 60 s                 | 86400 s (1 day) | 2 years       | 4: n, min, avg, max  |
| `15m` | 900 s                | 604800 s (7 days) | 10 years    | 4: n, min, avg, max  |

Retention is configurable (`[retention]` in the config). A chunk is deleted
when its whole span is older than `now - retention`.

## Directory layout

```
<data>/                      default $XDG_STATE_HOME/bedside or ~/.local/state/bedside
  lock                       flock(2) held by the running daemon
  wal                        write-ahead log of the open raw chunk
  raw/<start>.vch            sealed raw chunks (start = Unix seconds, decimal)
  1m/<start>.vch             1-minute rollup chunks
  15m/<start>.vch            15-minute rollup chunks
  *.vch.bad                  chunks that failed to decode, moved aside (never read)
  jobs/<day_start>.vjs       per-job series blocks (agent-coord leases)
  jobs/YYYY-MM.jsonl         per-job summaries, one JSON object per line
  jobs/live.state            accumulators of running jobs (text)
  agents/state               coding-agent log offsets and per-day totals (text)
```

Every complete file is written atomically: write `.tmp-<name>`, fsync,
rename over `<name>`, fsync the directory. Readers ignore `.tmp-*`; one left
by a crash is an unfinished write and may be deleted.

"fsync" here and below means `fcntl(F_FULLFSYNC)` on macOS (falling back to
`fsync()` where the file system refuses it), since a plain `fsync()` there
leaves the data in the drive's write cache, and `fsync()` elsewhere. Every
implementation syncs at the same points: the WAL every `fsync_seconds`, each
atomically written file and then its directory, and each append to a job
file (`.vjs`, `.jsonl`).

### Durability of `import-host-telemetry`

An import writes many chunks (for each imported hour a raw chunk and a
rewrite of its day's `1m` and week's `15m` chunk), so it does not sync each
one; it batches them:

1. Each chunk is written to its `.tmp-<name>` without a sync and is not yet
   renamed. A chunk rewritten later in the same batch (a rollup, every hour)
   is read back from and rewritten into that temp file.
2. A flush fsyncs every pending temp file once, fsyncs the data directory
   (for tier directories the import created), renames the `1m` and `15m`
   files and fsyncs those directories, then renames the raw chunks and
   fsyncs `raw/`.
3. The import flushes before it prints its summary and exits 0, and also
   after a whole raw hour or a whole source file once 256 files are pending
   (about ten days of raw hours with their rollups), which bounds the temp
   files, the batch's memory and the work a crash can lose. If the import
   fails, it deletes the pending temp files.

So when an import reports success everything it wrote is durable. A crash
(or `kill -9`, or power loss) before a flush leaves the store as it was
after the previous flush, plus `.tmp-*` files: no existing chunk is
changed, because no rename happens before the new data is on disk. A crash
inside a flush can leave rollups that already include raw hours whose raw
chunks were not renamed, never the reverse (raw chunks are renamed only
once the rollup directories are synced). Running the same import again then
gives the same files as an uninterrupted import: it writes the missing raw
hours and their rollup buckets again, which replaces those buckets with the
same values (hours it finds in `raw/` are skipped, and their rollups are
already in place). `fsck` reports nothing after such a crash, since every
`.vch` is a complete file. The daemon's WAL and chunk syncs are not
affected.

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
the WAL rewritten). If the WAL's chunk is no longer the current hour, it is
sealed (written as a raw chunk, rolled up) unless that chunk file already
exists, in which case the WAL is discarded. When an hour ends the open chunk
is sealed and the WAL restarts with a new `H` record.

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
`sm` % SM utilization (1), `w` apportioned watts (10). On macOS `mem` is the
process tree's phys_footprint, `io.*` its disk bytes, `w` its measured
energy (`ri_energy_nj`), and the `psi.*`, `vram` and `sm` series have no
data.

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
`vram_peak`, `sm_avg` and `gpu_active_s`.

Energy apportioning (Linux): CPU package energy over each 2 s tick is split
by each job's share of busy CPU time; GPU energy is split by per-process SM
utilization (NVML, mapped pid → cgroup), or evenly among jobs holding the
`gpu` lock when no utilization is reported.

macOS (no cgroups): a job is a lease of agent-coord's `state.json` with a
`pid` (`run`, `hold --pid`, and `--pidfile`/`--unit` leases, whose pid
agent-coord keeps current; a lease without a pid is not tracked). Every 2 s
the daemon takes one process table snapshot (`sysctl KERN_PROC_ALL`), walks
each lease's descendants by parent pid and sums `proc_pid_rusage`
(`RUSAGE_INFO_V6`, V4 before macOS 14, then without energy): user and
system CPU time, `phys_footprint` (the same memory figure agent-coord
reports as `mem_used`), disk bytes read and written, and `ri_energy_nj`
(`e_cpu_wh`; `e_gpu_wh` is 0). The totals are monotonic: a process that
leaves the tree stops adding. CPU of children that exit between samples is
counted exactly when a tree member reaps them (the reaper's
`ri_child_user/system_time` grows by their total; the part already counted
is subtracted). Disk bytes and energy have no child totals, so a child's
use after its last sample, and all of a child that lived less than one
tick, is not counted (an undercount for jobs of many short processes).
`cpu_user_s`/`cpu_sys_s` cover the tree since its root started, unless the
root is older than the grant (`hold --pid` of a shell): then they count
from when bedside first saw it. When the lease's pid changes (a restarted
unit), the job follows the new tree and keeps its totals. GPU per process
is not tracked: IOAccelerator's per-client `AppUsage` GPU time is readable
(about 1.4 ms for 80 clients) but undocumented and lost when a Metal device
closes.

### `live.state`

Text, one line per running job (macOS: the same with its unit name):
`unit start e_cpu_j e_gpu_j cores_max mem_peak vram_peak sm_sum sm_n gpu_active_s`,
so a daemon restart keeps accumulated energy and peaks.

Job files are deleted after `jobs_retention` (default 180 days).

## Coding-agent state (`agents/state`)

Text, written atomically every 5 minutes when changed and at shutdown. The
first line is `bedside-agents 1`; then tab-separated lines (strings are JSON
strings):

- `F kind dev ino offset mtime last_day last_minute path ctx`: one per
  session log: the identity and the offset of the first byte not yet
  counted, so a restart reads only what was appended (a file with another
  inode, or shorter than the offset, is read from 0). `ctx` is a JSON object
  of what later lines need (session id, working directory, model, title,
  the last request ids, Codex's cumulative totals; for Claude, the
  estimated cost per model, the last `cost-state` figure per model and what
  it has added to the day rows).
- `D day kind model repo in out cache_r cache_w reason cost reqs sessions active_min`:
  per local day, agent, model and git root (`cost` is `-` when unknown).
- `L kind name used_pct resets_at ts`: the latest plan-limit reading.
- `O path cursor ids`: one per OpenCode database. `cursor` is the latest
  completion time (Unix ms) of a message counted; `ids` is a JSON array of
  `[completed_ms, message_id]` for the messages counted in the 5 minutes
  before it, which the next query (it looks 5 minutes back) skips. OpenCode
  sessions are `F` lines of kind `opencode` with the path `<db>#<session>`,
  dev, inode and offset 0, and the time of the session's last message as
  mtime; they are dropped once older than `[retention] agents`.
- `K day hashes`: Claude responses already counted, so a copy of one in
  another log (a forked or resumed subagent, a session moved to the
  background) is not counted again. `day` is the Unix time of the UTC day
  of the response; `hashes` is a comma-separated list of hex FNV-1a 64-bit
  hashes of `<message id>/<request id>`. Kept for 7 days.

Unknown or malformed lines are skipped. `D` rows older than
`[retention] agents` (default 30 days) are dropped. The file holds paths of
session logs and repositories; it lives in the data directory like
everything else and is not served except through `g` (README, privacy).

## Size

Measured sizes are in [DEV-NOTES.md](DEV-NOTES.md#storage-size). The
reasoning behind the encoding was written with the original Zig
implementation, in
[testlangs/zig/docs/DEV-NOTES.md](../testlangs/zig/docs/DEV-NOTES.md#storage-size).

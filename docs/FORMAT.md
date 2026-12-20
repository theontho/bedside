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

| tier  | slot interval        | chunk length | usual retention   | columns per series   |
|-------|----------------------|--------------|-------------------|----------------------|
| `raw` | sampling interval (2 s macOS, else 1 s; 1 s when it is under a second) | 3600 s (1 h) | 30 days  | 1: value      |
| `1m`  | 60 s                 | 86400 s (1 day) | 2 years       | 5: n, min, avg, max, secs |
| `15m` | 900 s                | 604800 s (7 days) | 10 years    | 5: n, min, avg, max, secs |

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

Retention is configurable (`[retention]` in the config). Without settings
of its own, a machine gets a total limit picked from its disk and growth,
256M at most, and how far each tier goes back follows from that total: less
than the table on a busy machine, more where there is room
([STORAGE.md](STORAGE.md#one-disk-limit-per-machine)). A chunk is deleted
when its whole span is older than `now - retention`.
Size budgets (`[budget]`: the total, and any set per tier) then delete
whole files, oldest first, from a tier over its budget, and while all three together are over
`total`, the oldest deletable file of the tier whose oldest file is
furthest through its retention (`(now - start) / retention`, ties in raw,
1m, 15m order). The newest file of each kind and any file whose span
reaches `now` are never deleted (`src/budget.rs`).

A clock that jumps ahead would make all history look expired. So when no raw
hour is stored for a week or more before the newest ones (or before `now`),
the age limit counts from the end of what was stored before that gap, until
24 hours are stored after it. A machine that was off that long so expires old
data a day of running later.

## Directory layout

```
<data>/                      default $XDG_STATE_HOME/bedside or ~/.local/state/bedside
  lock                       held by the running daemon: flock(2), on Windows
                             the file opened without sharing
  sock                       the daemon's Unix socket, unless $XDG_RUNTIME_DIR
                             or the config puts it elsewhere (Windows: a named
                             pipe, no file)
  wal                        write-ahead log of the open raw chunk
  wal.<n>                    WAL of a sealed hour not yet stored (a full disk)
  wal.bad                    a WAL that did not read at a start (never read)
  generation                 counts changes to sealed chunk files (one byte each)
  raw/<start>.vch            sealed raw chunks (start = Unix seconds, decimal)
  1m/<start>.vch             1-minute rollup chunks
  15m/<start>.vch            15-minute rollup chunks
  *.vch.bad                  chunks that failed to decode, moved aside (never read);
                             deleted with their tier's retention
  marks                      notes on times of the history (text, see below)
  changes                    writes into the past, for clients' sync cursors (text)
  collector/<host>/          another host's history, pulled by the collector
                             (docs/COLLECTOR.md): 1m/ and 15m/ rollup chunks
                             as above, `info` and `state` (text)
```

A `tz` file left by bedside 0.3 is no longer read and can be deleted.

Every complete file is written atomically: write `.tmp-<name>`, fsync,
rename over `<name>`, fsync the directory. Readers ignore `.tmp-*`; one left
by a crash is an unfinished write; the daemon deletes those in the tier
directories after a day.

"fsync" here and below means `fcntl(F_FULLFSYNC)` on macOS (falling back to
`fsync()` where the file system refuses it), since a plain `fsync()` there
leaves the data in the drive's write cache, and `fsync()` elsewhere. bedside
syncs at these points: the WAL every `fsync_seconds`, and each atomically
written file and then its directory. The WAL is the exception: on macOS
it uses `fcntl(F_BARRIERFSYNC)`, a write barrier without the full drive cache
flush, and on Linux `fdatasync()` (skipping inode metadata updates), since its
replay drops a torn tail anyway; a power loss can cost the last seconds of the
open hour, as a crash can.

## Chunk file (`.vch`)

```
offset size  field
0      4     magic "VTLC"
4      2     u16 version = 1
6      1     u8 kind: 0 = raw, 1 = rollup
7      1     u8 reserved = 0
8      8     i64 start          chunk start, Unix seconds
16     4     u32 interval       seconds per slot (raw: the `interval` it was
                                sampled at, whatever is configured now)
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
u8     ncols                  1 for raw, 5 for rollup (4 accepted for older files)
varint body_len
body   ncols encoded columns, back to back (column encoding below)
```

Readers must check magic, version, CRC, `ncols` against `kind`, and that
every column decodes to exactly `slots` slots. Entry order is not significant;
names are unique within a file. Writers may omit series that have no present
value in the chunk; readers treat an absent series as all-missing.

### Rollup columns

For bucket `b` (time `start + b*interval`), the five columns hold:

- `n`: number of raw samples aggregated (0 or missing means no data).
- `min`, `max`: minimum and maximum raw stored value.
- `avg`: arithmetic mean of the raw stored values, rounded half up:
  `floor((2*sum + n) / (2*n))`.
- `secs`: seconds covered by the aggregated samples (`n * sample_interval`,
  unscaled; omitted in older 4-column files, where readers infer it from `n`).

`min`, `avg` and `max` are in the series' scale (`n` and `secs` are unscaled). If a raw window was recorded with a
different scale than the rollup chunk, values are converted with
`round(v * to_scale / from_scale)`. A daemon's own rollups are always computed
from raw data (both `1m` and `15m` are built from the sealed raw hour, not from
each other); those under `collector/<host>/` are copies of the buckets the
host answered with.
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
| `H`  | i64 chunk start, u32 interval | the open chunk's start and slot interval; the first record, and the only one of its type. No ids are defined and every previous value is 0 at this point |
| `D`  | varint id, varint scale, varint name_len + name | defines WAL series id `id` (ids are dense: 0, 1, 2, ... in order of definition) |
| `S`  | varint slot, varint n, then n varints | one sample at `start + slot*interval`, for series ids 0..n-1 |

In an `S` record each value is `0` (missing) or `zigzag(value - prev[id]) + 1`,
where `prev[id]` is the last present value of that id before it
(initially 0). Values are clamped to `[i32::MIN + 1, i32::MAX]` (i32::MIN is
the protocol's "no value"), so every delta a writer produces fits easily in
64 bits. `interval` divides 3600. `prev` is an i64; a reader must not trap on a CRC-valid but corrupt
record whose deltas overflow it (wrap, or stop the replay there).

Each tick's records go to a buffer in memory, which is appended to the file
and synced every `fsync_seconds` (30 by default) and at a clean stop. So a
daemon that is killed, like a power cut, loses up to that much. On start, the
daemon replays the WAL: it stops at the
first record that is short or fails its CRC (a torn tail; it is dropped and
the WAL rewritten). If the WAL's chunk is not the current hour (it is over,
or ahead of a clock that was set back), was sampled at another `interval`
than the one configured now, or a raw chunk file for that hour exists
already, it is sealed. When an hour ends the open chunk is sealed and a new
WAL starts. When the clock is set back before the open hour, that hour is
sealed too and the hour of the new time is opened. An hour opened a second
time starts, in memory, with what was stored of it at the same interval.

A new or rewritten WAL is written atomically like any complete file, so the
old one stays until the new one is on disk. While it cannot be created (a
full disk), samples are collected in memory only and creating it, with the
hour so far, is retried about once a minute. A WAL without a valid `H` record
is moved to `wal.bad`; one that cannot be read is kept as `wal.<n>`.

A series in the WAL that has no value there is not taken over at a start, nor
are the series of features bedside no longer has (`ag.*`, `tok.*`, `ses`,
`ses.*`, `lim.*`); older chunk files still hold those, and they are not
listed.

Sealing an hour stores it in this order:

1. If a raw chunk file for the hour exists already (sealed before a crash
   cut the WAL short, or an hour reopened after the clock was set back), the
   two are merged: each slot keeps the sealed hour's value and takes the
   file's only where the sealed hour has none. Two intervals (it was changed
   within the hour) are merged on the slots both fit, each sample filling
   the slots its interval covered. A file there that does not decode is
   moved aside (`.vch.bad`); one that cannot be read fails the step, as does
   a rollup chunk in step 2.
2. The `1m` and `15m` rollups are written.
3. The raw chunk file is written.
4. Time retention and `[budget]` limits run (also after a failed step, so a
   full disk can free space before the next retry).
5. One byte is appended to `generation`, also when a step failed.

Rollups come before the raw chunk, so an existing raw chunk means its
rollups were written; writing them again (step 2 after a crash) is harmless,
since an hour only overwrites its own buckets.

If any step fails (a full disk), the hour stays queued in memory and its WAL
is renamed `wal.<n>` (n counts up), so that a crash does not lose it. The
daemon keeps collecting the next hour in a fresh `wal` and retries the queue,
oldest first, about once a minute; a stored hour's `wal.<n>` is deleted. On
start, each `wal.<n>` is replayed like `wal` and queued in order of n before
the current WAL; one that cannot be read is left for the next start. At most
168 hours are queued: past that the oldest leaves memory, and its `wal.<n>`
stays for the next start. Queries read a queued hour from memory, and leave
out what the files have of it.

A WAL write that fails part way is cut back to the last complete record
before the next write, so that a torn record never sits in front of good ones.

## Generation (`generation`)

The daemon keeps the chunk files that queries read, and the series decoded
from them, in memory (16 MiB at most; the chunks read least recently go
first, and idle chunks are dropped after 5 minutes). Every writer that
rewrites, moves aside or deletes sealed chunk files appends one byte (any
byte) to `generation` after the change, never before: the daemon's seal and
its retention and `[budget]` passes. The file's length counts the changes;
appends are atomic, so writers in several processes never lose a count. Its
contents mean nothing and it is never truncated (a few bytes per stored
hour: tens of KB a year).

Before each query the daemon stats `generation` and drops everything it
holds when the length or modification time differ from the last query's.
Its own writes drop only the files they rewrote: it appends, and keeps the
rest when the length then is exactly one more than it saw last. While
`generation` exists it is trusted: the chunk files themselves are not looked
at again, so a writer that does not count its change is not seen. Only
without a `generation` file is each held chunk checked against its file's
length and modification time (chunk files are replaced by rename, never
written in place). A tool that edits chunk files by hand must append to
`generation` afterwards, or restart the daemon.

## Change journal (`changes`)

What a client's sync cursor needs ([PROTOCOL.md](PROTOCOL.md#changes-y--y),
src/changes.rs). The history store writes at a *data time* (a sample's
time). A cursor carries its frontier (the newest data time written when it
was handed out, never past the clock); what was written at or after it is
new to that client. Writes *behind* a frontier are the lines of this file,
in the order they happened:

```
bedside changes 1          header
id 1f0c9a3e5d7b2468        the journal's id (16 hex digits, random, not 0)
base 0                     the number of the first line below
floor h 1796000000         only after folding: the lowest data time of
                           the lines folded away
h 1796724000               a write behind the history frontier at that time
```

Lines are numbered from `base` on; a cursor holds the id and the number of
the next line when it was handed out. The daemon writes:

- at start, one line at the time it starts (its frontier starts there
  again, so a clock set back across the restart lowers every cursor's
  start to it);
- a history sample at a time behind the frontier (the clock was set
  back), and an hour stored late (a full disk kept it in memory, or a
  `wal.<n>` stored at start): its start.

Each line is appended and synced before the data it describes is written,
so a crash leaves an extra line at worst. No line is written when one
already written since the last cursor was handed out covers the write (a
data time at or before it). Past 4096 lines the oldest are folded into the
`floor` line and the file is rewritten (atomically); a cursor from before
the fold takes the floor too. A last line without its newline (a torn
append) is dropped and the file rewritten at the next start. A file that
does not read (another header, a bad line) or is gone starts a journal
with a new id: every older cursor gets a full answer. A daemon built
without storage keeps the journal in memory only (a new id at every
start). When a line cannot be written, the daemon goes on in memory under
a new id and removes the file (retrying at later writes while that fails),
so that no cursor is followed across the gap after a restart. The file is
never needed to read the data.

## Marks (`marks`)

Notes on times of the history ([PROTOCOL.md](PROTOCOL.md#marks-m-and-w--m),
src/marks.rs): a header line `bedside marks 1`, then one line per mark, as
in an `M` answer:

```
bedside marks 1
t=1799990000	kind=boot
t=1800000100	kind=suspend	end=1800003700
t=1800003900	kind=note	text=new kernel
```

A new mark is a line appended and synced, so the lines may be out of order;
the daemon rewrites the file (atomically) when marks expire, when there are
more than 4096, and when a suspend goes on. Marks expire with the longest
`[retention]`; the size budgets do not count them (the file stays under
about 1 MB). Lines that do not read are skipped. A file with another header
is left alone, and the daemon then keeps its marks in memory, as a daemon
built without storage always does.

## Size

Measured sizes are in [the Rust port's DEV-NOTES](https://github.com/theontho/bedside-testlangs/blob/main/testlangs/rust/docs/DEV-NOTES.md#storage-size). The
reasoning behind the encoding was written with the original Zig
implementation, in
[testlangs/zig/docs/DEV-NOTES.md](https://github.com/theontho/bedside-testlangs/blob/main/testlangs/zig/docs/DEV-NOTES.md#storage-size).

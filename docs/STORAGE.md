# Storage

The daemon keeps every series it samples in three tiers: raw samples (one
per second, every 2 s on macOS), 1-minute rollups and 15-minute rollups. How
far each goes back follows from the machine's size limit, which bedside
picks itself, 256M at most, unless you set one ("One disk limit per
machine" below): about 30 days, 2 years and 10 years where the limit has
room for them, longer where it has more, less where it does not. Queries
pick the tier that fits the time span and step asked for.

- Raw samples are kept in hourly chunks and the rollups in daily (1m) and
  weekly (15m) chunks. Every chunk is one self-describing, CRC-checked file
  with columnar encoding.
- Each column picks the smallest of constant, frame-of-reference, delta or
  delta-of-delta coding, packed with Simple-8b. Missing values cost only a
  run-length entry.
- The open hour is kept in an fsynced write-ahead log (synced every 30 s), so
  a crash loses at most ~30 s and a torn tail is recovered on start.
- Sealing a chunk is atomic (write to a temp file, fsync, rename).
- The format is fully specified in [FORMAT.md](FORMAT.md) and the
  daemon API in [PROTOCOL.md](PROTOCOL.md).

Measured sizes, CPU and memory use are in
[the Rust port's DEV-NOTES](https://github.com/theontho/bedside-testlangs/blob/main/testlangs/rust/docs/DEV-NOTES.md). The reasoning behind the encoding
(including why there is no general-purpose compressor) was written with the
Zig version, in
[testlangs/zig/docs/DEV-NOTES.md](https://github.com/theontho/bedside-testlangs/blob/main/testlangs/zig/docs/DEV-NOTES.md#storage-size).

## Retention and budgets

Data lives in `~/.local/state/bedside` (`data_dir` in the config, or
`--data`), the socket is `$XDG_RUNTIME_DIR/bedside.sock` (else `sock` in the
data dir), and TCP listeners and host addresses default to port 7777.

Retention deletes whole files once they are older than their tier's
retention (for a retention of the planner's under ★auto, only past the
tier's ceiling: "The planner's split" below). After a
gap of a week or more, which may be a clock that jumped ahead, that waits for
a day of samples ([FORMAT.md](FORMAT.md#data-model)). `[budget]` caps
the size as well: after each hourly retention
pass, a category over its budget loses its oldest whole files (raw hours,
1m days, 15m weeks) until it fits; over `total`, the
file deleted is the oldest one of the category furthest through its own
retention (oldest file's age ÷ retention; ties go raw, 1m, 15m), so
each loses about the same share of its history. The newest file of each
kind, today's and this week's files, and the WAL (the open hour)
are never deleted, so a budget below
those can be exceeded. The daemon logs each pass that deletes files.
`bedside fsck` checks every file, and `bedside fsck --repair`, with the
daemon stopped, moves damaged ones aside and rebuilds the rollups among
them from finer data.
`bedside status` shows the disk limit in use and whether it is ★auto,
each row's use, growth per day (from up to a week's worth of complete files, over the time
they span), how
far it goes back (marked `set` when set by hand, else `auto`), the size it
leads to, and how many days a budget holds. `bedside reload` (or SIGHUP) applies `[retention]` and
`[budget]` after editing the config file by hand.

Every key is in [CONFIG.md](CONFIG.md#retention).

## One disk limit per machine

A machine's history has one size limit, the **disk limit**, split by
bedside over three rows: "every 2 s" (raw samples, named by the raw
interval: "every 1 s" on Linux), "every minute" (1m rollups) and "every
15 min" (15m rollups). Each row has two values linked by its
growth per day: how far it **goes back** (its retention) and what it
**uses** (its size). Set one and the other follows: raw at 3 MiB a day
going back 90 days uses 270 MiB, and 64 MiB of it goes back 21 days.

By default the limit is **★auto**: with no `[budget] total` (or
`total = "auto"`) the daemon applies the recommended limit below for its
own disk and growth, capped at **256M**, splits it over the rows itself
and re-evaluates both at start, on reload and daily, logging a change
("storage: total 128M (auto) → 256M (auto)"). A machine whose
recommendation is lower (a small disk, slow growth) keeps the lower
value; one whose recommendation is higher stays at 256M until a larger
limit is picked, and the page and `bedside storage` say so ("auto caps
at 256M (512M recommended for /)"). It is a limit, not a reservation:
nothing is preallocated, and the history only grows into it.

To change it, use `S` in the TUI's `?` overlay (the storage page,
[TUI.md](TUI.md#the-storage-page)) or `bedside storage --target
auto|SIZE|off` ([CLI.md](CLI.md#storage)). Both use the same planner
(`src/storageplan.rs`) as the daemon and write the same keys.

Sizes are binary throughout: M means MiB (2^20 bytes) and G GiB (2^30),
in the config file (`"256M"`, `"256MB"` and `"256MiB"` are the same), on
the page and in `bedside storage`.

### Last edit wins

When you change one value, the others move to balance it:

- **Edit a row** ("goes back" or "uses"): that row is set to it, the
  other rows stay as they are, and the disk limit becomes the sum of the
  rows, up or down, written exactly (whole MiB). The page says what set
  it: "disk limit 348M (set by every 2 s 90 d)". The row is marked
  **set**; the others stay **auto**.
- **Edit the disk limit** (the slider, or `--target SIZE`): every row's
  size scales by the same ratio, new limit over old, set rows included,
  and each row's "goes back" follows from its growth. A row that would
  go below its minimum (raw 7 d, 1m 90 d, 15m 1 y) or past
  its ceiling (raw 1 y, 1m 10 y, 15m 50 y) stops there, and the
  others share the difference in proportion. With every row at an edge
  the limit stops there too: "disk limit can't go below 57M: every row
  at its minimum". Rows keep their set or auto mark. A run of limit edits
  always scales the sizes it started from, so stepping down and back up
  gives the same split to the byte, and the starting limit gives the
  starting settings back (★auto included). `off` (no limit) keeps the
  rows as they are.
- **`a` on a row**: the row is the planner's again within the current
  limit (unchanged): the planner splits the limit over the rows not set
  by hand by its own rule (below), and the set rows keep their values.
  Under ★auto the row is simply planned with the others again.
- **★auto** (`a` on the limit, or `--target auto`): everything is the
  planner's again, the limit min(256M, recommendation).

For example, on a machine growing 3 MiB of raw a day at ★auto 256M, raw
goes back 7 days (21 MiB) and the rest share the remaining 235 MiB.
Setting "every 2 s" to 90 days makes it use 270 MiB and the limit
505M; setting it to 14 days instead (42 MiB) makes the limit 277M.
Moving the limit from there to 1G scales every row by the same ratio;
back to 505M restores them exactly.

**Notches.** The limit moves along powers of two: 8M, 16M, 32M, 64M,
128M, 256M, 512M, 1G, 2G, 4G, 8G and no limit (a limit between notches,
as a row edit leaves it, steps to the nearest notch either way). A row's
"uses" moves along 1M, 2M, 4M and the same notches up to 8G; its "goes
back" along 1d, 3d, 7d, 14d, 30d, 90d, 180d, 1y, 2y, 5y, 10y and 50y, as
far as fits the tier (raw 1d to 1y, 1m 7d to 10y, 15m 30d to 50y).
A value off the notches steps to the nearest one that way.

**The recommended limit** (★) comes from where the data directory is and
how fast each category grows:

- `need`: the size the history settles at under the default retention
  (raw 30 d, 1m 2 y, 15m 10 y) at the growth measured. Until a
  category has complete files to measure, its growth is estimated from
  raw's (1m a tenth of it, 15m 0.7%, from the sizes in the Rust port's DEV-NOTES), and
  raw's as 3 MiB a day; the page says so.
- `cap`: what the filesystem holding the data directory can spare, the
  smaller of 2% of its size and 10% of its free space (`statvfs`, or
  `GetDiskFreeSpaceEx` on Windows).
- The recommendation is the smallest notch that holds `need` plus 10%, or
  the largest notch at most `cap` when that is smaller; never below 8M.
  The notches are twice apart, so "at most 1.5 times the need" would often
  land below the need itself; the smallest notch above the need wastes at
  most one step. A need past 8G recommends 8G: still a limit (8G holds
  years past the defaults at any growth bedside sees), with "no limit" a
  choice by hand. A Linux box growing 3 MiB of raw a day needs about
  380 MiB at default retention: on a 2 TB disk that is 512M (auto: 256M);
  on a 16 GB card, where 2% is 327 MiB, 256M.
- ★auto is the recommendation capped at 256M. A Mac growing 2.8 MiB of raw,
  256 KiB of 1m and 6.8 KiB of 15m a day needs ~290 MiB at
  default retention (512M recommended); at auto's 256M raw gives up the
  difference and goes back about 14 days (a 40 MiB budget), while 1m goes
  back 2 y and 15m 10 y.

### The planner's split

Under ★auto (and for `a` on a row) the planner decides how far each row
not set by hand goes back:

**Spare room extends retention.** With a limit above what the default
retention needs, the planner lengthens every retention it owns by one
factor `f`: each tier keeps `f` times its default (raw 30 d, 1m 2 y, 15m
10 y), up to a ceiling per tier (raw 1 y, 1m 10 y, 15m 50 y),
with `f` as large as fits these keeps in the limit less 10%
(headroom for growth that varies). A tier at its ceiling stops and the
others go on. At 3 MiB of raw a day: 512M keeps raw 36 d, 1m 2.4 y, 15m
12 y; 1G raw 73 d, 1m 4.9 y, 15m 24 y; 2G raw 146 d, 1m 9.7 y; 4G
reaches every ceiling and settles near 2.5G (the rest stays unused).
Below the ceilings the history still fills the limit, not the limit less
10%: the keeps are what each tier is planned to hold, and files past them
stay until the limit needs the room (below).

The trade-off: raw is the costliest per day (about ten times 1m), so one
factor for every tier keeps the balance the defaults strike between
detail and span. Raw gets the same multiple of its month, not first
claim on the space: filling raw first would buy a few more weeks of
1-second detail with what keeps years of 1-minute history, and the 1m
rollups already cover the times raw no longer holds. The ceilings stop
raw where the 1m rollups say all it would (a year), and the 15m rollups
at a machine's lifetime.

A retention of the planner's under ★auto is not a time limit: its files
are deleted when the limit needs the room (the budget rule above,
weighing each tier by its planned retention, so the files furthest past
theirs go first), or past the tier's ceiling. So when the limit shrinks,
or growth speeds up, the daemon deletes no more than the limit requires,
and history past the planned retention stays while there is room. Queries
pick a tier by what it holds as well as by its retention: raw just raised
to a year but holding 30 days sends older times to 1m.

Below what the default retention needs, the retention stays at the
default and the split shortens history, raw first:

**The split.** Rows set by hand keep what they were given; the planner
shares what is left among the others:

- If it holds every row's steady size at its retention, the rows get no
  budget of their own: the limit is the only one, and every row keeps its
  full retention.
- Otherwise each row first gets a floor of history (raw 7 days, 1m 90
  days, 15m a year), then the rest goes to 15m, 1m and
  raw, in that order, each up to its steady size. A smaller limit so
  shortens raw first, then 1m, and 15m last: raw samples are the
  costliest per day and the 1-minute rollups still cover the times raw
  loses, while the 15-minute rollups are the cheapest and the only record
  of the oldest times.
- Below the floors' sum (the minimum retention: raw 7 d, 1m 90 d, 15m
  1 y; ~54 MiB at 3 MiB of raw a day) the floors go in the same
  order: 15m keeps its floor, then 1m, and raw shrinks first, down to
  almost nothing. ★auto never lands there unless the disk can spare no
  more; a limit set that small by hand stops at the minimum (above).

Each row's history is then its budget over its growth per day, at most its
retention ("goes back"), and its size that history at its growth ("uses");
the limit's projection is what the whole settles at ("levels off at
~256.0 MiB": under ★auto the planner's rows grow past their keeps until
the limit needs the room). Before anything is written the page (and
`--dry-run`) shows what changes and what would be deleted at once: files
past a shorter retention, then whole files by the budget rule ("every
2 s: goes back 30 days → 7 days; uses 90 MiB → 21 MiB; deletes 69.0 MiB
older than 7 d").

### What the config file says

The page and `bedside storage` write `[retention]` and `[budget]`, and
the daemon applies the file the same way whoever wrote it. What it does
depends on `[budget] total`:

- **`total = "auto"` or no `total` line: ★auto.** The daemon picks the
  limit and plans every row whose lines carry the comment `# auto` (or
  that has no line) by the planner's split, at start, on reload and
  daily; the value written after `# auto` is what it was then. A row line
  without the mark was set by hand and keeps its value; the planner's
  rows share what is left (when the rows set by hand alone are more than
  the limit, the limit still holds and the line under the rows says so).

  ```toml
  [retention]
  raw = 90            # set by hand: kept 90 days
  1m = 912   # auto   # the planner's (replanned)
  [budget]
  total = "auto"
  ```

- **`total` a size (or `"off"`): every row is applied as written.**
  Each row's `[retention]` line is its time limit (a row with no line has
  the default: raw 30 d, 1m 2 y, 15m 10 y) and its `[budget]`
  line its size limit (none without a line, or `"off"`), and `total` the
  limit over all of them. Nothing is replanned: the planner only acts
  when you edit on the page or with `--target`. Here `# auto` marks the
  rows you did not set (shown "auto"; set rows are shown "set"), so the
  page can show whose each is; it changes nothing the daemon does. The
  page writes a row set by "goes back" as a retention, and one set by
  "uses" (or scaled by a limit edit) as a budget with the tier's ceiling
  as its retention, so it goes back as far as the size holds:

  ```toml
  # after "every 2 s" was set to 90 days on the page (at ★auto 256M)
  [retention]
  raw = 90
  1m = 3650   # auto
  15m = 3650   # auto
  [budget]
  1m = "158M"   # auto
  total = "505M"
  ```

  A limit edited by hand in the file (`total = "1G"` here) changes the
  limit only: the rows stay as written, and when they need more than it,
  the oldest history goes first to stay under it. To scale the rows with
  it, use the page or `bedside storage --target 1G`.

Writing everything back to the planner is `total = "auto"` with the row
lines removed or marked `# auto`; `bedside storage --target auto` does
that.

## The query cache

The daemon keeps the chunk files that queries read, with the series
decoded from them, in memory (at most 16 MiB, least recently read first
out, and dropped after 5 minutes idle), so zooming and scrolling the TUI
over the same days, the fleet view's history and repeated `summary` or
`export` calls do not read and decode the same files again. It is dropped
when the files change: every writer that rewrites or deletes sealed chunks
(the hourly seal, retention, budgets) appends a byte to `<data>/generation`,
and the daemon checks it before each query ([FORMAT.md](FORMAT.md#generation-generation)).

## Without the on-disk store

A build without the `storage` feature keeps the last hour in memory only;
docs/FEATURES.md says what it keeps and what it cannot do.

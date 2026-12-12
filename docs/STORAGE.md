# Storage

The daemon keeps every series it samples in three tiers: raw samples (one
per second, every 2 s on macOS) for 30 days, 1-minute rollups for 2 years
and 15-minute rollups for 10 years. Queries pick the tier that fits the
time span and step asked for.

- Raw samples are kept in hourly chunks and the rollups in daily (1m) and
  weekly (15m) chunks. Every chunk is one self-describing, CRC-checked file
  with columnar encoding.
- Each column picks the smallest of constant, frame-of-reference, delta or
  delta-of-delta coding, packed with Simple-8b. Missing values cost only a
  run-length entry.
- The open hour is kept in an fsynced write-ahead log (synced every 5 s), so
  a crash loses at most a few seconds and a torn tail is recovered on start.
- Sealing a chunk is atomic (write to a temp file, fsync, rename).
- The format is fully specified in [FORMAT.md](FORMAT.md) and the
  daemon API in [PROTOCOL.md](PROTOCOL.md).

Measured sizes, CPU and memory use are in
[DEV-NOTES.md](DEV-NOTES.md). The reasoning behind the encoding
(including why there is no general-purpose compressor) was written with the
Zig version, in
[testlangs/zig/docs/DEV-NOTES.md](https://github.com/theontho/bedside-testlangs/blob/main/testlangs/zig/docs/DEV-NOTES.md#storage-size).

## Retention and budgets

Data lives in `~/.local/state/bedside` (`data_dir` in the config, or
`--data`), the socket is `$XDG_RUNTIME_DIR/bedside.sock` (else `sock` in the
data dir), and TCP listeners and host addresses default to port 7777.

Retention deletes whole files once they are older than their tier's
retention. `[budget]` caps the size as well: after each hourly retention
pass, a category over its budget loses its oldest whole files (raw hours,
1m days, 15m weeks, jobs days and months) until it fits; over `total`, the
file deleted is the oldest one of the category furthest through its own
retention (oldest file's age ÷ retention; ties go raw, 1m, 15m, jobs), so
each loses about the same share of its history. The newest file of each
kind, today's and this week's or month's files, the WAL (the open hour),
`jobs/live.state` and `agents/` are never deleted, so a budget below
those can be exceeded. The daemon logs each pass that deletes files.
`bedside status` shows each category's use, growth per day (from the last
week's complete files), the size its retention leads to, and how many days
a budget holds. In the TUI, `S` in the `?` overlay opens the same figures
for the host shown; on the local host ←/→ change the retention and budgets
and Enter writes them into this config file (only those keys) and has the
daemon reload them (`bedside reload` or SIGHUP after editing by hand).
Remote hosts are read-only there.

Every key is in [CONFIG.md](CONFIG.md#retention).

## The query cache

The daemon keeps the chunk files that queries read, with the series
decoded from them, in memory (at most 64 MiB, least recently read first
out), so zooming and scrolling the TUI over the same days, the fleet view's
history and repeated `summary` or `export` calls do not read and decode
the same files again. It is dropped when the files change: every writer
that rewrites or deletes sealed chunks (the hourly seal, retention,
budgets, `agents-backfill --apply`) appends a byte to `<data>/generation`,
and the daemon checks it before each query ([FORMAT.md](FORMAT.md#generation-generation)).

## Without the on-disk store

A build without the `storage` feature keeps the last hour in memory only;
docs/FEATURES.md says what it keeps and what it cannot do.

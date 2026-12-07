# vitals-c compared with vitals (Zig) and vitals-rs (Rust)

vitals-c is a direct port of vitals (Zig, pinned at 4b59f09) to C17. It uses
only libc, pthreads and the OS frameworks. This document records what the port
showed about the three implementations.

## Compatibility checks

| check | result |
|---|---|
| `recode` of every Zig chunk on the Mac (6 raw, 2 1m, 1 15m) | byte-identical |
| `rebuild-rollups` from Zig raw chunks, compared with Zig's own 1m/15m files | byte-identical |
| `tests/compare-cli.sh`: 14 commands (fsck, status, export, summary, jobs) on a copy of Zig data | identical output |
| fsck and 4 exports of a 3000-file corrupted corpus (`fuzz-chunks`) | identical output, same exit code |
| WAL handoff (`tests/handoff.sh`): C→Zig→C→Zig and Zig→C→Zig→C on one data dir | no lost samples, identical exports |
| Zig `status`, `export` and TUI `--dump` against the C daemon (socket and TCP) | work |
| C `status`, `export` and `summary` against the Zig daemon | work |

## Safety: Zig bugs found while porting

Each was reproduced against a scratch Zig daemon or a scratch data dir, never
the user's running one. All are Zig safety-checked panics. In ReleaseFast
builds they would be undefined behaviour instead. The C port rejects or
saturates each one.

1. **Remote daemon crash.** A `q` request with `start = INT64_MIN`,
   `end = INT64_MAX` gives "panic: integer overflow" in the daemon, because
   `stop - start` is computed unchecked. Anyone who can reach the socket or the
   TCP port can stop collection. The installed vitals-zig (newer than 4b59f09)
   still has this bug. C answers `E BadRange`. It also rejects queries whose
   response would exceed the 16 MiB frame limit (`E TooLarge`); Zig would try
   to allocate the response.
2. **Client crash from daemon info.** A daemon (or anything pretending to be
   one) that reports `interval=0` makes the Zig client's `summary` panic with
   division by zero. With `interval=1e30` it panics with "integer part of
   floating point value out of bounds" (`@intFromFloat`). C clamps the
   interval to 1..86400.
3. **CRC-valid chunk with an absurd header start.** For example, `start =
   2^63-100`. `export` panics with integer overflow (`cr.start + i*interval`).
   C skips chunks whose start is not within ±2^62.
4. **WAL replay with wild deltas.** This is Zig bug #1 from vitals-rs. A
   CRC-valid `S` record whose zigzag delta overflows `prev +=` makes the
   4b59f09 daemon panic on every start, which is a crash loop. The installed
   newer vitals-zig no longer panics. C wraps, as the format's two's-complement
   semantics intend.
5. **Leaks in the macOS collector.** Zig never releases the IOReport
   subscription, the channel dictionaries, the HID client, or the CFStrings
   created for HID matching. C releases them all; `leaks --atExit` over 100
   samples reports 0 leaks.

The other items on the vitals-rs list were avoided by construction: the import
delta overflow (import is not ported), the E-core count underflow, float→int
casts of remote values (all go through a saturating `f2i`), and the fixed
64 KiB sysctl buffer.

## What C made harder

- **Integer overflow is silent.** Zig and Rust (debug builds) trap on
  overflow. In C every `a + b` on untrusted input needs a deliberate choice:
  wrap (`(int64_t)((uint64_t)a + b)`), saturate (`sat_add`), or reject
  (`SANE_TIME`). UBSan with `-fno-sanitize-recover` is what turns a missed case
  into a test failure. Without it these bugs would be invisible.
- **Bounds.** Every decoder goes through one `rd_t` cursor whose primitives
  return -1 instead of reading past the end, so all bounds checks live in one
  place. Fuzzing found nothing in the decoders under ASan, but that is a
  property of this design, not of C.
- **Ownership.** Strings returned from the protocol decoder point into the
  frame buffer. Results that outlive a frame copy names into an owned buffer
  (`result_to_frame`). This is the class of bug Rust rules out at compile time.
- **Formatting.** Zig's `{d}` float formatting (shortest round-trip, then
  half-up rounding on those digits) has no libc equivalent. `zfmt` reproduces
  it with `%.17g` and a search for the shortest form, so `summary` and `export`
  output matches byte for byte.

## Sanitizer and fuzz results

| run | result |
|---|---|
| unit tests under ASan and UBSan | all pass |
| `fuzz-chunks` 200000 (release) + 50000 (ASan) mutations of real chunks | 0 crashes |
| `fuzz-wal` 20000 CRC-valid mutated WALs (ASan) | 0 crashes |
| ASan daemon on macOS | no reports |

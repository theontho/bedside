# vitals (Zig) vs vitals-rs (Rust)

This compares two implementations of the same program, written from the same
spec: the same features, on-disk format and wire protocol. The Zig version
was written first. The Rust port was written by reading it. Both were written
by Claude, so neither got a human expert's idioms; treat the "effort" rows as
indicative only.

- Zig snapshot: [theontho/vitals@24df663](https://github.com/theontho/vitals/commit/24df663),
  plus the TUI fixes from 9724d45.
- Rust: this repository.

Hosts:

- **mac:** an M1 Pro laptop.
- **gpu-box:** a Ryzen 5 5600X with an RTX 3090, Arch, usually loaded by
  batch jobs.
- **nas:** a Ryzen 5 PRO 5350GE APU with ZFS.

<!--HEADLINE-->

## Interoperability (verified)

| check | result |
|---|---|
| Rust `recode` of every Zig chunk on mac (raw, 1m, 15m) | byte-identical |
| `import-host-telemetry` of the same synthetic archives (raw CSV + 1m `.htz`) by both | all 8 chunk files byte-identical (raw, rollups, merged buckets) |
| `vitals-zig fsck` on Rust-written data | all OK |
| `summary`, `summary --json`, `export --wall`, `jobs` from files, Zig vs Rust on the same data | identical output |
| Zig `status`, `export` and TUI `--dump` against a Rust daemon | works; `export` identical to the Rust client |
| Rust TUI `--dump` against a Zig daemon (120x40, 80x30, 60x50, zoom 1 and 2, jobs view) | identical to the Zig TUI, except the program name in "too small" |
| WAL handoff: Rust daemon stopped, Zig daemon started on the same data, then back to Rust | every sample is preserved both ways |
| 3000 mutated chunks with valid CRCs, run through both `fsck`s | identical reports |
| `export` over those mutated chunks | identical bodies |

## Memory safety

### `unsafe` in vitals-rs

<!--UNSAFE-->

Each block has a `// SAFETY:` comment. The rest of the program has none: the
codec, the chunk store, rollups, the WAL, the protocol, the job tracker's
logic, reports, import and the TUI's drawing are all safe Rust. That code
handles untrusted bytes from disk and the network.

### What each language catches

Zig's ReleaseSafe mode keeps run-time checks: bounds, integer overflow,
`@intFromFloat` range, null unwrap, and union tags. A failed check is a
*panic*, which means the daemon dies and restarts. Rust's release profile here
also keeps `overflow-checks = true`, so the run-time checks are about the
same. The difference is at compile time:

| bug class | Zig (ReleaseSafe) | Rust |
|---|---|---|
| out-of-bounds index | run-time panic | run-time panic, or ruled out by iterators |
| integer overflow | run-time panic | run-time panic (`overflow-checks = true`); `wrapping_`, `saturating_` and `checked_` make the intent explicit |
| float to int out of range (`@intFromFloat`) | **run-time panic** | `as` saturates, with no panic and no UB |
| use-after-free, double free, dangling slices into freed arenas | **not detected** (GPA in debug only) | ruled out at compile time by ownership and borrowing |
| data race (plug thread vs sampler) | not detected | ruled out at compile time (`Send`/`Sync`, atomics) |
| leaked CF object / fd | not detected | RAII guards (`Drop`) release them |
| forgetting to handle an error | compile error (`try`, error unions) | compile error (`Result`, `#[must_use]`) |
| uninitialized memory (`undefined`) | allowed; only a debug-mode fill | not expressible in safe Rust |
| invalid UTF-8 in a `str` | no `str` type; bytes everywhere | must be handled at the boundary (see the bug below) |

### Zig bugs found while porting

| # | bug | class | found by | would Rust catch it? |
|---|---|---|---|---|
| 1 | **WAL replay panics on a CRC-valid record with wild deltas.** `prev.items[i] += codec.unzigzag(x - 1)` (db.zig) overflows i64. The daemon then cannot start until the WAL is deleted. | integer overflow, from corrupt input | a Rust test written for the port; reproduced in Zig with the same record ("panic: integer overflow", db.zig:266) | Rust panics too, with overflow checks on. vitals-rs uses `wrapping_add` because the type system made the question visible when writing it. Neither language prevents this class; each turns it into a clean panic instead of UB. |
| 2 | **`import-host-telemetry` panics on an archive whose delta column overflows.** `prev += parseInt(...)` in `parseTable`. | integer overflow, from corrupt input | a crafted `.htz` run through both importers | same as #1. vitals-rs uses `checked_add` and reports the file as `Corrupt`. |
| 3 | **TUI prefill dropped the series directory** (fixed upstream in 9724d45). `proto.Conn.await` discards frames of other types, so a `D` frame that arrived during the wait was lost and GPU/network history was missing at startup. | logic / protocol state | user report, fixed upstream, mirrored here | No. It is a logic bug. The Rust `await_frame` has the same discard semantics; the port's prefill applies D/I/J while waiting, as the fix does. |
| 4 | `cpuPanel` computes `nc - cores.e`, which wraps below zero and panics if a daemon reports more E cores than cores. | integer underflow, from remote input | reading the code during the TUI port | Rust would panic the same way on `usize` underflow. The port avoids the subtraction. |
| 5 | `@intFromFloat` on the `interval`, `cores.e` and threshold info values panics on out-of-range values from a remote daemon. | float-to-int range | reading the code | **Yes**: `as` saturates. |
| 6 | macOS collector leaks CFStrings (in `isVirtual` on each disk scan, `initTemps`, `initIOReport`) and never releases the IOReport subscription. | resource leak | reading the code during the port | **Mostly**: CF objects are wrapped in an RAII guard. A forgotten guard would still leak, so this is not a guarantee. |
| 7 | macOS `last_scan` starts at 0, so the first sample re-runs the interface and disk scan that `init` just did. | logic (wasted ~1 ms) | `bench-sample` profile | No. |
| 8 | Network scan on macOS uses a fixed 64 KiB `sysctl` buffer; if it is too small, every network series silently disappears. | fixed-size buffer | reading the code | Partly: idiomatic Rust uses a `Vec` sized by the first `sysctl` call, so the fixed size would not be written in the first place. |
| 9 | Spec drift: FORMAT.md said temp files are `name.tmp`; the code writes `.tmp-name`. | docs | porting `write_atomic` | n/a. Fixed in [theontho/vitals#1](https://github.com/theontho/vitals/pull/1). |

### Bugs in the Rust port, and how they were found

<!--RUSTBUGS-->

### Fuzzing

<!--FUZZ-->

## C interop

<!--CINTEROP-->

## Ecosystem and stability

<!--ECO-->

## Feature gap

vitals-rs targets vitals at 9724d45. Features the Zig version gained after
that snapshot are **not** ported:

- filesystem space series (`fs.<label>.used/size`) and the Disk panel;
- the macOS memory split (app / wired / compressed / cached / free);
- macOS GPU unified memory (`AGXAccelerator` GMEM);
- SMC whole-system and display power;
- the RAM graph;
- the btop-style TUI mode, which was in progress at the time.

None of these change the chunk format or the wire protocol: they add series
and info keys, which the other implementation stores, serves and ignores
gracefully. A Rust TUI connected to a newer Zig daemon shows the series it
knows about.

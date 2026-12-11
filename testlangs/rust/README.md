# vitals-rs

The shootout's Rust implementation of vitals, **frozen at commit a2ba840**
(8 December 2026), so that it can be compared with the other ports on equal
terms.

Rust won the shootout ([docs/SHOOTOUT.md](../../docs/SHOOTOUT.md)) and moved
to the repository root as `vitals`. a2ba840 is the last commit in which that
root program spoke the protocol the ports speak: the next commit, 6cdc235,
added TCP API authentication (protocol 2), and the root crate has since been
renamed `bedside` and kept changing. The root crate is not touched by
anything here; this directory is a separate copy.

It is the same program as the other ports: the same on-disk format
([docs/FORMAT.md](../../docs/FORMAT.md)), wire protocol
([docs/PROTOCOL.md](../../docs/PROTOCOL.md)), CLI, config keys and TUI
output, byte for byte the same as `vitals-zig`. Its only dependency is the
[libc](https://crates.io/crates/libc) crate (pinned by Cargo.lock; nothing is
vendored).

The comparison with Zig written while it was developed, with its history, is
[docs/COMPARISON.md](docs/COMPARISON.md) (the a2ba840 text, unchanged apart
from a note at the top).

## What was copied

`git archive a2ba840 Cargo.toml Cargo.lock src | tar -x -C testlangs/rust`:
Cargo.toml, Cargo.lock and the 35 files under `src/` (the commit has no
`tests/` or `build.rs`; the unit tests are in `src/`).

## Changes since a2ba840

The name, as the other ports are named:

- Cargo package and binary `vitals-rs` (Cargo.toml, Cargo.lock; an empty
  `[workspace]` keeps it out of any parent workspace).
- Defaults `~/.config/vitals-rs/config.toml`, `~/.local/state/vitals-rs` and
  `$XDG_RUNTIME_DIR/vitals-rs.sock` (`config::APP`), so it can run beside
  `vitals` and the other ports. Messages still start `vitals:`, as Zig's do,
  and the default TCP port stays 7777.

The leveling fixes every port got in the evenness audit, so that every port
does the same work by the same method (output unchanged):

- Float formatting: a whole number below 2^53 prints its digits directly;
  `{d:.N}` (`fixed_half_up`) works in stack buffers with no heap allocation;
  export cells format straight into the 64 KiB output buffer (`sys.rs`,
  `report.rs`).
- CRC-32: hand-written slicing-by-8, as every port without a standard-library
  CRC (`codec.rs`).
- Client socket reads go into reserved, uninitialised capacity instead of
  zero-filling 64 KiB per read (`proto.rs` `Conn::fill`).
- Import: one reused row buffer for live CSV rows instead of a `Vec` per row;
  the old rollup chunk is opened and CRC-checked once, and the validated
  reader is used for the merge (`import.rs`, `store.rs`).
- Linux /proc scan, Zig's method: stat, io and status read with one `pread`
  at offset 0; the `/proc/<pid>/io` fd is kept for busy processes under the
  same fd budget as stat; `parse_stat` splits into a fixed array; paths are
  built on the stack; the energy split uses a per-process ticks vector
  (`procs.rs`).

The release profile is as at a2ba840: opt-level 3, fat LTO, one codegen
unit, `panic = "abort"`, overflow checks on (like Zig's ReleaseSafe).

## Build

Rust 1.88 or newer (developed with 1.96.1). Use a target dir outside the
source tree if you like (`CARGO_TARGET_DIR`).

```sh
cd testlangs/rust
cargo build --release          # target/release/vitals-rs
cargo test                     # unit tests
cargo clippy --all-targets
```

## Usage

The commands are the same as every port's:

```
vitals-rs [--host NAME|ADDR] [--config PATH] [--style btop|classic] [--privacy 1|2] [--fleet]   TUI
vitals-rs daemon [--data DIR] [--socket PATH]
vitals-rs status | fsck
vitals-rs summary --since 7d [--json]
vitals-rs jobs [--since 7d] [--by label|as|repo] [--json]
vitals-rs export --since 2h [--until T] [--step S] [--metrics a,b] [--wall] --csv
vitals-rs import-host-telemetry DIR [--data DIR]
```

On Linux the daemon reads RAPL through the setcap `vitals-rapl` helper that
`testlangs/zig` builds.

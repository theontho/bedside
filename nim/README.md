# vitals-nim

A port of [vitals](https://github.com/theontho/vitals) (Zig) to Nim 2. It is a
small system-stats daemon with a columnar time-series store and a terminal UI.
It uses the same on-disk format (`docs/FORMAT.md` in the repo root), the same
wire protocol (`docs/PROTOCOL.md`), the same CLI and the same
config keys, so the Zig, Rust, Odin, C and Nim daemons and
TUIs read each other's data and talk to each other.

The only dependencies are the Nim standard library, libc and the OS frameworks:

- macOS: IOKit and CoreFoundation, linked; IOReport, IOHIDEventSystem and
  SystemConfiguration, loaded with `dlopen`/`dlsym`.
- Linux: NVML, loaded with `dlopen`, and the existing `vitals-rapl` setcap
  helper for RAPL (or direct powercap reads when they are readable).

No nimble packages are used.

## Build

Nim 2.x (tested with 2.4.2; `brew install nim` on macOS, the official
tarball under `~/.local/opt` on Linux) and a C compiler.

```sh
./build.sh            # build/vitals-nim: -d:release --mm:orc, stripped
./build.sh debug      # build/vitals-nim-debug: debug build with native debugger info
./build.sh test       # unit tests (checks on)
./build.sh danger     # build/vitals-nim-danger: -d:danger, runtime checks OFF (benchmarks only)
MM=arc ./build.sh     # use ARC instead of ORC
```

The shipped build is `-d:release`, which keeps Nim's runtime checks on:
bounds checks, integer overflow checks, range checks on conversions, nil
checks and assertions. A failed check is a Defect and stops the program with
a message instead of continuing with corrupt state. Untrusted input (chunk
files, the WAL, network frames, /proc, NVML, IOReport) is validated before any
arithmetic or conversion, so these checks should never fire; intentional
two's-complement arithmetic uses explicit wrapping helpers (`wrapAdd`, ...).

Cross-compiling the Linux binary from a Mac works with `zig cc` as the C
compiler (see `docs/COMPARISON.md`); the binaries on the Linux hosts were
built natively with the user-level Nim install.

## Usage

The commands are the same as vitals:

```
vitals-nim [--host NAME|ADDR] [--style btop|classic] [--fleet] [--privacy 1|2] [--no-mouse]   TUI
vitals-nim daemon [--data DIR] [--socket PATH] [--listen ADDR[,ADDR]]
vitals-nim status | fsck
vitals-nim summary --since 7d [--json]
vitals-nim jobs [--since 7d] [--by label|as|repo] [--json]
vitals-nim export --since 2h [--until T] [--step S] [--metrics a,b] [--wall] --csv
vitals-nim import-host-telemetry DIR
```

The btop view has the process and sensors boxes (keys `c` `m` `d` `n` `e`
sort, ↑↓ PgUp/PgDn scroll, `o` toggles the boxes) when the daemon offers them
(`procs=` and `sensors=1` in its info). The TUI takes mouse and touch input:
clicks on footer hints, sort tags and fleet cards act on release, the wheel
and drags scroll (3 rows in the host view, a card row in the fleet view).
`--no-mouse` or `mouse = false` in the config leaves the terminal's own
selection alone. A narrow window too short for every box gets a page that
scrolls; the fleet view scrolls when its cards do not fit (up to 256 hosts).

`--listen` is an extension (as in vitals-c). It replaces `[api] listen` from
the config, so a second daemon can serve its own port without changing the
shared config. `--listen none` turns TCP off. It is not in the usage text, so
that the usage text stays byte-identical to Zig's.

Development commands (not in the usage text):

- `chunk-stats FILE`
- `recode IN OUT`: decode and re-encode a chunk, report whether the bytes are identical.
- `rebuild-rollups SRC DST`: rebuild the 1m and 15m tiers from raw chunks.
- `fuzz-chunks --from DATA [--out DIR] [-n N] [--seed S]`: mutate real chunks (CRC fixed up) and decode them.
- `fuzz-wal [-n N] [--seed S]`: replay CRC-valid mutated WALs.
- `bench-sample [-n N] [--sleep-ms MS]`, `bench-jobs [-n N]`
- `--dump WxH`, `--dump-ansi WxH` with `--zoom N`, `--jobs`, `--style`, `--fleet`, `--privacy`,
  `--keys STR` (keys and mouse reports applied before the screenshot, e.g.
  `--keys o` or `--keys $'\e[<65;10;5M'`) and `--scroll N` (page rows, or
  fleet card rows).

`import-host-telemetry` uses `src/xz.nim`, a small xz/LZMA2 decoder written
for this port (the Nim standard library has none). It verifies what the Zig
reference's decoder verifies: block header CRC32, reserved bits and sizes,
each block's CRC32/CRC64/SHA-256, the index and the footer; an archive that
fails any check or is cut anywhere prints `PATH: ReadFailed` and is skipped.

## Installed instances

Each instance is named after its implementation, so it runs beside the Zig daemon:

| host | service | data | socket | TCP |
|---|---|---|---|---|
| mac | LaunchAgent `com.theontho.vitals-nim` (log `~/Library/Logs/vitals-nim.log`) | `~/.local/state/vitals-nim` | `~/.local/state/vitals-nim/sock` | tailnet IP `:7784` |
| gpu-box, nas | systemd user unit `vitals-nim.service` | `~/.local/state/vitals-nim` | `$XDG_RUNTIME_DIR/vitals-nim.sock` | tailnet IP `:7784` |

By default `vitals-nim` reads `~/.config/vitals-nim/config.toml` (or
`$XDG_CONFIG_HOME/vitals-nim/config.toml`), keeps its data in
`~/.local/state/vitals-nim` and uses the socket `$XDG_RUNTIME_DIR/vitals-nim.sock`
(`sock` in the data directory when `XDG_RUNTIME_DIR` is unset), so its TUI
and CLI talk to the vitals-nim daemon rather than the Zig one. That config takes
the same keys as vitals; point `[api] listen` and every `[hosts]` entry at
port 7784 so the fleet view also reads vitals-nim daemons. `--config`,
`--socket` or `--host` reach another implementation.

The binary is `~/.local/bin/vitals-nim`. Example:
`vitals-nim --host 100.86.204.19:7784`, or `vitals-zig --host 100.86.204.19:7784`.

## Layout

`src/` mirrors the Zig modules: `codec`, `store`, `db` (WAL), `series`,
`config`, `proto`, `daemon`, `status`, `report`, `energy`, `plug`, `collect`
(`collect_macos` + `darwin`, `collect_linux` + `parse`, `nvml`, `rapl`), `fs`,
`jobs`, `procs`, `sensors`, `importht` (with `xz`), and the TUI (`term`,
`graph`, `btheme`, `btop`, `tui`, `tuiapp`, `tui_classic`, `fleet`,
`jobsview`, `panelstate` for the process and sensors boxes, `keys` for
terminal input and mouse reports, `hits` for click targets and footer hints).
`dev.nim` holds the development commands. Tests are in `tests/`.

See `docs/COMPARISON.md` for how the Nim version compares with the Zig, Rust,
Odin and C versions.

## License

MIT, see [LICENSE](LICENSE).

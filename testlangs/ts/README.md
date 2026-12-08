# vitals-ts

A TypeScript implementation of [vitals](https://github.com/theontho/vitals),
the small system monitor for Linux and macOS, running on
[Bun](https://bun.sh). It reads and writes the same on-disk format and speaks
the same wire protocol as the Zig original:

- chunk files, the WAL and job block files are byte-compatible in both
  directions;
- `status`, `summary`, `export`, `jobs`, `fsck` and `import-host-telemetry`
  give the same output as `vitals` on the same data;
- each TUI works against the other's daemon;
- `vitals-ts --dump WxH` renders the same text as `vitals --dump WxH`.

The parity target is vitals at main (bbb632a, with zig-fixes2): the
fix-ups, the process and sensors boxes (daemon requests `p` and `n`), mouse,
touch and scrolling, and the zig-fixes2 rules (cut status text, fleet
duplicates in table order, verified xz archives). See [docs/COMPARISON.md](docs/COMPARISON.md) for what was
checked and what the port found.

There are no runtime dependencies beyond Bun itself; the platform code
(IOKit, IOReport, SMC, Mach, NVML, `flock`, `ioctl`) goes through `bun:ffi`.
The xz decoder for `import-host-telemetry` is written here as well; it
verifies block checks (CRC32, CRC64, SHA-256), the index and the footer as
the Zig reference does.

## Requirements

- Bun 1.3 (tested with 1.3.13)
- for type checking and tests: `bun install` (TypeScript 7 and `@types/bun`,
  development only)

## Build

```sh
bun install                 # dev dependencies (tsc, types)
bun run typecheck           # tsc --noEmit, strict + noUncheckedIndexedAccess
bun test                    # unit tests and fuzzing (FUZZ_ITER=20000 for more)
./build.sh                  # dist/vitals-ts.js: minified bundle for bun
./build.sh linux            # dist/vitals-ts-linux-x64: self-contained executable
./build.sh linux-arm64
```

`./build.sh linux` makes a single executable with the Bun runtime inside
(about 100 MB). On macOS such executables are killed by this release's code
signature checks, so the Mac install is the 250 KB bundle run by a pinned
`bun`.

## Install (user level)

Linux:

```sh
mkdir -p ~/.local/opt/vitals-ts ~/.local/bin ~/.config/systemd/user
install -m 0755 dist/vitals-ts-linux-x64 ~/.local/opt/vitals-ts/vitals-ts.new
mv -f ~/.local/opt/vitals-ts/vitals-ts.new ~/.local/opt/vitals-ts/vitals-ts
install -m 0755 packaging/vitals-ts-launcher.sh ~/.local/bin/vitals-ts
cp packaging/vitals-ts.service ~/.config/systemd/user/
systemctl --user daemon-reload && systemctl --user enable --now vitals-ts
```

macOS:

```sh
mkdir -p ~/.local/opt/vitals-ts ~/.local/bin
install -m 0755 "$(command -v bun)" ~/.local/opt/vitals-ts/bun
install -m 0644 dist/vitals-ts.js ~/.local/opt/vitals-ts/vitals-ts.js
install -m 0755 packaging/vitals-ts-launcher.sh ~/.local/bin/vitals-ts
sed "s|HOME|$HOME|g" packaging/com.theontho.vitals-ts.plist \
  > ~/Library/LaunchAgents/com.theontho.vitals-ts.plist
launchctl bootstrap "gui/$(id -u)" ~/Library/LaunchAgents/com.theontho.vitals-ts.plist
```

The launcher and the service files set `BUN_JSC_numberOfGCMarkers=1`. JSC
otherwise wakes one GC helper thread per core for every small collection,
which triples the idle CPU use (daemon 1.3% to 0.4%, TUI 1.9% to 0.7% of a
core on a 12-thread Ryzen).

## Run

```sh
vitals-ts                       # TUI (btop style; b toggles classic)
vitals-ts --host gpu-box        # a remote daemon from [hosts]
vitals-ts --fleet               # every host at once
vitals-ts --dump 120x40         # print one frame and exit
vitals-ts --dump 120x40 --keys o --scroll 3   # keys and page scroll before the frame
vitals-ts --no-mouse            # keep the terminal's own selection (config: mouse = false)
vitals-ts daemon                # collector and API (normally run by the service)
vitals-ts status | fsck
vitals-ts summary --since 7d [--json]
vitals-ts jobs --since 7d [--by label]
vitals-ts export --since 2h --metrics cpu,mem.used --csv
vitals-ts import-host-telemetry ~/.local/state/host-telemetry
```

`vitals-ts --help` lists every option; they are the same as the Zig binary's.

## Side by side with vitals

vitals-ts uses its own paths, so it and vitals (the Rust implementation at
the repository root) can run on one machine:

| | vitals | vitals-ts |
|---|---|---|
| config | `~/.config/vitals/config.toml` | `~/.config/vitals-ts/config.toml` |
| data | `~/.local/state/vitals` | `~/.local/state/vitals-ts` |
| socket | `$XDG_RUNTIME_DIR/vitals.sock` or `<data>/sock` | `$XDG_RUNTIME_DIR/vitals-ts.sock` or `<data>/sock` |
| service | `vitals.service` / `com.theontho.vitals` | `vitals-ts.service` / `com.theontho.vitals-ts` |
| log (macOS) | | `~/Library/Logs/vitals-ts.log` |

Put the TCP port of your choice in the vitals-ts config (`[api] listen` and
the `[hosts]` addresses; 7787 here). To use one implementation's client
against the other's daemon, pass `--socket` or `--host`. The daemon adds
`impl=vitals-ts` to its info reply; clients ignore unknown keys.

## Layout

| file | contents |
|---|---|
| `src/codec.ts` | varints, zigzag, CRC32, simple-8b and column codecs |
| `src/store.ts`, `src/db.ts` | chunk files, tiers, rollups, queries; the open chunk and WAL |
| `src/proto.ts`, `src/daemon.ts` | wire protocol, connection, daemon |
| `src/collect_linux.ts`, `src/collect_macos.ts`, `src/darwin.ts`, `src/nvml.ts`, `src/parse.ts` | collectors |
| `src/jobs.ts`, `src/plug.ts`, `src/energy.ts` | agent-coord job tracking, smart plugs, energy |
| `src/procs.ts`, `src/sensors.ts`, `src/panels.ts` | process scanner, sensor lists, the process and sensors boxes |
| `src/args.ts` | option table and positional words |
| `src/tui.ts`, `src/btop.ts`, `src/fleet.ts`, `src/jobsview.ts`, `src/graph.ts`, `src/term.ts`, `src/btheme.ts` | TUI |
| `src/report.ts`, `src/status.ts`, `src/import.ts`, `src/xz.ts` | reports, status and fsck, import |
| `test/` | `bun test` suites, including fuzzing with CRC-valid mutations |

## License

MIT; see [LICENSE](LICENSE).

# vitals-py

A Python implementation of [vitals](../../README.md): the daemon, the
columnar store, the CLI reports and the terminal UI, using only the
Python standard library. It uses the same on-disk format and wire
protocol as vitals (Zig), so either implementation reads the other's data
and talks to the other's daemon.

The parity target is Zig main (bbb632a, 7 December 2026), including the
process and sensors boxes, mouse, touch and scrolling, the scrolling fleet
and the zig-fixes and zig-fixes2 hardening. `--dump WxH` output is
byte-identical to the Zig TUI for the same data in every view (btop,
classic, fleet, jobs, privacy 1 and 2, zoom 1 to 4, with and without ANSI,
with `--keys` and `--scroll`). `summary`, `export`, `jobs` and `fsck` match
byte for byte too. Chunks written by one pass the other's `fsck`, and a data directory
with its WAL can be handed from one daemon to the other and back. See
[docs/COMPARISON.md](docs/COMPARISON.md).

`testlangs/python/original/` holds the first single-file Python monitor this project
started from, which has no daemon. It is kept unchanged apart from its name,
now `vitals-legacy` (see testlangs/python/original/README.md).

## Requirements

- Python 3.12 or newer. It is tested with 3.15 on macOS and 3.14 on Linux.
- No packages from PyPI. Native APIs are reached through `ctypes`:
  - macOS: IOKit, IOReport, IOHID, the SMC and Mach;
  - Linux: NVML through `dlopen`. AMD GPUs, RAPL and the rest come from
    `/proc` and `/sys`.

## Build and install

No build step is needed. `install.sh` copies the package, byte-compiles it
and writes a launcher. It takes about 0.3 s.

```sh
cd testlangs/python
./install.sh                    # ~/.local/share/vitals-py + ~/.local/bin/vitals-py
./install.sh /opt/vitals        # another prefix
PYTHON=/usr/bin/python3.14 ./install.sh
```

The launcher runs `python -P -m vitals_py` with the interpreter the package
was installed for. Run `./install.sh` again to update. It replaces the
package directory with a single rename.

To run without installing:

```sh
PYTHONPATH=testlangs/python python3 -m vitals_py --help
```

## Side by side with vitals

vitals-py keeps its own config, data and port, so it runs beside vitals
(the Rust implementation at the repository root) without conflict:

| | vitals | vitals-py |
|---|---|---|
| config | `~/.config/vitals/config.toml` | `~/.config/vitals-py/config.toml` |
| data | `~/.local/state/vitals` | `~/.local/state/vitals-py` |
| socket | `$XDG_RUNTIME_DIR/vitals.sock` | `$XDG_RUNTIME_DIR/vitals-py.sock`, or `sock` in the data dir |
| TCP (default port for addresses without one) | 7777 | 7786 |

The config format is the same as for vitals (see the root README,
"Configuration"). To use the TUI or CLI against the other implementation's
daemon, pass `--socket PATH` or `--host ADDR`.

## Run

```sh
vitals-py daemon                 # collector + read-only API
vitals-py                        # TUI (btop style; b toggles classic, f fleet, j jobs, z zoom)
vitals-py --fleet                # every host in [hosts]
vitals-py status | summary --since 1d | jobs | export --since 2h --csv | fsck
vitals-py import-host-telemetry DIR
vitals-py --dump 120x40          # render one frame as text (add --style, --jobs, --zoom N, --fleet)
vitals-py --dump 60x40 --keys m --scroll 20   # keys (and mouse reports) applied first; page scrolled
```

In the btop view, the process and sensors boxes appear when the daemon
offers them (`procs=` and `sensors=1` in its info). `c m d n e` sort the
process list by CPU, memory, disk, network or energy (the keys the host
offers), `↑ ↓ PgUp PgDn` scroll it, and `o` turns the boxes off where they are
shown by default, or on where they are not (medium widths). A narrow window
too short for every box becomes a page that scrolls (shift+arrows, Home, End).

The mouse works on a terminal: the wheel or a swipe scrolls the process
list, the page or the fleet, and a click on a footer hint, a sort tag or a
fleet card does what its key does. `--no-mouse` or `mouse = false` in the
config leaves the terminal's own selection and scrollback alone. Command
lines in the process list come only over the Unix socket by default
(`[api] proc_args = "local"`; `"all"` or `"none"`).

`VITALS_STATS=1 vitals-py` prints the TUI's CPU time, RSS and bytes written
when it exits.

### As a service

macOS: `packaging/com.theontho.vitals-py.plist`. Replace `HOME` with your
home directory, then:

```sh
cp packaging/com.theontho.vitals-py.plist ~/Library/LaunchAgents/
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.theontho.vitals-py.plist
```

The agent uses ProcessType Standard, Nice 5, KeepAlive and ThrottleInterval 10,
and logs to `~/Library/Logs/vitals-py.log`.

Linux user unit:

```sh
cp packaging/vitals-py.service ~/.config/systemd/user/
systemctl --user daemon-reload && systemctl --user enable --now vitals-py
```

CPU power on Linux uses the same `vitals-rapl` helper as vitals when
`/sys/class/powercap` is not readable.

## Tests

```sh
cd testlangs/python
python3 -X dev -W error -m unittest discover -s tests -t .
FUZZ_N=5000 python3 -m unittest tests.test_fuzz      # more fuzz iterations
mypy --strict vitals_py
```

The tests cover:

- codec and chunk round trips, and CRC checks;
- Zig-compatible float formatting;
- TUI rendering, including the process and sensors boxes at every size;
- key, mouse and touch parsing (split reads, bursts, legacy and SGR
  reports), clicks, scrolling and the terminal modes on every exit path;
- the fleet grid and its scrolling, address fallback and lookups;
- fuzzing with CRC-valid mutations of:
  - chunks and WALs;
  - query results and TUI frames from a hostile daemon;
  - jobs JSON;
  - import tables.

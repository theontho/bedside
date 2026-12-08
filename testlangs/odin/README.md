# vitals-odin

A port of [vitals](https://github.com/theontho/vitals) (Zig, at the repo
root) to Odin: a small system-stats daemon with a columnar time-series store
and a terminal UI. It uses the same on-disk format (`docs/FORMAT.md` at the
repo root), the same wire protocol (`docs/PROTOCOL.md`), the same CLI and the
same config keys, so every implementation's daemons and TUIs read each
other's data and talk to each other. The parity target is Zig `main`
(the catch-up of 7 December 2026: daemon limits, process and sensors
panels, mouse and touch, scrolling fleet and host pages).

No third-party code: Odin's `core` (crc32, xz, json, posix), libc through
`foreign import`, and the OS frameworks:

- macOS: IOKit, CoreFoundation and libSystem (libproc), linked; IOReport,
  the IOHID event calls and SystemConfiguration, loaded with `dlsym`.
- Linux: NVML, loaded with `dlopen`, and the `vitals-rapl` setcap helper for
  RAPL.

## Build

Needs Odin dev-2026-12.

- macOS: `brew install odin`.
- Linux: the release tarball, unpacked under `~/.local/opt` with a link on
  the `PATH`:

  ```sh
  cd ~/.local/opt
  curl -LO https://github.com/odin-lang/Odin/releases/download/dev-2026-12/odin-linux-amd64-dev-2026-12.tar.gz
  tar xf odin-linux-amd64-dev-2026-12.tar.gz   # odin-dev-2026-12/
  ln -sf ~/.local/opt/odin-dev-2026-12/odin ~/.local/bin/odin
  ```

  It needs `clang` (Odin links with it) and libc headers.

```sh
./build.sh          # build/vitals-odin (-o:speed; bounds checks stay on)
./build.sh debug    # build/vitals-odin with debug info
./build.sh test     # unit tests (odin test src)
```

Odin has no overflow checks: arithmetic on values from files, the network
or the clock goes through the saturating helpers in `src/sys.odin`
(`sat_add`, `sat_sub`, `sat_mul`, `sat_sub_u64`, `clamp_usize`, `sane_time`).

Platform files are picked by name: `*_darwin.odin` builds on macOS,
`*_linux.odin` on Linux.

## Install

macOS (launchd agent `contrib/com.theontho.vitals-odin.plist`):

```sh
install -m 0755 build/vitals-odin ~/.local/bin/vitals-odin.new
command mv -f ~/.local/bin/vitals-odin.new ~/.local/bin/vitals-odin
cp contrib/com.theontho.vitals-odin.plist ~/Library/LaunchAgents/   # once
launchctl kickstart -k gui/$(id -u)/com.theontho.vitals-odin
```

Linux (systemd user unit `contrib/vitals-odin.service`):

```sh
install -m 0755 build/vitals-odin ~/.local/bin/vitals-odin.new
command mv -f ~/.local/bin/vitals-odin.new ~/.local/bin/vitals-odin
cp contrib/vitals-odin.service ~/.config/systemd/user/   # once
systemctl --user daemon-reload && systemctl --user enable --now vitals-odin
systemctl --user restart vitals-odin
```

By default vitals-odin reads `~/.config/vitals-odin/config.toml`, keeps its
data in `~/.local/state/vitals-odin` and uses the socket
`$XDG_RUNTIME_DIR/vitals-odin.sock` (`sock` in the data directory when
`XDG_RUNTIME_DIR` is unset). Point `[api] listen` and the `[hosts]` entries
at port 7780 so the fleet view reads vitals-odin daemons.

## Usage

The commands are the same as vitals:

```
vitals-odin [--host NAME|ADDR] [--style btop|classic] [--fleet] [--privacy 1|2] [--no-mouse]
vitals-odin daemon [--data DIR] [--socket PATH] [--listen ADDR[,ADDR]|none]
vitals-odin status | fsck
vitals-odin summary --since 7d [--json]
vitals-odin jobs [--since 7d] [--by label|as|repo] [--json]
vitals-odin export --since 2h [--until T] [--step S] [--metrics a,b] [--wall] --csv
vitals-odin import-host-telemetry DIR [--data DIR]
```

Options may come before the command (`vitals-odin --data D daemon`).

The btop view has the process and sensors boxes (keys `c`/`m`/`d`/`n`/`e`
sort the process list, `↑`/`↓` and `PgUp`/`PgDn` scroll it, `o` shows or
hides the boxes), mouse and touch input (SGR mouse modes 1000/1002/1006,
only on a terminal and turned off on every exit, `^Z`, signal and crash;
clicks act on release over the same target; the wheel scrolls 3 rows in the
host view and one card row in the fleet), a narrow host page taller than
the window that scrolls, and a fleet view of up to 256 hosts that scrolls
by card rows. `--no-mouse` or `mouse = false` in the config leaves the
terminal's own selection alone. `[api] proc_args` (`local`, `all`, `none`)
says which clients get process command lines.

`daemon --listen ADDR,...` (not in Zig) replaces `[api] listen`, so a second
daemon can serve its own port without changing the shared config;
`--listen none` turns TCP off.

For screenshots and tests: `--dump WxH` (or `--dump-ansi WxH`) renders one
frame as text, with `--zoom N`, `--jobs`, `--fleet`, `--scroll N` (card rows
in the fleet, rows of a host page) and `--keys STR` (keys pressed first,
SGR mouse reports included, e.g. `--keys $'\e[<65;10;5M'` for a wheel step).

Development commands, not in the usage text: `chunk-stats FILE`,
`recode IN OUT`, `bench-sample`, `fuzz-chunks --from DATA`, `fuzz-wal`.

## Tests

- `./build.sh test`: unit tests, including the Zig regression tests ported
  with each fix (daemon limits, escape and mouse parsing, clicks, scrolling,
  layouts with the panels at every size, terminal mouse modes).
- `tests/compare-dump.py REF NEW`: `--dump` of two binaries against fake
  daemons (`parity/fakedaemon.py` plus fixed process and sensor answers),
  compared exactly with only the clock masked.
- `parity/run.sh --quick vitals-zig testlangs/odin/build/vitals-odin`: the repo's
  parity harness.

See [docs/COMPARISON.md](docs/COMPARISON.md) for how the port compares with
Zig (size, CPU and memory, safety, bugs found).

## License

MIT, see [LICENSE](LICENSE).

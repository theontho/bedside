# vitals-swift

A port of vitals (Zig) to Swift. vitals is a small system-stats daemon with a
columnar time-series store and a terminal UI. vitals-swift uses the same
on-disk format (`docs/FORMAT.md`), the same wire protocol
(`docs/PROTOCOL.md`), the same CLI and the same config keys.
Its daemon and TUI interoperate with the Zig, Rust, C and other ports in both
directions, and two daemons can hand the same data directory back and forth.
The parity target is Zig `main` (the zig-fixes, zig-panels and zig-mouse
merges included): process and sensors boxes, mouse and touch, the scrolling
fleet and host views behave as described in the top-level `README.md`.

It has no package dependencies. It uses only the Swift standard library,
libc (through the `Darwin`, `Glibc` or `Musl` module) and OS frameworks:

- **macOS:** IOKit and CoreFoundation are linked. IOReport, SMC, notify(3)
  and libproc are reached through IOKit or loaded with `dlsym`.
- **Linux:** NVML is loaded with `dlopen`. RAPL is read through the existing
  `vitals-rapl` setcap helper.
- **No Foundation in the source.** On Linux, linking Foundation statically
  would add about 50 MB; see `docs/COMPARISON.md`. On macOS the IOKit overlay
  still links Foundation.framework, which is part of the OS and costs nothing.
- **Own xz decoder** (`XZ.swift`, LZMA2) for `import-host-telemetry`.

## Build

Swift 5.10 or newer (tested with Xcode's Swift 6.4 on macOS and 6.2.1 on Linux):

```sh
swift build -c release            # .build/release/vitals-swift
swift test                        # unit tests (XCTest)
```

### Linux (Arch is not an official Swift platform)

The Ubuntu 24.04 toolchain tarball works on Arch at user level:

```sh
mkdir -p ~/.local/opt && cd ~/.local/opt
curl -LO https://download.swift.org/swift-6.2.1-release/ubuntu2404/swift-6.2.1-RELEASE/swift-6.2.1-RELEASE-ubuntu24.04.tar.gz
tar xf swift-6.2.1-RELEASE-ubuntu24.04.tar.gz && mv swift-6.2.1-RELEASE-ubuntu24.04 swift-6.2.1
# Arch ships newer sonames than Ubuntu; the toolchain's own tools need these two:
cd swift-6.2.1/usr/lib/swift/linux
ln -s /usr/lib/libncursesw.so.6 libncurses.so.6
ln -s /usr/lib/libxml2.so.16 libxml2.so.2
export PATH=~/.local/opt/swift-6.2.1/usr/bin:$PATH
```

The linker prints harmless "no version information available" warnings for
the two symlinked libraries.

Two kinds of Linux binary build:

```sh
# glibc, Swift runtime linked statically: the installed build (NVML works)
swift build -c release --static-swift-stdlib
# fully static musl, cross-compiled from macOS with the static Linux SDK
swiftly install 6.2.1
swift sdk install <swift-6.2.1-RELEASE_static-linux-0.0.1 bundle URL>
~/.swiftly/bin/swift build -c release --swift-sdk x86_64-swift-linux-musl
```

Linux release builds are stripped at link time (`Package.swift` passes
`--strip-all` to the linker on Linux, release only): the glibc build would
otherwise carry about 9 MB of symbols and debug info (17.8 MB installed
before branch fixes4). The macOS build is unchanged.

The musl binary has no dependencies at all. A static binary cannot `dlopen`,
though, so NVML (NVIDIA GPU) series are missing; use the glibc build on GPU hosts.

| Linux build (x86_64, stripped) | size | runtime dependencies |
|---|---|---|
| glibc, `--static-swift-stdlib` | 8.5 MB | libc, libm, libstdc++, libgcc_s |
| glibc, dynamic Swift runtime | 0.7 MB | the above plus 8 .so files from the toolchain (libswiftCore, libdispatch and others) |
| musl, fully static | 10.0 MB | none (no NVML) |
| macOS arm64 | 0.9 MB | system libswiftCore, IOKit, CoreFoundation |

## Usage

The commands are the same as vitals:

```
vitals-swift [--host NAME|ADDR] [--style btop|classic] [--fleet] [--no-mouse]   TUI
vitals-swift daemon [--data DIR] [--socket PATH] [--listen ADDR[,ADDR]|none]
vitals-swift status | fsck
vitals-swift summary --since 7d [--json]
vitals-swift jobs [--since 7d] [--by label|as|repo] [--json]
vitals-swift export --since 2h [--until T] [--step S] [--metrics a,b] [--wall] --csv
vitals-swift import-host-telemetry DIR
```

`--listen` (as in vitals-c) overrides `[api] listen` from the shared config, so
a second daemon can serve its own port. `--listen none` turns TCP off.

The development commands are not in the usage text:

- `chunk-stats FILE`
- `recode IN OUT`: decode and re-encode a chunk, and report whether the bytes
  are identical.
- `rebuild-rollups SRC DST`
- `fuzz-chunks --from DATA [--out DIR] [-n N] [--seed S]`
- `fuzz-wal [-n N] [--seed S]`: replays WALs with CRC-valid mutated records.
- `bench-sample [-n N]`, `bench-jobs [-n N]`
- `--dump WxH [--zoom N] [--jobs] [--ansi] [--scroll N] [--keys STR]`:
  render one TUI frame to stdout. `--scroll` scrolls the fleet by card rows
  or a tall host page by rows; `--keys` applies keys first, mouse reports
  included (`--keys $'o\e[<65;10;5M'`).

The TUI as in Zig main:

- **Process and sensors boxes** (btop view) for daemons that advertise
  `procs=` / `sensors=1`; sort keys `c m d n e`, `↑↓` / `PgUp` / `PgDn`
  scroll the list, `o` toggles the boxes. The daemon scans processes only
  while a client asks (`p` requests), and command lines go only to Unix
  socket clients unless `[api] proc_args = "all"`.
- **Mouse and touch**: SGR mouse reporting (1000/1002/1006) on a terminal,
  off with `--no-mouse` or `mouse = false`. It is turned off before the main
  screen comes back on every exit, `^Z`, `SIGTERM`/`INT`/`HUP`/`QUIT` and
  crash signal (Swift's own traps, `SIGTRAP`/`SIGILL`, included).
- **Scrolling**: the fleet shows up to 256 hosts and scrolls by card rows; a
  narrow host view too short for every box becomes a taller page that
  scrolls.

## Installed instances

Each instance is named after its implementation, so it runs beside the Zig daemon:

| host | service | data | socket | TCP |
|---|---|---|---|---|
| mac | LaunchAgent `com.theontho.vitals-swift` (log `~/Library/Logs/vitals-swift.log`) | `~/.local/state/vitals-swift` | `~/.local/state/vitals-swift/sock` | tailnet IP `:7783` |
| gpu-box, nas | systemd user unit `vitals-swift.service` | `~/.local/state/vitals-swift` | `$XDG_RUNTIME_DIR/vitals-swift.sock` | tailnet IP `:7783` |

By default `vitals-swift` reads `~/.config/vitals-swift/config.toml` (or
`$XDG_CONFIG_HOME/vitals-swift/config.toml`), keeps its data in
`~/.local/state/vitals-swift` and uses the socket `$XDG_RUNTIME_DIR/vitals-swift.sock`
(`sock` in the data directory when `XDG_RUNTIME_DIR` is unset), so its TUI
and CLI talk to the vitals-swift daemon rather than the Zig one. That config takes
the same keys as vitals; point `[api] listen` and every `[hosts]` entry at
port 7783 so the fleet view also reads vitals-swift daemons. `--config`,
`--socket` or `--host` reach another implementation.

Templates are in `dist/`. The plist uses ProcessType Standard and Nice 5,
without LowPriorityIO: with Background, the daemon was starved for seconds under
heavy load and clients timed out. In the plist, replace `__HOME__` with your
home directory; in the unit, replace `TAILNET_IP`.

```sh
install -m 0755 .build/release/vitals-swift ~/.local/bin/vitals-swift.new && mv -f ~/.local/bin/vitals-swift.new ~/.local/bin/vitals-swift
sed "s#__HOME__#$HOME#g" dist/com.theontho.vitals-swift.plist > ~/Library/LaunchAgents/com.theontho.vitals-swift.plist
launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.theontho.vitals-swift.plist
```

Example: `vitals-swift --host 100.64.0.2:7783`, or `vitals-zig --host 100.64.0.2:7783`.

See `docs/COMPARISON.md` for how the Swift version compares with the others,
and `docs/WINDOWS.md` for the native Windows 11 evaluation and toolchain blocker.

## License

MIT, see [LICENSE](LICENSE).

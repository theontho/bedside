# vitals-c

A port of [vitals](https://github.com/theontho/vitals) (Zig, at parity with
main bbb632a) to plain C17. It is a
small system-stats daemon with a columnar time-series store and a terminal UI.
It uses the same on-disk format (`docs/FORMAT.md` in the Zig repo), the same
wire protocol (`docs/PROTOCOL.md`), the same CLI and the same
config keys. Zig, Rust and C daemons and TUIs can therefore
read each other's data and talk to each other.

The only dependencies are libc, pthreads and the OS frameworks:

- macOS: IOKit and CoreFoundation, linked; IOReport and IOHID, loaded with `dlsym`.
- Linux: NVML, loaded with `dlopen`, and the existing `vitals-rapl` setcap
  helper for RAPL.

## Build

```sh
make            # build/vitals-c (clang on macOS, cc on Linux; -O2 -flto; -Wall -Wextra -Werror)
make test       # unit tests built with AddressSanitizer + UBSan
make asan       # build/vitals-c-asan, the whole program with sanitizers
make check      # tests plus a WAL fuzz pass under the sanitizers
```

## Usage

The commands are the same as vitals:

```
vitals-c [--host NAME|ADDR] [--style btop|classic] [--privacy 1|2] [--fleet] [--no-mouse]   TUI
vitals-c daemon [--data DIR] [--socket PATH] [--listen ADDR[,ADDR]]
vitals-c status | fsck
vitals-c summary --since 7d [--json]
vitals-c jobs [--since 7d] [--by label|as|repo] [--json]
vitals-c export --since 2h [--until T] [--step S] [--metrics a,b] [--wall] --csv
vitals-c import-host-telemetry DIR [--data DIR]
```

`--privacy` (or `p` in the TUI, which cycles 0, 1, 2) is for screenshots,
as in vitals: 1 shows hosts as "host N" (tab order) and hides IP addresses in
the btop, classic and fleet views and in connection messages; 2 also hides
CPU and GPU models and interface names, and shows disks and volumes as
`disk1`, `vol1`. The footer shows the level.

`--listen` is new in vitals-c. It replaces `[api] listen` from the config, so
a second daemon can serve its own port without changing the shared config.
`--listen none` turns TCP off.

The development commands are not in the usage text:

- `chunk-stats FILE`
- `recode IN OUT`: decode and re-encode a chunk, and report whether the bytes
  are identical.
- `rebuild-rollups SRC DST`: rebuild the 1m and 15m tiers from raw chunks.
- `fuzz-chunks --from DATA [--out DIR] [-n N] [--seed S]`
- `fuzz-wal [-n N] [--seed S]`
- `bench-sample [-n N] [--sleep-ms MS]`
- `bench-jobs`
- `--dump WxH [--zoom N] [--jobs] [--keys K] [--scroll N]` (up to 900x1000; `--zoom` takes 0 to 4; `--keys` replays key bytes and `--scroll` scrolls the page before the dump)

The TUI has the btop view's process and sensors boxes (sort keys `c m d n e`,
`o` opens the process page), mouse clicks, wheel and touch scrolling, and
scrolling pages, as in vitals. `--no-mouse` (or `mouse = false` in the
config) leaves the terminal's own selection alone.

`import-host-telemetry` uses its own xz/LZMA2 decoder (`src/xz.c`, about 600
lines). It accepts and rejects exactly what Zig's `xzText` does (its own xz
container around `std.compress.lzma2`, Zig main bbb632a): block header CRC32,
reserved bits and sizes, each block's CRC32/CRC64/SHA-256, the index and the
footer are verified, and any failure or cut prints `PATH: ReadFailed` and
skips the file. So both binaries print the same lines and write the same
chunks for the same archives.

## Installed instances

Each instance is named after its implementation, so it runs beside the Zig daemon:

| host | service | data | socket | TCP |
|---|---|---|---|---|
| mac | LaunchAgent `com.theontho.vitals-c` (log `~/Library/Logs/vitals-c.log`) | `~/.local/state/vitals-c` | `~/.local/state/vitals-c/sock` | tailnet IP `:7779` |
| gpu-box, nas | systemd user unit `vitals-c.service` | `~/.local/state/vitals-c` | `$XDG_RUNTIME_DIR/vitals-c.sock` | tailnet IP `:7779` |

By default `vitals-c` reads `~/.config/vitals-c/config.toml` (or
`$XDG_CONFIG_HOME/vitals-c/config.toml`), keeps its data in
`~/.local/state/vitals-c` and uses the socket `$XDG_RUNTIME_DIR/vitals-c.sock`
(`sock` in the data directory when `XDG_RUNTIME_DIR` is unset), so its TUI
and CLI talk to the vitals-c daemon rather than the Zig one. That config takes
the same keys as vitals; point `[api] listen` and every `[hosts]` entry at
port 7779 so the fleet view also reads vitals-c daemons. `--config`,
`--socket` or `--host` reach another implementation.

The LaunchAgent runs as `ProcessType` `Standard` without `LowPriorityIO`, as
the Zig, Rust and Odin agents now do: `Background` pins a daemon to the
efficiency cores and throttles its I/O, and under heavy load the daemon
stalled long enough for clients to time out. The daemon uses about 0.2% of a
core, so normal priority costs nothing.

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>com.theontho.vitals-c</string>
  <key>ProgramArguments</key><array>
    <string>/Users/YOU/.local/bin/vitals-c</string><string>daemon</string>
    <string>--data</string><string>/Users/YOU/.local/state/vitals-c</string>
    <string>--socket</string><string>/Users/YOU/.local/state/vitals-c/sock</string>
    <string>--listen</string><string>TAILNET-IP:7779</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ThrottleInterval</key><integer>10</integer>
  <key>ProcessType</key><string>Standard</string>
  <key>Nice</key><integer>5</integer>
  <key>StandardErrorPath</key><string>/Users/YOU/Library/Logs/vitals-c.log</string>
</dict></plist>
```

Load it with `launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.theontho.vitals-c.plist`
(after `launchctl bootout gui/$(id -u)/com.theontho.vitals-c` when changing it).

The binary is `~/.local/bin/vitals-c`. Example:
`vitals-c --host 100.64.0.2:7779`, or `vitals-zig --host 100.64.0.2:7779`.

See `docs/COMPARISON.md` for how the C version compares with the Zig and
Rust versions.

## License

MIT, see [LICENSE](LICENSE).

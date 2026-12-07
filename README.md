# vitals-rs

A Rust implementation of [vitals](https://github.com/theontho/vitals), a
small native system monitor for Linux and macOS. It uses the same on-disk
format and the same wire protocol, so either implementation can read the
other's data directory and talk to the other's daemon:

- Chunk files written by one implementation pass the other's `fsck`.
- The two produce identical `summary`, `export` and `jobs` output from the
  same data.
- Re-encoding a Zig chunk in Rust gives the same bytes.
- Each TUI works against the other's daemon.

The parity target is vitals at
[9724d45](https://github.com/theontho/vitals/commit/9724d45). Later Zig
features are listed in [docs/COMPARISON.md](docs/COMPARISON.md#feature-gap).

It has three parts:

- **`vitals-rs daemon`** samples the machine every second (every 2 s on
  macOS) and stores the samples in a compact columnar time-series store:
  - raw data for 30 days, 1-minute rollups for 2 years, 15-minute rollups
    for 10 years;
  - a write-ahead log, so a crash loses at most 5 s;
  - a read-only API on a Unix socket and optional TCP listeners.
- **`vitals-rs`** is a terminal UI:
  - it uses the local daemon, a remote one, or samples by itself;
  - history zoom (live/1h/1d/1w/1mo) with scrollback;
  - a per-job view;
  - a power and cost line.
- **`vitals-rs summary | jobs | export | status | fsck | import-host-telemetry`**
  report on the stored data.

What it measures:

- **Linux:**
  - from `/proc` and `/sys`: CPU, per-core load, pressure (PSI), memory,
    swap, zram, ZFS ARC, disk and network I/O, temperatures;
  - NVIDIA GPUs through NVML (loaded with dlopen at run time);
  - AMD `gpu_metrics`;
  - CPU package power from RAPL, through the existing `vitals-rapl`
    helper;
  - per-cgroup [agent-coord](https://github.com/theontho/skill-dump) job
    tracking, with apportioned energy.
- **macOS:** from Mach, IOKit, IOReport and IOHID, all without sudo: CPU,
  E/P clusters, memory, disks, network, CPU/GPU/ANE/DRAM power, GPU
  utilization, temperatures, battery and thermal pressure.

Optionally it polls a Shelly or Tasmota smart plug for power measured at
the wall.

## Side by side with vitals (Zig)

vitals-rs defaults to its own paths and port, so the two daemons can run on
the same machine without conflict:

| | vitals (Zig) | vitals-rs |
|---|---|---|
| binary | `vitals` | `vitals-rs` |
| config | `~/.config/vitals/config.toml` | `~/.config/vitals-rs/config.toml` |
| data | `~/.local/state/vitals` | `~/.local/state/vitals-rs` |
| socket | `$XDG_RUNTIME_DIR/vitals.sock` | `$XDG_RUNTIME_DIR/vitals-rs.sock` |
| TCP (`[api] listen`) | 7777 | 7778 (default port for host addresses without one) |

To use one implementation's client against the other's daemon, pass
`--socket` or `--host`. The daemon adds `impl=vitals-rs` to its info reply;
the protocol says clients ignore unknown keys.

## Install

Requires Rust 1.88 or newer. Development uses 1.96.1.

```sh
cargo build --release
install -m 0755 target/release/vitals-rs ~/.local/bin/vitals-rs
cargo test                       # unit tests
```

Dependencies:

- `libc`, for system calls;
- `lzma-rs`, the xz decoder for `import-host-telemetry`.

Everything else is written by hand, including CRC32, JSON, the terminal UI,
the plug's HTTP client and the macOS framework bindings.
[docs/DEV-NOTES.md](docs/DEV-NOTES.md) explains why.

### CPU power on Linux (optional)

vitals-rs uses the **same** `vitals-rapl` helper as vitals, with the same
pipe protocol. It looks for the helper next to its own binary, then in
`/usr/local/bin`. If vitals is installed, nothing more is needed. If not,
build the helper from the vitals repository and install it as that README
describes.

### Running the daemon as a user service

These examples are not installed for you.

Linux, `~/.config/systemd/user/vitals-rs.service`:

```ini
[Unit]
Description=vitals-rs system stats daemon
[Service]
ExecStart=%h/.local/bin/vitals-rs daemon
Restart=on-failure
Nice=5
[Install]
WantedBy=default.target
```

Then run `systemctl --user daemon-reload && systemctl --user enable --now vitals-rs`.

macOS, `~/Library/LaunchAgents/com.theontho.vitals-rs.plist`:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>com.theontho.vitals-rs</string>
  <key>ProgramArguments</key><array>
    <string>/Users/YOU/.local/bin/vitals-rs</string><string>daemon</string>
  </array>
  <key>KeepAlive</key><true/>
  <key>ProcessType</key><string>Background</string>
  <key>StandardErrorPath</key><string>/tmp/vitals-rs.log</string>
</dict></plist>
```

Then run `launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.theontho.vitals-rs.plist`.

Only one daemon can use a data directory at a time; `<data>/lock` enforces
this. For tests, use `--data DIR --socket PATH`.

## Usage

```
vitals-rs [--host NAME|ADDR]                 TUI (local daemon by default)
vitals-rs daemon [--data DIR] [--socket P]   collector + read-only API
vitals-rs status                             daemon, storage use per tier, projection
vitals-rs summary --since 7d [--json]        avg/p5/p50/p95/max, time above thresholds,
                                             kWh, cost, idle floor and its yearly cost
vitals-rs jobs [--since 7d] [--by label|as|repo] [--json]
vitals-rs export --since 2h [--until T] [--step 1m] [--metrics a,b] [--wall] --csv
vitals-rs fsck                               verify every chunk (CRC and decode)
vitals-rs import-host-telemetry DIR          import the older Python collector's archives
```

Every command also accepts `--config PATH`, `--data DIR` and `--socket PATH`.

`--since` accepts `30m`, `12h`, `7d`, `2w`, `3mo`, `1y`, or a local time such
as `2026-12-01` or `2026-12-01 08:00`.

TUI keys:

| Key | Action |
|---|---|
| `q` | quit |
| `tab` / `shift-tab`, or `1`–`9` | switch host |
| `+` / `z` | zoom in |
| `-` / `Z` | zoom out (live → 1h → 1d → 1w → 1mo) |
| `←` / `→`, or `h` / `l` | scroll back and forth |
| `L` / `g` | back to live |
| `j` | jobs view |
| `r` | reconnect |

## Configuration

`~/.config/vitals-rs/config.toml` uses the same keys as vitals. Every key is
optional:

```toml
price_per_kwh = 0.55          # enables cost figures
currency = "$"
baseline_watts = 30           # unmeasured parts, for the wall estimate
psu_efficiency = 0.9

[retention]                   # days, or 30d / 2y
raw = 30
1m = 730
15m = 3650

[api]
listen = ["100.64.0.1:7778"]  # read-only TCP API; retried every 30 s until it binds

[hosts]                       # for the TUI (tab / 1-9) and --host
gpu-box = "100.64.0.2:7778"

[plug]                        # optional smart plug -> p.wall
type = "shelly"               # shelly | shelly1 | tasmota
url = "http://192.0.2.10"
```

## Documentation

- On-disk format and wire protocol: [FORMAT.md](https://github.com/theontho/vitals/blob/main/docs/FORMAT.md)
  and [PROTOCOL.md](https://github.com/theontho/vitals/blob/main/docs/PROTOCOL.md)
  in the vitals repository. Both implementations follow them.
- [docs/DEV-NOTES.md](docs/DEV-NOTES.md): build times, code size, tests,
  footprint, storage size, dependencies and bugs.
- [docs/COMPARISON.md](docs/COMPARISON.md): Zig vs Rust.

## License

MIT

# vitals-go

A port of vitals (the Zig program at the repository root) to Go. It is a
small system-stats daemon with a columnar time-series store and a terminal
UI. It uses the same on-disk format (`docs/FORMAT.md`), the same wire
protocol (`docs/PROTOCOL.md`), the same CLI and the same config keys, so
Zig, Rust, Odin, C and Go daemons and TUIs read each other's data and talk to
each other.

It uses only the Go standard library and the OS:

- macOS: cgo for IOKit and CoreFoundation (linked) and for IOReport and
  IOHID (loaded with `dlsym`, as the Zig version does).
- Linux: pure Go (`syscall`), except NVML, which needs `dlopen` and so cgo.
  A `CGO_ENABLED=0` build works everywhere else and simply has no NVIDIA
  GPU series. RAPL is read through the existing setcap `vitals-rapl` helper.
- `import-host-telemetry` uses a small xz/LZMA2 decoder written for this port
  (`internal/xz`), since the standard library has none.

## Build

Go 1.27 or newer (developed with go1.27.3).

```sh
cd testlangs/go
go build -o build/vitals-go ./cmd/vitals-go                 # native (macOS needs cgo, the default)
go build -trimpath -ldflags=-s -o build/vitals-go ./cmd/vitals-go   # stripped release binary

# Linux x86_64 from a Mac. NVML needs cgo; zig is a convenient cross C compiler:
CGO_ENABLED=1 GOOS=linux GOARCH=amd64 CC="zig cc -target x86_64-linux-gnu.2.28" \
  go build -trimpath -ldflags=-s -o build/vitals-go-linux ./cmd/vitals-go
# or without NVML, fully static:
CGO_ENABLED=0 GOOS=linux GOARCH=amd64 go build -trimpath -ldflags=-s -o build/vitals-go-linux-nocgo ./cmd/vitals-go

go test ./...            # unit tests
go test -race ./...      # the same under the race detector
go vet ./...
tests/compare-cli.sh vitals-zig build/vitals-go DATA_DIR   # CLI output vs Zig
```

## Usage

The commands are the same as vitals:

```
vitals-go [--host NAME|ADDR] [--style btop|classic] [--privacy 1|2] [--fleet]   TUI
vitals-go daemon [--data DIR] [--socket PATH] [--listen ADDR[,ADDR] | none]
vitals-go status | fsck
vitals-go summary --since 7d [--json]
vitals-go jobs [--since 7d] [--by label|as|repo] [--json]
vitals-go export --since 2h [--until T] [--step S] [--metrics a,b] [--wall] --csv
vitals-go import-host-telemetry DIR [--data DIR]
```

`--listen` (as in vitals-c) replaces `[api] listen` from the config, so a
second daemon can serve its own port without changing the shared config.
Like vitals-c, the usage text leaves it out, so `--help` is Zig's byte for byte.

The TUI follows Zig main, including the parts added after the first port:

- The **process box** (btop style, and the classic page) asks the daemon
  with `p` requests only while it is on screen; the daemon scans processes
  only while a client asked in the last 10 s, at most every 2 s (every 4 s
  on hosts with more than about 1,000 processes; the `P` header's
  `interval=`). Sort keys,
  `PgUp`/`PgDn` and the wheel work as in vitals. Command lines go only to
  Unix-socket clients unless `[api] proc_args = "all"` (`"none"` sends none).
- The **sensors box** (`n` requests) lists every hwmon, RAPL, NVML, APU and
  battery reading on Linux, and SMC temperatures, rails and fans on macOS
  (`fan.N` series and info keys, as in Zig). `o` shows or hides both boxes.
- **Mouse and touch**: clicks on footer hints and sort keys, the wheel and
  swipes scroll; `--no-mouse` (config `mouse = false`) turns reporting off.
- Narrow terminals page the host view (`PgUp`/`PgDn`, wheel); the fleet view
  scrolls by card rows and shows up to 256 hosts.
- `--dump` takes `--scroll N` and `--keys` (keys and mouse reports, e.g.
  `--keys $'\e[<65;10;5M'`), as in vitals.

Developer commands, not in the usage text:

- `chunk-stats FILE`
- `recode IN [OUT]`: decode and re-encode a chunk and report whether the bytes are identical
- `rebuild-rollups SRC DST`: rebuild the 1m and 15m tiers from raw chunks
- `fuzz-chunks --from DATA [--out DIR] [-n N] [--seed S]`
- `fuzz-wal [-n N] [--seed S]`
- `bench-sample [-n N] [--sleep-ms MS]`, `bench-jobs [-n N]`
- `--dump WxH [--zoom N] [--jobs]`, `--dump-ansi WxH`

## Memory settings

The daemon sets `GOGC=50` and a soft memory limit of 24 MiB
(`debug.SetMemoryLimit`) unless `GOGC` or `GOMEMLIMIT` are set in its
environment. See `docs/COMPARISON.md` for their effect on RSS.

## Installed instances

Each instance is named after its implementation, so it runs beside the others:

| host | service | data | socket | TCP |
|---|---|---|---|---|
| mac | LaunchAgent `com.theontho.vitals-go` (log `~/Library/Logs/vitals-go.log`) | `~/.local/state/vitals-go` | `~/.local/state/vitals-go/sock` | tailnet IP `:7782` |
| gpu-box, nas | systemd user unit `vitals-go.service` | `~/.local/state/vitals-go` | `$XDG_RUNTIME_DIR/vitals-go.sock` | tailnet IP `:7782` |

By default `vitals-go` reads `~/.config/vitals-go/config.toml` (or
`$XDG_CONFIG_HOME/vitals-go/config.toml`), keeps its data in
`~/.local/state/vitals-go` and uses the socket `$XDG_RUNTIME_DIR/vitals-go.sock`
(`sock` in the data directory when `XDG_RUNTIME_DIR` is unset), so its TUI
and CLI talk to the vitals-go daemon rather than the Zig one. That config
takes the same keys as vitals; `[api] listen` and every `[hosts]` entry point
at port 7782 so the fleet view also reads vitals-go daemons. `--config`,
`--socket` or `--host` reach another implementation.

The LaunchAgent runs as `ProcessType` `Standard` without `LowPriorityIO`;
the systemd units use `Nice=5` and `CPUWeight=20`.

The binary is `~/.local/bin/vitals-go`. Example:
`vitals-go --host 100.86.204.19:7782`, or `vitals-zig --host 100.86.204.19:7782`.

See `docs/COMPARISON.md` for how the Go version compares with the Zig, Rust,
Odin and C versions, and for the one known gap (on macOS a `kill -SEGV` sent to the
TUI cannot be caught, so the terminal is not restored).

## License

MIT, see [LICENSE](LICENSE).

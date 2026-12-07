# vitals-c

A port of [vitals](https://github.com/theontho/vitals) (Zig) to plain C17. It is a
small system-stats daemon with a columnar time-series store and a terminal UI.
It uses the same on-disk format (`docs/FORMAT.md` in the Zig repo), the same
wire protocol (`docs/PROTOCOL.md`), the same CLI and the same
`~/.config/vitals/config.toml`. Zig, Rust and C daemons and TUIs can therefore
read each other's data and talk to each other.

The only dependencies are libc, pthreads and the OS frameworks:

- macOS: IOKit and CoreFoundation, linked; IOReport and IOHID, loaded with `dlsym`.
- Linux: NVML, loaded with `dlopen`, and the existing `vitals-rapl` setcap
  helper for RAPL.

## Build

```sh
make            # build/vitals-c (clang on macOS, cc on Linux; -Wall -Wextra -Werror)
make test       # unit tests built with AddressSanitizer + UBSan
make asan       # build/vitals-c-asan, the whole program with sanitizers
make check      # tests plus a WAL fuzz pass under the sanitizers
```

## Usage

The commands are the same as vitals:

```
vitals-c [--host NAME|ADDR] [--style btop|classic] [--fleet]   TUI
vitals-c daemon [--data DIR] [--socket PATH] [--listen ADDR[,ADDR]]
vitals-c status | fsck
vitals-c summary --since 7d [--json]
vitals-c jobs [--since 7d] [--by label|as|repo] [--json]
vitals-c export --since 2h [--until T] [--step S] [--metrics a,b] [--wall] --csv
```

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
- `--dump WxH [--zoom N] [--jobs]`

`import-host-telemetry` is not ported, because it needs an xz decoder. Use
the Zig binary for imports.

## Installed instances

Each instance is named after its implementation, so it runs beside the Zig daemon:

| host | service | data | socket | TCP |
|---|---|---|---|---|
| mac | LaunchAgent `com.theontho.vitals-c` (log `~/Library/Logs/vitals-c.log`) | `~/.local/state/vitals-c` | `~/.local/state/vitals-c/sock` | tailnet IP `:7779` |
| gpu-box, nas | systemd user unit `vitals-c.service` | `~/.local/state/vitals-c` | `$XDG_RUNTIME_DIR/vitals-c.sock` | tailnet IP `:7779` |

The binary is `~/.local/bin/vitals-c`. Example:
`vitals-c --host 100.86.204.19:7779`, or `vitals-zig --host 100.86.204.19:7779`.

See `docs/COMPARISON.md` for how the C version compares with the Zig and
Rust versions.

## License

MIT, see [LICENSE](LICENSE).

# vitals-cpp

A port of [vitals](https://github.com/theontho/vitals) (Zig) to C++23: a small
system-stats daemon with a columnar time-series store and a terminal UI. It
uses the same on-disk format (`docs/FORMAT.md` at the repo root), the same
wire protocol (`docs/PROTOCOL.md`), the same CLI and the same
config keys, so the Zig, Rust, Odin, C, Nim and C++
daemons and TUIs read each other's data and talk to each other.

The only dependencies are libc, the C++ standard library and the OS
frameworks:

- macOS: IOKit and CoreFoundation, linked; IOReport and IOHID, loaded with `dlsym`.
- Linux: NVML, loaded with `dlopen`, and the existing `vitals-rapl` setcap
  helper for RAPL.

## Build

Needs a C++23 compiler with `std::expected` and `std::format`: Apple clang 17+
or GCC 14+ (tested with Apple clang 21 and GCC 16). It's a plain Makefile;
header dependencies are tracked, so `make -jN` rebuilds only what changed.

```sh
make -j4        # build/vitals-cpp (-O2 -flto, stripped; -Wall -Wextra -Werror -Wshadow)
make debug      # build/vitals-cpp-debug (-O0 -g)
make asan       # build/vitals-cpp-asan, the whole program with ASan + UBSan
make test       # unit tests (tests/*.cpp) built with ASan + UBSan
make check      # tests plus short WAL, parser, xz and chunk fuzz passes under the sanitizers
```

Platform files are picked by name: `*_macos.cpp` builds on macOS only,
`*_linux.cpp` on Linux only, `*_none.cpp` everywhere except Linux.

## Usage

The commands are the same as vitals:

```
vitals-cpp [--host NAME|ADDR] [--style btop|classic] [--fleet] [--privacy 1|2]   TUI
vitals-cpp daemon [--data DIR] [--socket PATH] [--listen ADDR[,ADDR]|none]
vitals-cpp status | fsck
vitals-cpp summary --since 7d [--json]
vitals-cpp jobs [--since 7d] [--by label|as|repo] [--json]
vitals-cpp export --since 2h [--until T] [--step S] [--metrics a,b] [--wall] --csv
vitals-cpp import-host-telemetry DIR [--data DIR]
```

The TUI has the sensors and process panels (keys `c`/`m`/`d`/`n`/`e` sort
the process list, ↑↓ PgUp/PgDn scroll it, `o` toggles them), mouse and
touch input (SGR mouse modes 1000/1002/1006, only on a terminal; clicks act
on release; the wheel scrolls 3 rows in the host view and one card row in
the fleet) and a narrow, scrollable host page. `--no-mouse` or `mouse =
false` in the config leaves the terminal's own selection alone. For dumps,
`--scroll N` scrolls the page and `--keys` takes SGR mouse reports as well as
keys.

`--listen` (as in vitals-c) replaces `[api] listen` from the config, so a
second daemon can serve its own port without changing the shared config.
`--listen none` turns TCP off.

Development commands, not in the usage text: `chunk-stats FILE`,
`recode IN OUT`, `rebuild-rollups SRC DST`, `fuzz-chunks --from DATA [-n N] [--seed S]`,
`fuzz-wal [-n N] [--seed S]`, `fuzz-parsers [-n N] [--seed S]`,
`fuzz-xz [--from DIR] [-n N] [--seed S]` (mutated xz archives),
`bench-sample [-n N] [--sleep-ms MS]`, `bench-jobs`, and
`--dump WxH [--zoom N] [--jobs] [--fleet]` / `--dump-ansi WxH` for the TUI.

`import-host-telemetry` has its own xz/LZMA2 decoder (`src/xz.cpp`, no
third-party code). The LZMA2 data is decoded as Zig 0.17's standard library
does, and the container is checked as the Zig reference's own `xzText` does,
so the same archives give the same text and the same errors: each block
header's CRC32, reserved bits and sizes, each block's CRC32/CRC64/SHA-256,
the index and the footer are verified, and an archive that fails any of them
or is cut anywhere prints `PATH: ReadFailed` and is skipped. Bytes after the
footer are ignored.

## Error handling

Functions that can fail for reasons the caller must handle return
`Result<T>` = `std::expected<T, Error>` (`src/util.hpp`), where `Error`
carries an errno value and a message with context. `std::optional<T>` is used
when "absent or malformed" is all there is to say, which is the case for every
decoder of untrusted bytes (`Reader`, chunk entries, protocol frames, JSON,
/proc text). vitals-cpp code never throws; the only exception that can escape
is `std::bad_alloc` from the standard library, which terminates the program
just as Zig's OutOfMemory panic would.

Every OS resource has an owner: `Fd` for file descriptors, `CF<T>` /
`IOObj` / `IOConn` for CoreFoundation and IOKit objects, `DlLib` for
`dlopen` handles, `ScopeExit` for the odd C API without one.

## Installed instances

Each instance is named after its implementation, so it runs beside the others:

| host | service | data | socket | TCP |
|---|---|---|---|---|
| mac | LaunchAgent `com.theontho.vitals-cpp` (log `~/Library/Logs/vitals-cpp.log`) | `~/.local/state/vitals-cpp` | `~/.local/state/vitals-cpp/sock` | tailnet IP `:7781` |
| gpu-box, nas | systemd user unit `vitals-cpp.service` | `~/.local/state/vitals-cpp` | `$XDG_RUNTIME_DIR/vitals-cpp.sock` | tailnet IP `:7781` |

By default `vitals-cpp` reads `~/.config/vitals-cpp/config.toml` (or
`$XDG_CONFIG_HOME/vitals-cpp/config.toml`), keeps its data in
`~/.local/state/vitals-cpp` and uses the socket `$XDG_RUNTIME_DIR/vitals-cpp.sock`
(`sock` in the data directory when `XDG_RUNTIME_DIR` is unset), so its TUI
and CLI talk to the vitals-cpp daemon rather than the Zig one. That config takes
the same keys as vitals; point `[api] listen` and every `[hosts]` entry at
port 7781 so the fleet view also reads vitals-cpp daemons. `--config`,
`--socket` or `--host` reach another implementation.

The binary is `~/.local/bin/vitals-cpp`. The service definitions are in
`contrib/` (`@HOME@` and `@TAILNET_IP@` are filled in at install time). The
LaunchAgent uses `ProcessType` Standard with normal I/O priority and `Nice` 5;
the systemd unit uses `Nice=5` and `CPUWeight=20`.

Example: `vitals-cpp --host 100.64.0.2:7781`, or
`vitals-zig --host 100.64.0.2:7781`.

See `docs/COMPARISON.md` for how the C++ version compares with the Zig, Rust,
Odin and C versions.

## License

MIT, see [LICENSE](LICENSE).

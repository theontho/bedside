# vitals-objc

A port of [vitals](https://github.com/theontho/vitals) (Zig) to Objective-C
with ARC and Foundation. It is a small system-stats daemon with a columnar
time-series store and a terminal UI. It uses the same on-disk format
(`docs/FORMAT.md`), the same wire protocol (`docs/PROTOCOL.md`), the same CLI
and the same config keys, so the Zig, Rust, Odin, C and
Objective-C daemons and TUIs read each other's data and talk to each other.

Dependencies are the platform's Objective-C runtime and Foundation, libc and
the OS frameworks:

- macOS: Foundation, IOKit and CoreFoundation (linked); IOReport, IOHID and
  SystemConfiguration (loaded with `dlsym`).
- Linux: GNUstep Base (Foundation) on libobjc2, built from source user-level
  (below); NVML loaded with `dlopen`; the existing `vitals-rapl` helper for RAPL.

## Build

```sh
make            # build/vitals-objc (clang -fobjc-arc -O2 -flto; -Wall -Wextra -Werror)
make debug      # build/vitals-objc-debug (-O0 -g)
make test       # unit tests built with AddressSanitizer + UBSan
make asan       # build/vitals-objc-asan, the whole program with sanitizers
make check      # tests plus a WAL fuzz pass under the sanitizers
```

### Linux: GNUstep Base and libobjc2 (user-level)

Neither is packaged on the hosts, and nothing may be installed system-wide,
so both are built from source into `~/.local/opt/gnustep` with clang
(`GNUSTEP=` overrides the location). The recipe used on gpu-box (Arch,
clang 23):

```sh
# cmake from the official release tarball, into ~/.local/opt/cmake
git clone --depth 1 --branch v2.2.1 --recurse-submodules https://github.com/gnustep/libobjc2
cmake -G Ninja -DCMAKE_INSTALL_PREFIX=$HOME/.local/opt/gnustep -DTESTS=OFF \
      -DGNUSTEP_INSTALL_TYPE=NONE -DEMBEDDED_BLOCKS_RUNTIME=ON ..   # then ninja install
git clone --depth 1 --branch make-2_9_2 https://github.com/gnustep/tools-make
./configure --prefix=$HOME/.local/opt/gnustep --with-layout=fhs \
            --with-library-combo=ng-gnu-gnu --enable-objc-arc        # then make install
git clone --depth 1 --branch base-1_31_1 https://github.com/gnustep/libs-base
# clang 23 turns two old warnings into errors, and one header puts __block on an ivar:
sed -i 's/BLOCK_SCOPE GSScheduledBlock _block;/GSScheduledBlock _block;/' \
    Headers/Foundation/NSBackgroundActivityScheduler.h
CFLAGS="-Wno-error=incompatible-pointer-types -Wno-error=int-conversion" \
  ./configure --prefix=$HOME/.local/opt/gnustep --disable-tls --disable-xml \
              --disable-icu --disable-libdispatch --disable-zeroconf \
              --disable-importing-config-file                        # then make install
```

The binary carries an rpath of `$ORIGIN/../lib/vitals-objc`, so a host
without GNUstep (nas) only needs `libobjc.so.4.6` and
`libgnustep-base.so.1.31` copied to `~/.local/lib/vitals-objc/`.

## Usage

The commands are the same as vitals:

```
vitals-objc [--host NAME|ADDR] [--style btop|classic] [--fleet] [--privacy 1|2] [--no-mouse]   TUI
vitals-objc daemon [--data DIR] [--socket PATH] [--listen ADDR[,ADDR]]
vitals-objc status | fsck
vitals-objc summary --since 7d [--json]
vitals-objc jobs [--since 7d] [--by label|as|repo] [--json]
vitals-objc export --since 2h [--until T] [--step S] [--metrics a,b] [--wall] --csv
vitals-objc import-host-telemetry DIR
```

Options may come before or after the command (`vitals-objc --data D daemon`).

The parity target is Zig main, including its process and sensors boxes, mouse
and touch input and `import-host-telemetry`:

- The btop view has process and sensors boxes when the daemon offers them
  (`procs=` and `sensors=1` in its info). The keys `c`/`m`/`d`/`n`/`e` sort the
  processes, `↑`/`↓` and PgUp/PgDn scroll them, and `o` shows or hides the
  boxes. A narrow window too short for every box gets a page that scrolls.
  `[api] proc_args = "local" | "all" | "none"` decides which clients see
  command lines.
- On a terminal, the TUI turns on mouse reporting (1000/1002/1006). Clicks act
  on release, over the same footer hint, sort tag or fleet card. The wheel
  scrolls 3 rows in the host view and one card row in the fleet, and drags
  scroll like a swipe. `--no-mouse` or `mouse = false` in the config leave the
  terminal its own selection. Mouse reporting is turned off before the TUI
  leaves the alternate screen on every exit path: `q`, signals, a crash, an
  uncaught exception and `^Z` (SIGCONT takes the terminal back).
- The fleet view shows up to 256 hosts and scrolls by card rows. Name lookups
  run on a thread, and every resolved address is tried in turn.
- `import-host-telemetry DIR` imports host-telemetry archives. It uses its
  own xz/LZMA2 decoder (`src/VTXz.m`), and its output matches Zig's byte for
  byte. Block checks (CRC32, CRC64, SHA-256), the index and the footer are
  verified; an archive that fails any check or is cut anywhere prints
  `PATH: ReadFailed` and is skipped.

`--listen` (as in vitals-c) replaces `[api] listen` from the config, so a
second daemon can serve its own port without changing the shared config;
`--listen none` turns TCP off.

Development commands (not in the usage text): `chunk-stats FILE`,
`recode IN OUT`, `rebuild-rollups SRC DST`,
`fuzz-chunks --from DATA [--out DIR] [-n N] [--seed S]`,
`fuzz-wal [-n N] [--seed S]`, `bench-sample [-n N] [--sleep-ms MS]`,
`bench-jobs`, `--dump WxH [--zoom N] [--jobs] [--keys K] [--scroll N]`.
`--keys` takes key presses and mouse reports (for example `$'\e[<65;10;5M'`
for one wheel step down), which are applied before the screenshot.
`--scroll N` scrolls the page or the fleet by N rows first.

`tests/compare-dump.py` compares `--dump` output with vitals-zig against the
same daemon. `tests/compare-import.py` imports random and mutated archives
with both binaries and compares the output and every chunk file.

## Installed instances

| host | service | data | socket | TCP |
|---|---|---|---|---|
| mac | LaunchAgent `com.theontho.vitals-objc` (log `~/Library/Logs/vitals-objc.log`) | `~/.local/state/vitals-objc` | `~/.local/state/vitals-objc/sock` | tailnet IP `:7785` |
| gpu-box, nas | systemd user unit `vitals-objc.service` | `~/.local/state/vitals-objc` | `$XDG_RUNTIME_DIR/vitals-objc.sock` | tailnet IP `:7785` |

By default `vitals-objc` reads `~/.config/vitals-objc/config.toml` (or
`$XDG_CONFIG_HOME/vitals-objc/config.toml`), keeps its data in
`~/.local/state/vitals-objc` and uses the socket `$XDG_RUNTIME_DIR/vitals-objc.sock`
(`sock` in the data directory when `XDG_RUNTIME_DIR` is unset), so its TUI
and CLI talk to the vitals-objc daemon rather than the Zig one. That config takes
the same keys as vitals; point `[api] listen` and every `[hosts]` entry at
port 7785 so the fleet view also reads vitals-objc daemons. `--config`,
`--socket` or `--host` reach another implementation.

The service files are in `contrib/`. The LaunchAgent uses ProcessType
Standard and normal I/O priority, because Background starved the daemon
under heavy load. In the systemd unit, replace `TAILNET_IP`. Install the
binary with `install -m 0755 build/vitals-objc ~/.local/bin/vitals-objc.new &&
mv -f ~/.local/bin/vitals-objc.new ~/.local/bin/vitals-objc`.

The binary is `~/.local/bin/vitals-objc`. Example:
`vitals-objc --host 100.64.0.2:7785`, or `vitals-zig --host 100.64.0.2:7785`.

See `docs/COMPARISON.md` for how the Objective-C version compares with the
Zig, Rust, Odin and C versions, and `docs/WINDOWS.md` for the native Windows 11
evaluation and toolchain/runtime blocker.

## License

MIT, see [LICENSE](LICENSE).

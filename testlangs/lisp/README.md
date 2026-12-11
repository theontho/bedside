# vitals-lisp

A port of vitals (Zig, `testlangs/zig/src/`) to Common Lisp on SBCL. It is
a small system-stats daemon with a columnar time-series store and a
terminal UI. It uses the same on-disk format (`docs/FORMAT.md` in the repo
root), the same wire protocol (`docs/PROTOCOL.md`), the same CLI and the
same config keys as the Zig original, so its daemon and TUI interoperate
with every other port.

SBCL was chosen as the performant Lisp: a native-code compiler, type
declarations that the compiler uses (and checks), and `sb-alien` for the C
calls. The only dependencies are SBCL and the contribs that ship with it
(`sb-posix`; `sb-bsd-sockets` is loaded but unused), libc and the OS
frameworks:

- macOS: IOKit and CoreFoundation (loaded with `load-shared-object`);
  IOReport, IOHIDEventSystem and SystemConfiguration with `dlopen`/`dlsym`.
- Linux: NVML with `dlopen` at run time, and the Zig port's `vitals-rapl`
  setcap helper for RAPL (or direct powercap reads when they are readable).

No Quicklisp, no third-party systems; the unit tests use a 60-line runner
of their own (`tests/00-framework.lisp`).

## Build

Toolchain: SBCL 2.6.11 (`brew install sbcl` on macOS, arm64, with
`:sb-core-compression`; on Linux the official binary
tarball installed with `INSTALL_ROOT=~/.local/opt/sbcl sh install.sh`, used
as `SBCL=~/.local/opt/sbcl/bin/sbcl ./build.sh`).

```sh
./build.sh              # build/vitals-lisp: standalone executable
./build.sh test [NAME]  # unit tests (those whose name contains NAME)
./build.sh check        # compile and load everything, report problems
./build.sh compressed   # build/vitals-lisp-z: zstd-compressed core (macOS build only)
```

`build.lisp` compiles every file listed in `modules.sexp` in order into one
image and saves it with `save-lisp-and-die` (`:executable t`,
`:save-runtime-options t`, so the SBCL runtime parses none of the command
line: `vitals-lisp --help` and `--version` reach the program). The build
fails on any compiler WARNING, on a function defined in two files and on
a call to a function that no file defines.

### Safety settings

Every file compiles under `(sb-ext:restrict-compiler-policy 'safety 1)`:
no function can lower safety below 1, including the `(speed 3)` hot paths.
At safety 1 SBCL keeps:

- array bounds checks on every `aref`/`char`/`svref` (also in `(speed 3)`
  code);
- checks of declared types on arguments, typed slots and stores into
  specialized arrays (an `i64` slot refuses a bignum, an octet vector
  refuses 256), in the "weakened" form SBCL uses when speed > safety
  (it may check a simpler supertype);
- argument-count and keyword checks, and `the`/`check-type` assertions;
- no fixnum overflow ever (integers become bignums), so where Zig wraps
  the code says so (`i64+%`, `u64`), and where Zig saturates it says so
  (`i64+sat`, `sat-`).

Float traps are off (Zig semantics: inf and NaN, no exceptions), in the
main thread and in every thread the program starts.

## Usage

The commands are the same as vitals-zig's:

```
vitals-lisp [--host NAME|ADDR] [--style btop|classic] [--fleet] [--privacy 1|2] [--no-mouse]   TUI
vitals-lisp daemon [--data DIR] [--socket PATH] [--listen ADDR[,ADDR]]
vitals-lisp status | fsck
vitals-lisp summary --since 7d [--json]
vitals-lisp jobs [--since 7d] [--by label|as|repo] [--json]
vitals-lisp export --since 2h [--until T] [--step S] [--metrics a,b] [--wall] --csv
vitals-lisp import-host-telemetry DIR
```

`--listen` is an extension (as in vitals-c and vitals-nim): it replaces
`[api] listen` from the config; `--listen none` turns TCP off. It is not in
the usage text, which stays byte-identical to Zig's.

Development commands (not in the usage text): `chunk-stats FILE`,
`recode IN OUT`, `rebuild-rollups SRC DST`,
`fuzz-chunks --from DATA [--out DIR] [-n N] [--seed S]`,
`fuzz-wal [-n N] [--seed S]`, `bench-sample`, `bench-jobs`, `bench-procs`,
and the TUI's `--dump WxH`, `--dump-ansi WxH`, `--zoom N`, `--jobs`,
`--keys STR`, `--scroll N`.

By default `vitals-lisp` reads `~/.config/vitals-lisp/config.toml` (or
`$XDG_CONFIG_HOME/vitals-lisp/config.toml`), keeps its data in
`~/.local/state/vitals-lisp` and uses the socket
`$XDG_RUNTIME_DIR/vitals-lisp.sock` (`sock` in the data directory when
`XDG_RUNTIME_DIR` is unset), so it runs beside the other implementations.

## Install and service files

```sh
./build.sh && install -m 755 build/vitals-lisp ~/.local/bin/vitals-lisp
```

macOS LaunchAgent, `~/Library/LaunchAgents/com.theontho.vitals-lisp.plist`
(load it with `launchctl bootstrap gui/$(id -u) PATH`):

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>com.theontho.vitals-lisp</string>
  <key>ProgramArguments</key><array>
    <string>/Users/YOU/.local/bin/vitals-lisp</string><string>daemon</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>StandardErrorPath</key><string>/Users/YOU/Library/Logs/vitals-lisp.log</string>
</dict></plist>
```

Linux systemd user unit, `~/.config/systemd/user/vitals-lisp.service`
(`systemctl --user enable --now vitals-lisp`):

```ini
[Unit]
Description=vitals-lisp system stats daemon

[Service]
ExecStart=%h/.local/bin/vitals-lisp daemon
Restart=on-failure

[Install]
WantedBy=default.target
```

For TCP, set `[api] listen` in `~/.config/vitals-lisp/config.toml`, and
point `[hosts]` entries at the vitals-lisp ports so the fleet view reads
vitals-lisp daemons.

## Runtime knobs

- **Nursery:** `(setf (sb-ext:bytes-consed-between-gcs) 1MB)` at start-up.
  SBCL's default is 53 MB, and an idle daemon grows to it before the first
  GC. Idle daemon over 5 minutes on the Mac: 83.7 MB RSS with the default,
  67.5 MB with 1 MB, at the same CPU (0.71 s per 300 s; Zig: 15.0 MB,
  0.64 s). On gpu-box: 57.8 MB with the default and 44.6 MB with 1 MB, of
  which 7.9 MB is anonymous and the rest is file-backed core pages (Zig:
  14.7 MB). `VITALS_LISP_GC_BYTES=N` overrides it, and `0` keeps SBCL's
  default.
- **Dynamic space:** 1 GB, which is reserved address space, not memory. Set
  it with `DYN=MB ./build.sh` (saved in the executable), or at run time with
  `--dynamic-space-size` (as for `sbcl`).
- **Core compression:** off. `./build.sh compressed` gives a 12.4 MB
  binary instead of 45.9 MB, but start-up goes from about 25 ms to 55 ms
  and RSS rises by about 5 MB. It needs an SBCL built with
  `:sb-core-compression` (Homebrew's is; the official Linux tarball is not).
- **Signals:** SIGPIPE is ignored, so writes return EPIPE. SIGINT and
  SIGTERM stop the daemon cleanly; SIGWINCH resizes the TUI.

## Conventions

- **One package, mechanical names.** A Zig declaration `module.zig: fooBar`
  is `module-foo-bar`, a struct `Foo` is `(defstruct module-foo ...)`, a
  constant `+module-name+`, a global `*module-name*`. The port was written
  by several agents at once; the rule let each call the others' code
  before it existed, and the build's duplicate-definition check keeps the
  flat namespace honest.
- **Text is bytes.** A Zig `[]const u8` is a Lisp string whose characters
  are bytes (char-code 0..255): files, sockets, argv and `/proc` are read as
  Latin-1, so a UTF-8 name keeps its exact bytes and `length` is Zig's
  `.len`. Binary data (chunks, frames, the WAL) is
  `(simple-array (unsigned-byte 8) (*))`.
- **String literals are Zig's.** `build.lisp` reads the sources with a
  string reader that understands Zig's escapes (`\n`, `\x1b`, `\u{2026}`)
  and stores non-ASCII characters as their UTF-8 bytes, so Zig literals
  and format strings were copied verbatim.
- **Zig formatting.** `(zfmt "{s:<9} {d:.1}" ...)` and `(zprint out ...)`
  take Zig format strings, parsed at macro-expansion time. `{d}` on a float
  is `zig-float`, a port of Zig 0.17's Ryu (`binaryToDecimal`, f64 and f32)
  and its decimal layout, by way of `testlangs/c/src/zigfmt.c`, with its
  integer fast path. Like Zig's it runs on typed u64 arithmetic (a 64x64->128
  multiply per table half, no bignums), and `zprint` onto a `sys-out` writes
  numbers straight into its 64 KiB buffer. It is checked against 7,385 values
  printed by Zig (`tests/data/zigfmt-vectors.zig`).
- **Zig errors** are a `zig-error` condition carrying Zig's error name;
  `zcatch` is `catch`.

## Layout

`src/` mirrors the Zig modules (see `modules.sexp` for the load order):
`base` (types, byte strings, Zig integer and float semantics), `zigfmt`,
`sys`, `net` (sockets and poll), `codec`, `series`, `store`, `db`,
`config`, `proto`, `parse`, `fs`, `sensors`, `procs`, `nvml`, `energy`,
`plug`, `darwin` and `collect-macos` (macOS), `collect-linux`, `collect`,
`jobs`, `daemon`, `status`, `report`, `xz`, `import`, the TUI (`term`,
`graph`, `btheme`, `tui`, `btop`, `panels`, `fleet`, `jobsview`), `dev`
(development commands) and `main`. Tests are in `tests/`.

See `docs/COMPARISON.md` for how the Lisp version compares with the others.

## License

MIT, see [LICENSE](LICENSE).

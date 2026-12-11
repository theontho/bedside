# vitals-cs

A port of vitals (the Zig program at the repository root) to C# on .NET. It
is a small system-stats daemon with a columnar time-series store and a
terminal UI. It uses the same on-disk format (`docs/FORMAT.md`), the same wire
protocol (`docs/PROTOCOL.md`), the same CLI and the same config keys, so its
daemon and TUI read and talk to the Zig, Rust, C, Go and other daemons.

It uses only the .NET base class library and the OS, with no NuGet packages
at run time:

- libc through `[LibraryImport]` (source-generated P/Invoke): file
  descriptors, `poll`, Unix and TCP sockets, `flock`, termios, `ioctl`,
  `getifaddrs`, `sysctl`. The daemon is one `poll` loop over raw fds, as in
  Zig.
- macOS: IOKit, CoreFoundation and SMC through P/Invoke; IOReport, IOHID and
  SystemConfiguration through `NativeLibrary` and unmanaged function
  pointers; `proc_pid_rusage`/libproc; `nettop` started with `posix_spawn`.
- Linux: `/proc`, `/sys`, cgroups and hwmon read directly; NVML loaded with
  `NativeLibrary.TryLoad` (no NVIDIA driver, no GPU series); RAPL through the
  existing setcap `vitals-rapl` helper, started with `posix_spawn`.
- `import-host-telemetry` uses an xz/LZMA2 decoder written for this port
  (`src/Xz.cs`), since the BCL has none; CRC32 and CRC64 are hand-written
  too (`System.IO.Hashing` is a NuGet package).

## Build

.NET SDK 10.0.403 (runtime 10.0.14), C# 14. On the Mac the Homebrew SDK
(`/opt/homebrew/bin/dotnet`); on Linux the SDK installed user-level with
Microsoft's `dotnet-install.sh --version 10.0.403 --install-dir ~/.dotnet`.
NativeAOT also needs the platform linker (Xcode command line tools on the
Mac, clang on Linux) and downloads the ILCompiler package from nuget.org on
the first `restore` (build-time only; nothing from NuGet is in the binary).

```sh
cd testlangs/csharp

# NativeAOT, the default: one self-contained native binary (2.5 MB macOS arm64, 2.8 MB Linux x86_64)
dotnet publish src/vitals-cs.csproj -c Release -p:Aot=true -o build
#   Homebrew's SDK adds -lssl/-lcrypto/-lbrotli to every NativeAOT link; give the
#   linker Homebrew's lib dir (the csproj drops the unused dylibs again):
LIBRARY_PATH=/opt/homebrew/lib dotnet publish src/vitals-cs.csproj -c Release -p:Aot=true -o build

# framework-dependent JIT build (needs the .NET 10 runtime; set DOTNET_ROOT
# when the runtime is not in a default location, e.g. Homebrew's
# /opt/homebrew/opt/dotnet/libexec or ~/.dotnet)
dotnet publish src/vitals-cs.csproj -c Release -o build-jit

dotnet run --project tests            # unit tests (self-contained runner, no test packages)
dotnet run --project tests Codec      # only tests whose class or name contains "Codec"
```

The build has `TreatWarningsAsErrors`, nullable reference types and
`CheckForOverflowUnderflow` on (see `docs/COMPARISON.md`, "Safety").

## Usage

The commands are the same as vitals:

```
vitals-cs [--host NAME|ADDR] [--style btop|classic] [--privacy 1|2] [--fleet] [--no-mouse]   TUI
vitals-cs daemon [--data DIR] [--socket PATH] [--listen ADDR[,ADDR] | none]
vitals-cs status | fsck
vitals-cs summary --since 7d [--json]
vitals-cs jobs [--since 7d] [--by label|as|repo] [--json]
vitals-cs export --since 2h [--until T] [--step S] [--metrics a,b] [--wall] --csv
vitals-cs import-host-telemetry DIR [--data DIR]
```

`--listen` (as in vitals-c and vitals-go) replaces `[api] listen` from the
config; like them, the usage text leaves it out so `--help` is Zig's byte for
byte.

Developer commands, not in the usage text: `chunk-stats FILE`,
`recode IN [OUT]`, `rebuild-rollups SRC DST`,
`fuzz-chunks --from DATA [--out DIR] [-n N] [--seed S]`,
`fuzz-wal [-n N] [--seed S]`, `bench-sample`, `bench-jobs`, `bench-procs`,
and the TUI's `--dump WxH`, `--dump-ansi WxH`, `--zoom N`, `--jobs`,
`--scroll N`, `--keys K`.

## Runtime settings

Chosen in `src/vitals-cs.csproj` (see `docs/COMPARISON.md`, "Runtime
settings", for the measurements):

- NativeAOT for the shipped binary, with `InvariantGlobalization`,
  `UseSystemResourceKeys`, `StripSymbols` and NativeAOT's default
  `OptimizationPreference` (neither `Size` nor `Speed`; `Speed` measured
  within a few percent of it).
- Workstation, non-concurrent GC (`ServerGarbageCollection=false`,
  `ConcurrentGarbageCollection=false`): no background GC thread.
- `TieredPGO=true` (the .NET 10 default, stated for the JIT build).

One setting cannot be compiled in: on hosts with a large L3 cache the default
gen0 budget follows the cache size, and the idle daemon keeps up to ~14 MiB
of gen0 committed (gpu-box: 33 MiB RSS instead of 19 MiB). Set
`DOTNET_GCgen0size=100000` (hex: 1 MiB) in the service environment, as in the
examples below. It does not change CPU use.

## Installing

```sh
install -m 755 build/vitals-cs ~/.local/bin/vitals-cs
```

By default `vitals-cs` reads `~/.config/vitals-cs/config.toml` (or
`$XDG_CONFIG_HOME/vitals-cs/config.toml`), keeps its data in
`~/.local/state/vitals-cs` and uses the socket `$XDG_RUNTIME_DIR/vitals-cs.sock`
(`sock` in the data directory when `XDG_RUNTIME_DIR` is unset), so its TUI and
CLI talk to the vitals-cs daemon rather than the Zig one. The config takes
the same keys as vitals. `--config`, `--socket` or `--host` reach another
implementation. On Linux, RAPL power needs the setcap `vitals-rapl` helper
next to the binary or in `/usr/local/bin` (see the main README).

systemd user unit `~/.config/systemd/user/vitals-cs.service`:

```ini
[Unit]
Description=vitals-cs system stats daemon

[Service]
ExecStart=%h/.local/bin/vitals-cs daemon
Environment=DOTNET_GCgen0size=100000
Restart=on-failure
Nice=5
CPUWeight=20

[Install]
WantedBy=default.target
```

`systemctl --user daemon-reload && systemctl --user enable --now vitals-cs`.

LaunchAgent `~/Library/LaunchAgents/com.theontho.vitals-cs.plist`:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>com.theontho.vitals-cs</string>
  <key>ProgramArguments</key><array>
    <string>/Users/YOU/.local/bin/vitals-cs</string><string>daemon</string>
    <string>--data</string><string>/Users/YOU/.local/state/vitals-cs</string>
    <string>--socket</string><string>/Users/YOU/.local/state/vitals-cs/sock</string>
  </array>
  <key>EnvironmentVariables</key><dict>
    <key>DOTNET_GCgen0size</key><string>100000</string>
  </dict>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ThrottleInterval</key><integer>10</integer>
  <key>ProcessType</key><string>Standard</string>
  <key>Nice</key><integer>5</integer>
  <key>StandardErrorPath</key><string>/Users/YOU/Library/Logs/vitals-cs.log</string>
</dict></plist>
```

Load it with `launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.theontho.vitals-cs.plist`.
To serve the fleet view over the tailnet, add `--listen TAILNET-IP:PORT`
(or `[api] listen`) with the port assigned to this implementation.

See `docs/COMPARISON.md` for how the C# version compares with the others.

## License

MIT, see [LICENSE](LICENSE).

# vitals-java

A port of vitals (the Zig program in `testlangs/zig`) to Java. It is a small
system-stats daemon with a columnar time-series store and a terminal UI. It
uses the same on-disk format (`docs/FORMAT.md`), the same wire protocol
(`docs/PROTOCOL.md`), the same CLI and the same config keys, so its daemon and
TUI interoperate with the Zig one and the other ports, and its output is
byte-for-byte Zig's (including Zig's `{d}` float formatting).

It uses only the JDK:

- `java.base`, plus `jdk.unsupported` for `sun.misc.Signal` (SIGWINCH,
  SIGTSTP/SIGCONT and SIGHUP in the TUI; see docs/COMPARISON.md).
- The Foreign Function & Memory API (`java.lang.foreign`) for everything
  native: sysctl, Mach, libproc, IOKit, CoreFoundation, SMC, IOReport and
  IOHID on macOS; NVML (dlopen), statvfs, ioctl, pread on Linux; termios,
  flock, fsync, getifaddrs, localtime_r and clock_gettime on both. No JNI, no
  C code, no third-party libraries, no build tool.
- Unix domain sockets through `java.nio` (`UnixDomainSocketAddress`), one
  `Selector` per daemon and client.
- `import-host-telemetry` has its own xz/LZMA2 decoder (`Xz.java`), with the
  same container checks as Zig's `import.zig`.

## Toolchain

- macOS: OpenJDK 27.0.1 from Homebrew (`/opt/homebrew/opt/openjdk`,
  `openjdk version "27.0.1.0.3"`). The system default java is not used.
- Linux: Eclipse Temurin 27.0.1.1+4, installed user-level with
  `mise install java@temurin-27.0.1.1+4`
  (`~/.local/share/mise/installs/java/temurin-27.0.1.1+4`).
- Optional native image: GraalVM Community 25.0.2 (`native-image`), see below.

## Build

```sh
cd testlangs/java
./build.sh            # build/vitals-java (launcher), vitals-java.jar, vitals-java.aot
./build.sh test       # build, then run every unit test (147 tests)
./build.sh noaot      # build without the AOT cache training run
JAVA_HOME=/path/to/jdk-27 ./build.sh   # another JDK
```

`build.sh` is javac + jar: about 5 s for the 24k lines on an M1 Pro, plus
about 3 s for the AOT cache training run (a `--dump 120x40` with no daemon).
The jar is 544 KB; the AOT cache (JDK 25+ `-XX:AOTCache`, JEP 483/515) is
16 MB. The AOT cache records the jar's path: after moving the build, run
`./build.sh` at the new place (or keep it in `build/` and link to the
launcher). A stale or mismatched cache is ignored silently.

`build/vitals-java` is a shell launcher:

```sh
java -XX:+UseSerialGC -Xss512k -XX:-UsePerfData -Xmx256m -XX:MaxMetaspaceSize=64m \
     [-XX:TieredStopAtLevel=1 -XX:CICompilerCount=1 -XX:ReservedCodeCacheSize=16m] \
     -XX:AOTCache=build/vitals-java.aot --enable-native-access=ALL-UNNAMED \
     -Dsun.stdout.encoding=ISO-8859-1 -jar build/vitals-java.jar "$@"
```

The bracketed C1-only flags apply to the daemon and the TUI (and anything
else that is not a one-shot command); `export`, `summary`, `jobs`,
`import-host-telemetry`, `fsck`, `status`, `show` and `tail` run with the
JVM's default tiered compilation (C1 then C2).

`VITALS_JAVA_OPTS` replaces the JVM flags (and turns the AOT cache off, as
its flags must match). The launcher unsets `JAVA_TOOL_OPTIONS`,
`JDK_JAVA_OPTIONS` and `_JAVA_OPTIONS`: the JVM announces them on stderr
("Picked up JAVA_TOOL_OPTIONS ..."), which changed every command's output
under `agent-coord run` (it sets `-XX:MaxRAM`). Why these flags: see
docs/COMPARISON.md, "Runtime knobs".

A minimal runtime is `jlink --add-modules java.base,jdk.unsupported`
(42 MB on macOS) if you don't want a whole JDK on the host.

### Native image (optional, not the default)

```sh
G=~/.local/share/mise/installs/java/graalvm-community-25.0.2   # mise install java@graalvm-community-25.0.2
$G/bin/javac --release 25 -d native/classes $(find src -name '*.java')
# reachability metadata (FFM downcall shapes, reflection) from tracing runs:
$G/bin/java -agentlib:native-image-agent=config-merge-dir=meta ... vitals.Main <every command>
mkdir -p native/classes/META-INF/native-image/vitals && cp meta/reachability-metadata.json $_
$G/bin/native-image -H:+ForeignAPISupport -H:+SharedArenaSupport -H:+UnlockExperimentalVMOptions \
    --enable-native-access=ALL-UNNAMED -Dsun.stdout.encoding=ISO-8859-1 --gc=serial -O2 \
    -cp native/classes -o native/vitals-java vitals.Main
```

The source needs nothing newer than Java 25. The FFM downcall shapes must
all be listed ahead of time; a shape the tracing runs did not reach fails at
run time, which is why the JVM launcher stays the default.

## Usage

The same as vitals:

```
vitals-java [--host NAME|ADDR] [--style btop|classic] [--privacy 1|2] [--fleet] [--no-mouse]   TUI
vitals-java daemon [--data DIR] [--socket PATH]
vitals-java status | fsck
vitals-java summary --since 7d [--json]
vitals-java jobs [--since 7d] [--by label] [--json]
vitals-java export --since 2h [--until T] [--step S] [--metrics a,b] [--wall] --csv
vitals-java import-host-telemetry DIR [--data DIR]
```

Developer commands, not in the usage text: `chunk-stats FILE`,
`bench-sample [-n N] [--sleep-ms MS]`, `bench-jobs [-n N]`,
`bench-procs [-n N] [--sleep-ms MS]` (as Zig), and, like vitals-go,
`recode IN [OUT]`, `fuzz-chunks --from DATA [--out DIR] [-n N] [--seed S]`,
`fuzz-wal [-n N] [--seed S]`. The TUI takes `--dump WxH`, `--dump-ansi WxH`,
`--zoom N`, `--jobs`, `--scroll N` and `--keys` as Zig does.

## Files and defaults

- config: `~/.config/vitals-java/config.toml` (`$XDG_CONFIG_HOME/vitals-java/config.toml`),
  the same keys as vitals
- data: `~/.local/state/vitals-java`
- socket: `$XDG_RUNTIME_DIR/vitals-java.sock`, else `sock` in the data directory

So the Java daemon, TUI and CLI run beside the Zig ones without touching
them. `--config`, `--data`, `--socket` or `--host` reach another
implementation.

## Service files

Not installed by this branch. To run the daemon as a service, link the
launcher, e.g. `ln -s $PWD/build/vitals-java ~/.local/bin/vitals-java`
(it follows the link to find its jar and AOT cache).

macOS LaunchAgent, `~/Library/LaunchAgents/com.theontho.vitals-java.plist`:

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>com.theontho.vitals-java</string>
  <key>ProgramArguments</key>
  <array>
    <string>/Users/USER/src/bedside/testlangs/java/build/vitals-java</string>
    <string>daemon</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ProcessType</key><string>Standard</string>
  <key>StandardErrorPath</key><string>/Users/USER/Library/Logs/vitals-java.log</string>
</dict>
</plist>
```

`launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.theontho.vitals-java.plist`

Linux systemd user unit, `~/.config/systemd/user/vitals-java.service`:

```ini
[Unit]
Description=vitals-java system stats daemon

[Service]
ExecStart=%h/src/bedside/testlangs/java/build/vitals-java daemon
Restart=on-failure
Nice=5
CPUWeight=20

[Install]
WantedBy=default.target
```

`systemctl --user enable --now vitals-java`

## License

MIT, see [LICENSE](LICENSE).

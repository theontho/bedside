# vitals-kt and vitals-ktjvm

A Kotlin port of vitals (the Zig reference in `testlangs/zig`): the daemon,
the columnar store, the wire protocol, the TUI (btop and classic views,
fleet, process and sensors boxes, mouse, history zoom, jobs view) and the
CLI (`status`, `summary`, `jobs`, `export`, `fsck`,
`import-host-telemetry`), on macOS and Linux. Same on-disk format
(docs/FORMAT.md) and protocol; output matches Zig's byte for byte.

One Kotlin Multiplatform codebase builds two programs:

- **vitals-kt**: Kotlin/Native, a native executable (macosArm64, linuxX64, linuxArm64).
- **vitals-ktjvm**: Kotlin/JVM, a jar plus a launcher script (JDK 27).

About 91% of the code is common (`src/common`); see
[docs/COMPARISON.md](docs/COMPARISON.md) for the split and why the rest
isn't.

Standard library only: Kotlin stdlib, `platform.posix` and cinterop (a
small C header for signal handlers and struct shims) on native; `java.base`
and the FFM API (`java.lang.foreign`) on the JVM. No third-party
libraries.

## Toolchain

- Kotlin 2.5.0 (Kotlin Multiplatform Gradle plugin; the Kotlin/Native
  toolchain is downloaded by Gradle to `~/.konan`, about 1.7 GB with its
  dependencies)
- Gradle 9.8.2 through the committed wrapper (`./gradlew`; downloads
  Gradle itself on first use)
- JDK 27 to run Gradle and the compilers, and to run vitals-ktjvm. Tested
  with Homebrew `openjdk` 27.0.1 (macOS) and Temurin 27.0.1.1+4
  (`mise install java@temurin-27.0.1.1+4`, Linux).

## Build

```sh
export JAVA_HOME=/opt/homebrew/opt/openjdk     # or the Temurin 27 directory
./gradlew linkReleaseExecutableMacosArm64      # macOS: build/bin/macosArm64/releaseExecutable/vitals-kt.kexe
./gradlew linkReleaseExecutableLinuxX64        # Linux: build/bin/linuxX64/releaseExecutable/vitals-kt.kexe
./gradlew linkReleaseExecutableLinuxArm64      # Linux arm64: build/bin/linuxArm64/releaseExecutable/vitals-kt.kexe
                                               #   (Kotlin/Native has no linux-arm64 host: build on a linux-x86_64 or macOS host)
./gradlew ktjvmAot                             # build/ktjvm/vitals-ktjvm.jar + vitals-ktjvm.aot
bin/vitals-ktjvm --version                     # the JVM launcher (finds the jar itself)
```

Each host builds its own native target (the Linux target also builds on
macOS, with Gradle's cross toolchain). `ktjvmJar` builds just the jar;
`ktjvmAot` adds the AOT cache (JEP 483/515) from a training run, which
the launcher uses when present. The jar is the same on macOS and Linux;
the AOT cache is per host and JDK build.

Tests (`tests/`, kotlin.test; 172 per target):

```sh
./gradlew jvmTest macosArm64Test               # macOS
./gradlew jvmTest linuxX64Test                 # Linux
```

Sizes: vitals-kt 2.7 MB (macOS arm64), 3.4 MB (Linux x86_64), no
dependencies beyond libc (and the macOS system frameworks). vitals-ktjvm:
the jar is 2.9 MB (the Kotlin stdlib is bundled), the AOT cache 16 MB, and
it needs a JDK 27.

`gradle.properties` sets `kotlin.native.cacheKind=none` (no prebuilt
platform-library caches; release builds don't use them) and enables
cinterop commonization so `nativeMain` can call the C helpers.

## JVM flags

`bin/vitals-ktjvm` runs

```
java -XX:+UseSerialGC -Xss512k -XX:TieredStopAtLevel=1 -XX:CICompilerCount=1 \
     -XX:-UsePerfData -Xmx256m -XX:MaxMetaspaceSize=64m -XX:ReservedCodeCacheSize=16m \
     -XX:AOTCache=…/vitals-ktjvm.aot --enable-native-access=ALL-UNNAMED -jar …/vitals-ktjvm.jar
```

for the daemon and the TUI, the same flags as the Java port's launcher, so
the two compare directly. The one-shot CLI commands (`export`, `summary`,
`jobs`, `import-host-telemetry`, `fsck`, `status`, `show`, `tail`) drop
`-XX:TieredStopAtLevel=1 -XX:CICompilerCount=1` and run with the JVM's
default tiered compilation (C1+C2) for their throughput work; the GC and
heap flags and the AOT cache stay the same. The launcher picks by the
subcommand. Why, with measurements: docs/COMPARISON.md, "Runtime knobs".
`VITALS_KTJVM_OPTS` replaces the flags (and turns off the AOT cache, whose
flags must match). The launcher unsets `JAVA_TOOL_OPTIONS`,
`JDK_JAVA_OPTIONS` and `_JAVA_OPTIONS` (the JVM's "Picked up …" line would
change the output).

## Usage

The same as vitals:

```
vitals-kt [--host NAME|ADDR] [--style btop|classic] [--privacy 1|2] [--fleet] [--no-mouse]   TUI
vitals-kt daemon [--data DIR] [--socket PATH]
vitals-kt status | fsck
vitals-kt summary --since 7d [--json]
vitals-kt jobs [--since 7d] [--by label] [--json]
vitals-kt export --since 2h [--until T] [--step S] [--metrics a,b] [--wall] --csv
vitals-kt import-host-telemetry DIR [--data DIR]
```

(`vitals-ktjvm` takes the same.) Developer commands, not in the usage text:
`chunk-stats FILE`, `bench-sample [-n N] [--sleep-ms MS]`,
`bench-jobs [-n N]`, `bench-procs [-n N] [--sleep-ms MS]` (as Zig), and,
like vitals-go and vitals-c, `recode IN [OUT]`, `rebuild-rollups`,
`fuzz-chunks --from DATA [--out DIR] [-n N] [--seed S]`,
`fuzz-wal [-n N] [--seed S]`. The TUI takes `--dump WxH`, `--dump-ansi WxH`,
`--zoom N`, `--jobs`, `--scroll N` and `--keys` as Zig does.

On Linux the daemon uses `vitals-rapl` (the Zig helper, `testlangs/zig`)
for RAPL power when the energy counters are root-only: it is looked for
next to the binary (vitals-kt) or next to the jar (vitals-ktjvm), then as
`/usr/local/bin/vitals-rapl`, as Zig does.

## Files and defaults

| | vitals-kt | vitals-ktjvm |
|---|---|---|
| config | `~/.config/vitals-kt/config.toml` | `~/.config/vitals-ktjvm/config.toml` |
| data | `~/.local/state/vitals-kt` | `~/.local/state/vitals-ktjvm` |
| socket | `$XDG_RUNTIME_DIR/vitals-kt.sock`, else `sock` in the data dir | `$XDG_RUNTIME_DIR/vitals-ktjvm.sock`, else `sock` in the data dir |

(`$XDG_CONFIG_HOME` and `$XDG_STATE_HOME` are honoured.) So both run
beside the Zig vitals without touching it; `--config`, `--data`,
`--socket` or `--host` reach another implementation. The config keys are
vitals'.

## Install and service files

Not installed by this branch. To install:

```sh
install -m 755 build/bin/macosArm64/releaseExecutable/vitals-kt.kexe ~/.local/bin/vitals-kt   # or linuxX64, linuxArm64
mkdir -p ~/.local/lib && cp build/ktjvm/vitals-ktjvm.jar build/ktjvm/vitals-ktjvm.aot ~/.local/lib/
install -m 755 bin/vitals-ktjvm ~/.local/bin/vitals-ktjvm      # finds ../lib/vitals-ktjvm.jar
```

(or symlink `bin/vitals-ktjvm` into PATH: it follows the link and finds
`build/ktjvm/`.)

macOS LaunchAgent, `~/Library/LaunchAgents/com.theontho.vitals-kt.plist`
(for the JVM build replace `vitals-kt` by `vitals-ktjvm` throughout, and
add an `EnvironmentVariables` dict with `JAVA_HOME`):

```xml
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key><string>com.theontho.vitals-kt</string>
  <key>ProgramArguments</key>
  <array>
    <string>/Users/USER/.local/bin/vitals-kt</string>
    <string>daemon</string>
  </array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ProcessType</key><string>Standard</string>
  <key>StandardErrorPath</key><string>/Users/USER/Library/Logs/vitals-kt.log</string>
</dict>
</plist>
```

`launchctl bootstrap gui/$(id -u) ~/Library/LaunchAgents/com.theontho.vitals-kt.plist`

Linux systemd user unit, `~/.config/systemd/user/vitals-kt.service`
(likewise `vitals-ktjvm.service`, with `Environment=JAVA_HOME=…`):

```ini
[Unit]
Description=vitals-kt system stats daemon

[Service]
ExecStart=%h/.local/bin/vitals-kt daemon
Restart=on-failure
Nice=5
CPUWeight=20

[Install]
WantedBy=default.target
```

`systemctl --user enable --now vitals-kt`

## Layout

```
src/common/     commonMain: format, codec, store, db, protocol, daemon, reports,
                collectors (Linux /proc and /sys, macOS logic), procs, jobs, TUI
src/native/     nativeMain: Os, Net, Tty, NVML loader on platform.posix + cinterop
src/macos/      macosArm64: Darwin (libproc, sysctl, getfsstat) and MacApi (CF, IOKit,
                IOReport, SMC, IOHID) through cinterop
src/linux/      linuxX64: stubs for the macOS-only APIs
src/jvm/        jvmMain: Os, Net, Tty, Darwin, MacApi, NVML through java.nio + FFM
src/cinterop/   vsys.h (signal handlers, terminal restore, struct shims) and .def files
tests/          commonTest (run on JVM and native); tests/data: Zig-generated cases
bin/            the vitals-ktjvm launcher
```

## License

MIT, see [LICENSE](LICENSE).

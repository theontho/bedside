#!/bin/sh
# Build vitals-java with the JDK alone: javac + jar, no build tool.
#   ./build.sh          build/vitals-java (launcher) + build/vitals-java.jar
#   ./build.sh test     build, then run the unit tests (tests/)
#   ./build.sh noaot    skip the AOT cache (training run) the launcher uses
# JAVA_HOME selects the JDK (27); otherwise Homebrew's openjdk on macOS or
# mise's temurin-27 install on Linux.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
cd "$here"
if [ -z "${JAVA_HOME:-}" ]; then
    for j in /opt/homebrew/opt/openjdk/libexec/openjdk.jdk/Contents/Home \
             "$HOME/.local/share/mise/installs/java/temurin-27.0.1.1+4" \
             /usr/lib/jvm/default; do
        if [ -x "$j/bin/javac" ]; then JAVA_HOME=$j; break; fi
    done
fi
: "${JAVA_HOME:?set JAVA_HOME to a JDK 27}"
JAVAC="$JAVA_HOME/bin/javac"
JAR="$JAVA_HOME/bin/jar"
JAVA="$JAVA_HOME/bin/java"
B="$here/build"
mkdir -p "$B"
rm -rf "$B/classes"
mkdir -p "$B/classes"
"$JAVAC" --release 27 -encoding UTF-8 -Xlint:all,-serial,-this-escape,-restricted -Xmaxwarns 1000 -d "$B/classes" $(find src -name '*.java' | sort)
cat > "$B/manifest.txt" <<MF
Main-Class: vitals.Main
Enable-Native-Access: ALL-UNNAMED
MF
"$JAR" --create --file "$B/vitals-java.jar" --manifest "$B/manifest.txt" -C "$B/classes" .
# Launcher. The JVM flags are deliberate (docs/COMPARISON.md, "Runtime
# knobs"): the serial collector and a small heap keep RSS and CPU low, and
# the AOT cache (when built) shortens start-up. The long-running commands
# (the daemon and the TUI) run C1 only (TieredStopAtLevel=1), which trims JIT
# threads and memory for an idle process; the one-shot CLI commands (export,
# summary, jobs, import-host-telemetry, fsck, status, show, tail) keep the
# JVM's default tiered compilation (C1 then C2) for throughput, with the same
# GC and heap flags. The subcommand is the first argument that is not an
# option (or an option's value), as Main.splitArgs reads it.
COMMON="-XX:+UseSerialGC -Xss512k -XX:-UsePerfData -Xmx256m -XX:MaxMetaspaceSize=64m"
C1ONLY="-XX:TieredStopAtLevel=1 -XX:CICompilerCount=1 -XX:ReservedCodeCacheSize=16m"
FLAGS="$COMMON $C1ONLY"
cat > "$B/vitals-java" <<SH
#!/bin/sh
d=\$(dirname "\$(readlink -f "\$0")")
# The JVM prints "Picked up JAVA_TOOL_OPTIONS: ..." to stderr for these, which
# would change vitals' output; the heap is capped below by -Xmx anyway.
unset JAVA_TOOL_OPTIONS JDK_JAVA_OPTIONS _JAVA_OPTIONS
cmd=
skip=
for a in "\$@"; do
    if [ -n "\$skip" ]; then skip=; continue; fi
    case \$a in
        --by|--config|--data|--dump|--dump-ansi|--host|--interval|--keys|--metrics|--since|--sleep-ms|--socket|--step|--style|--privacy|--scroll|--until|--zoom|-n) skip=1 ;;
        -?*) ;;
        *) cmd=\$a; break ;;
    esac
done
case \$cmd in
    export|summary|jobs|import-host-telemetry|fsck|status|show|tail) jit="" ;;
    *) jit="$C1ONLY" ;;
esac
aot=""
[ -z "\${VITALS_JAVA_OPTS+x}" ] && [ -f "\$d/vitals-java.aot" ] && aot="-XX:AOTCache=\$d/vitals-java.aot -Xlog:aot=off -Xlog:cds=off"
exec "${JAVA_HOME}/bin/java" \${VITALS_JAVA_OPTS-$COMMON \$jit} \$aot --enable-native-access=ALL-UNNAMED -Dsun.stdout.encoding=ISO-8859-1 -jar "\$d/vitals-java.jar" "\$@"
SH
chmod +x "$B/vitals-java"
# AOT cache (JDK 25+, JEP 483/515): classes loaded and linked, plus method
# profiles, from a training run with the launcher's flags. A TUI dump with no
# daemon (local sampling, every box) and the help text. Trained with the C1
# flags; the cache also maps with the CLI commands' tiered flags (the JIT
# flags are not part of its validation: -Xlog:aot shows it opened and mapped).
rm -f "$B/vitals-java.aot" "$B/vitals-java.jsa"
if [ "${1:-}" != "noaot" ]; then
    t=$(mktemp -d "${TMPDIR:-/tmp}/vitals-java-aot.XXXXXX")
    # shellcheck disable=SC2086
    "$JAVA" $FLAGS -XX:AOTCacheOutput="$B/vitals-java.aot" -Xlog:aot=off -Xlog:cds=off --enable-native-access=ALL-UNNAMED \
        -Dsun.stdout.encoding=ISO-8859-1 -jar "$B/vitals-java.jar" --dump 120x40 --data "$t/d" --socket "$t/s" >/dev/null 2>&1 || true
    rm -rf "${t:?}"
fi
if [ "${1:-}" = "test" ]; then
    rm -rf "$B/test-classes"
    mkdir -p "$B/test-classes"
    "$JAVAC" --release 27 -encoding UTF-8 -cp "$B/classes" -d "$B/test-classes" $(find tests -name '*.java' | sort)
    shift
    exec "$JAVA" --enable-native-access=ALL-UNNAMED -ea -cp "$B/classes:$B/test-classes" vitals.TestMain "$@"
fi

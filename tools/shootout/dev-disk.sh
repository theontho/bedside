#!/bin/sh
# Disk used by each port's development loop: debug build + test build, fresh
# copy, every cache pointed at an empty dir. usage: dev-disk.sh SRC OUT.csv [PORT...]
set -u
src=$1; out=$2; shift 2
ports=${*:-"zig rs c cpp odin go nim swift objc ts py java cs kt ktjvm lisp"}
J=4
os=$(uname -s)
[ -f "$out" ] || echo "port,total_kb,in_tree_kb,cache_kb,status,what" > "$out"
# JVM, Gradle and Kotlin/Native settings: as in build-times.sh (only
# downloads reused; Gradle user home, project cache and outputs fresh).
if [ -z "${JAVA_HOME:-}" ]; then
  for j in /opt/homebrew/opt/openjdk/libexec/openjdk.jdk/Contents/Home \
           "$HOME/.local/share/mise/installs/java/temurin-27.0.1.1+4"; do
    if [ -x "$j/bin/javac" ]; then JAVA_HOME=$j; break; fi
  done
fi
export JAVA_HOME
GRADLE_RO=${GRADLE_RO:-$HOME/.gradle/caches}; GRADLE_DISTS=${GRADLE_DISTS:-$HOME/.gradle/wrapper/dists}
export GRADLE_RO GRADLE_DISTS
GRADLE_ENV="mkdir -p \$C/gradle/wrapper && ln -sfn \$GRADLE_DISTS \$C/gradle/wrapper/dists && GRADLE_USER_HOME=\$C/gradle GRADLE_RO_DEP_CACHE=\$GRADLE_RO"
GRADLE_FLAGS="--no-daemon --offline --no-build-cache --no-configuration-cache --max-workers=$J -Pkotlin.compiler.execution.strategy=in-process"
if [ "$os" = Linux ]; then KN=LinuxX64; LP=; else KN=MacosArm64; LP="LIBRARY_PATH=/opt/homebrew/lib "; fi
dev_cmd() {
  case $1 in
  zig)   echo "cd testlangs/zig && export ZIG_LOCAL_CACHE_DIR=\$C/zl ZIG_GLOBAL_CACHE_DIR=\$C/zg; zig build -j$J && zig build test -j$J" ;;
  rs)    echo "cd testlangs/rust && export CARGO_TARGET_DIR=\$C/target CARGO_BUILD_BUILD_DIR=\$C/build; cargo build --offline -j $J && cargo test --no-run --offline -j $J" ;;
  c)     echo "cd testlangs/c && make -j$J all build/unit-tests build/vitals-c-asan" ;;
  cpp)   echo "cd testlangs/cpp && make -j$J debug build/unit-tests" ;;
  odin)  echo "cd testlangs/odin && ./build.sh debug && ./build.sh test" ;;
  go)    echo "cd testlangs/go && export GOCACHE=\$C/go; go build -p $J -o build/vitals-go ./cmd/vitals-go && go test -p $J -count=1 -run '^\$' ./..." ;;
  nim)   echo "cd testlangs/nim && export NIMCACHE=\$C/nim JOBS=$J; ./build.sh debug && ./build.sh test" ;;
  swift) echo "cd testlangs/swift && swift build -j $J --scratch-path \$C/swift && swift build -j $J --build-tests --scratch-path \$C/swift" ;;
  objc)  echo "cd testlangs/objc && make -j$J debug build/unit-tests" ;;
  ts)    echo "cd testlangs/ts && export BUN_INSTALL_CACHE_DIR=\$C/bun; bun install && ./build.sh local && bunx tsc --noEmit -p ." ;;
  py)    echo "cd testlangs/python && python3 -m compileall -q -j $J vitals_py tests" ;;
  # Java: build.sh (jar + AOT cache) and the test classes compiled as
  # "build.sh test" compiles them, without running the tests.
  java)  echo "cd testlangs/java && ./build.sh && mkdir -p build/test-classes && \$JAVA_HOME/bin/javac --release 27 -encoding UTF-8 -cp build/classes -d build/test-classes \$(find tests -name '*.java' | sort)" ;;
  cs)    echo "cd testlangs/csharp && export DOTNET_CLI_TELEMETRY_OPTOUT=1 DOTNET_NOLOGO=1; ${LP}dotnet build src/vitals-cs.csproj -c Debug --disable-build-servers -m:$J && ${LP}dotnet build tests/vitals-cs-tests.csproj -c Debug --disable-build-servers -m:$J" ;;
  # Kotlin/Native: debug executable + the linked test executable (not run).
  kt)    echo "cd testlangs/kotlin && $GRADLE_ENV ./gradlew $GRADLE_FLAGS linkDebugExecutable$KN linkDebugTest$KN" ;;
  # Kotlin/JVM: the jar + compiled test classes (not run).
  ktjvm) echo "cd testlangs/kotlin && $GRADLE_ENV ./gradlew $GRADLE_FLAGS ktjvmJar jvmTestClasses" ;;
  # Lisp has no separate debug build: build.sh, then build.sh test, which
  # compiles the tests and runs them (build.lisp has no compile-only step).
  lisp)  echo "cd testlangs/lisp && export BUILD_DIR=\$C/lisp XDG_CACHE_HOME=\$C/xdg; ./build.sh && ./build.sh test" ;;
  esac
}
for p in $ports; do
  cmd=$(dev_cmd "$p")
  work=$(mktemp -d "${TMPDIR:-/tmp}/devdisk-$p.XXXXXX")
  mkdir -p "$work/src" "$work/cache"
  (cd "$src" && tar cf - --exclude .git --exclude .zig-cache --exclude zig-out --exclude .claude \
     --exclude target --exclude .build --exclude build --exclude dist \
     --exclude __pycache__ --exclude node_modules --exclude obj --exclude .gradle \
     --exclude .kotlin .) | (cd "$work/src" && tar xf -)
  rm -rf "${work:?}/src/testlangs/csharp/src/bin" "${work:?}/src/testlangs/csharp/tests/bin"
  base=$(du -sk "$work/src" | cut -f1)
  (cd "$work/src" && C="$work/cache" && export C && timeout 1500 sh -c "$cmd") > "$work/log" 2>&1
  st=$?
  after=$(du -sk "$work/src" | cut -f1); cache=$(du -sk "$work/cache" | cut -f1)
  parts=$(cd "$work/cache" && for d in * gradle/caches/*; do [ -e "$d" ] && printf ' %s=%s' "$d" "$(du -sk "$d" | cut -f1)"; done)
  echo "$p,$((after-base+cache)),$((after-base)),$cache,$st,debug+tests${parts:+ (cache:}$parts${parts:+)}" >> "$out"
  [ -n "${SHOOTOUT_LOGDIR:-}" ] && cp "$work/log" "$SHOOTOUT_LOGDIR/dev-$p-$(date +%H%M%S).log"
  echo "$p dev disk $(( (after-base+cache)/1024 )) MB (tree $(( (after-base)/1024 )), caches $((cache/1024))) exit $st"
  [ $st -eq 0 ] || tail -4 "$work/log"
  rm -rf "${work:?}"
done

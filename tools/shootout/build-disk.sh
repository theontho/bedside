#!/bin/sh
# Disk used by a clean release build of every port, with empty caches.
#
#   tools/shootout/build-disk.sh SRC OUT.csv [PORT ...]
#
# Copies SRC to a fresh directory per port, points every compiler cache at an
# empty directory, runs the same release build as build-times.sh, and records
# the disk the build wrote (in the copy plus the caches) as a disk_kb row.
# Run it under `agent-coord run --cores 4 --mem 4G`. See dev-disk.sh for the
# debug + test build.
set -u
src=$1; out=$2; shift 2
ports=${*:-"zig rs c cpp odin go nim swift objc ts py java cs kt ktjvm lisp"}
host=${SHOOTOUT_HOST:-$(uname -n | cut -d. -f1)}
os=$(uname -s)
J=4
[ -f "$out" ] || echo "host,port,kind,seconds,status,command" > "$out"
# JVM, Gradle and Kotlin/Native settings for the java, kt and ktjvm ports.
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
if [ "$os" = Linux ]; then KN=LinuxX64; else KN=MacosArm64; fi

now() { python3 -c 'import time; print(f"{time.monotonic():.3f}")'; }

build_cmd() { # the release build of port $1, run inside the copy
  case $1 in
  zig)   echo "cd testlangs/zig && ZIG_LOCAL_CACHE_DIR=\$C/zig-local ZIG_GLOBAL_CACHE_DIR=\$C/zig-global zig build -Drelease -j$J" ;;
  # Zig with a warm global cache (std, compiler_rt and the build runner
  # already compiled, as other toolchains ship their std prebuilt) and an
  # empty project cache: run "zig" first in the same invocation to warm it.
  zig-warm) echo "cd testlangs/zig && ZIG_LOCAL_CACHE_DIR=\$C/zig-local ZIG_GLOBAL_CACHE_DIR=\$WARM/zig-global zig build -Drelease -j$J" ;;
  rs)    echo "cd testlangs/rust && CARGO_TARGET_DIR=\$C/target CARGO_BUILD_BUILD_DIR=\$C/build cargo build --release --offline -j $J" ;;
  c)     echo "cd testlangs/c && make -j$J" ;;
  cpp)   echo "cd testlangs/cpp && make -j$J" ;;
  odin)  echo "cd testlangs/odin && ./build.sh release" ;;
  go)    echo "cd testlangs/go && GOCACHE=\$C/go go build -p $J -trimpath -ldflags=-s -o build/vitals-go ./cmd/vitals-go" ;;
  nim)   echo "cd testlangs/nim && NIMCACHE=\$C/nim JOBS=$J ./build.sh release" ;;
  swift) if [ "$os" = Linux ]; then
           echo "cd testlangs/swift && swift build -c release -j $J --static-swift-stdlib --scratch-path \$C/swift"
         else
           echo "cd testlangs/swift && swift build -c release -j $J --scratch-path \$C/swift"
         fi ;;
  objc)  echo "cd testlangs/objc && make -j$J" ;;
  ts)    if [ "$os" = Linux ]; then
           echo "cd testlangs/ts && BUN_INSTALL_CACHE_DIR=\$C/bun ./build.sh linux"
         else
           echo "cd testlangs/ts && BUN_INSTALL_CACHE_DIR=\$C/bun ./build.sh local"
         fi ;;
  py)    echo "cd testlangs/python && python3 -m compileall -q -j $J vitals_py" ;;
  # Java: javac + jar + the AOT-cache training run, as build.sh does by
  # default (the release build its README installs). No compiler cache.
  java)  echo "cd testlangs/java && ./build.sh" ;;
  # C#: NativeAOT publish, fresh obj/ and bin/ in the copy, build servers
  # (MSBuild nodes, the Roslyn server) off. NuGet packages already in the
  # global packages folder (the ILCompiler package) are reused: fetching.
  cs)    if [ "$os" = Linux ]; then
           echo "cd testlangs/csharp && DOTNET_CLI_TELEMETRY_OPTOUT=1 DOTNET_NOLOGO=1 dotnet publish src/vitals-cs.csproj -c Release -p:Aot=true -o build --disable-build-servers -m:$J"
         else
           echo "cd testlangs/csharp && DOTNET_CLI_TELEMETRY_OPTOUT=1 DOTNET_NOLOGO=1 LIBRARY_PATH=/opt/homebrew/lib dotnet publish src/vitals-cs.csproj -c Release -p:Aot=true -o build --disable-build-servers -m:$J"
         fi ;;
  # Kotlin: a fresh Gradle user home in $C and project cache (.gradle) in the
  # fresh copy (--project-cache-dir elsewhere makes Gradle drop the outputs
  # and rebuild everything on a no-op run), no daemon,
  # no build or configuration cache, the Kotlin compiler in-process. Reused
  # (downloads only): the Gradle distribution (wrapper/dists, linked in), the
  # Maven/Gradle dependency jars (GRADLE_RO_DEP_CACHE, read-only) and the
  # Kotlin/Native distribution and its dependencies (~/.konan; with
  # kotlin.native.cacheKind=none its precompiled platform caches are unused).
  kt)    echo "cd testlangs/kotlin && $GRADLE_ENV ./gradlew $GRADLE_FLAGS linkReleaseExecutable$KN" ;;
  ktjvm) echo "cd testlangs/kotlin && $GRADLE_ENV ./gradlew $GRADLE_FLAGS ktjvmAot" ;;
  # Common Lisp: build.sh with its fasls (and the binary) under $C; any ASDF
  # output cache under $C too. SBCL's contribs ship compiled.
  lisp)  echo "cd testlangs/lisp && BUILD_DIR=\$C/lisp XDG_CACHE_HOME=\$C/xdg ./build.sh" ;;
  esac
}

WARM=$(mktemp -d "${TMPDIR:-/tmp}/shootout-zigwarm.XXXXXX"); export WARM
for p in $ports; do
  cmd=$(build_cmd "$p")
  [ -n "$cmd" ] || continue
  work=$(mktemp -d "${TMPDIR:-/tmp}/shootout-build-$p.XXXXXX")
  mkdir -p "$work/src" "$work/cache"
  (cd "$src" && tar cf - --exclude .git --exclude .zig-cache --exclude zig-out \
     --exclude target --exclude .build --exclude build --exclude dist \
     --exclude __pycache__ --exclude node_modules --exclude obj --exclude .gradle \
     --exclude .kotlin .) | (cd "$work/src" && tar xf -)
  rm -rf "${work:?}/src/testlangs/csharp/src/bin" "${work:?}/src/testlangs/csharp/tests/bin"
  if [ "$p" = zig-warm ] && [ ! -d "$WARM/zig-global" ]; then
    # warm the global cache once, untimed, in a throwaway copy of the tree
    cp -R "$work/src" "$work/warmsrc"
    (cd "$work/warmsrc/testlangs/zig" && ZIG_LOCAL_CACHE_DIR="$work/warmlocal" \
       ZIG_GLOBAL_CACHE_DIR="$WARM/zig-global" zig build -Drelease -j$J) > "$work/warm.log" 2>&1
    rm -rf "${work:?}/warmsrc" "${work:?}/warmlocal"
  fi
  base=$(du -sk "$work/src" | cut -f1)
  for kind in clean; do
    t0=$(now)
    (cd "$work/src" && C="$work/cache" && export C && timeout 1200 sh -c "$cmd") \
      > "$work/$kind.log" 2>&1
    st=$?
    t1=$(now)
    secs=$(python3 -c "print(f'{$t1-$t0:.2f}')")
    echo "$host,$p,$kind,$secs,$st,cmd" >> "$out"
    echo "$host $p $kind ${secs}s exit $st"
    [ $st -eq 0 ] || tail -5 "$work/$kind.log"
  done
  after=$(du -sk "$work/src" | cut -f1); cache=$(du -sk "$work/cache" | cut -f1)
  parts=$(cd "$work/cache" && for d in * gradle/caches/*; do [ -e "$d" ] && printf ' %s=%s' "$d" "$(du -sk "$d" | cut -f1)"; done)
  echo "$host,$p,disk_kb,$((after-base+cache)),$st,in_tree=$((after-base)) cache=$cache${parts:+ (}${parts# }${parts:+)}" >> "$out"
  echo "$host $p build disk $(( (after-base+cache)/1024 )) MB (tree $(( (after-base)/1024 )), caches $((cache/1024)))"
  if [ -n "${SHOOTOUT_LOGDIR:-}" ]; then
    for l in "$work"/*.log; do cp "$l" "$SHOOTOUT_LOGDIR/$host-$p-$(basename "$l" .log)-$(date +%H%M%S).log"; done
  fi
  rm -rf "${work:?}"
done
rm -rf "${WARM:?}"

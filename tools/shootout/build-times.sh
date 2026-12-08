#!/bin/sh
# Clean and no-op release build time of every port, with empty caches.
#
#   tools/shootout/build-times.sh SRC OUT.csv [PORT ...]
#
# SRC is a copy of the repository (only read). For each port it copies SRC to
# a fresh directory under $TMPDIR, points every compiler cache at a fresh
# directory inside it (so nothing is reused from earlier builds, and the real
# caches are neither read nor touched), times the release build ("clean"),
# then runs the same command again at once ("noop"). Every build uses 4 jobs;
# run it under `agent-coord run --cores 4 --mem 4G`. Each step has a 20 min
# deadline. Downloaded crates (cargo's registry) are reused: fetching is not
# building. CARGO_BUILD_BUILD_DIR overrides a shared build-dir in
# ~/.cargo/config.toml, which would otherwise keep Rust's intermediates. Appends: host,port,kind,seconds,status,command
set -u
src=$1; out=$2; shift 2
ports=${*:-"zig rs c cpp odin go nim swift objc ts py"}
host=${SHOOTOUT_HOST:-$(uname -n | cut -d. -f1)}
os=$(uname -s)
J=4
[ -f "$out" ] || echo "host,port,kind,seconds,status,command" > "$out"

now() { python3 -c 'import time; print(f"{time.monotonic():.3f}")'; }

build_cmd() { # the release build of port $1, run inside the copy
  case $1 in
  zig)   echo "cd testlangs/zig && ZIG_LOCAL_CACHE_DIR=\$C/zig-local ZIG_GLOBAL_CACHE_DIR=\$C/zig-global zig build -Drelease -j$J" ;;
  # Zig with a warm global cache (std, compiler_rt and the build runner
  # already compiled, as other toolchains ship their std prebuilt) and an
  # empty project cache: run "zig" first in the same invocation to warm it.
  zig-warm) echo "cd testlangs/zig && ZIG_LOCAL_CACHE_DIR=\$C/zig-local ZIG_GLOBAL_CACHE_DIR=\$WARM/zig-global zig build -Drelease -j$J" ;;
  rs)    echo "CARGO_TARGET_DIR=\$C/target CARGO_BUILD_BUILD_DIR=\$C/build cargo build --release --offline -j $J" ;;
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
     --exclude __pycache__ --exclude node_modules .) | (cd "$work/src" && tar xf -)
  for kind in clean noop; do
    t0=$(now)
    (cd "$work/src" && C="$work/cache" && export C && timeout 1200 sh -c "$cmd") \
      > "$work/$kind.log" 2>&1
    st=$?
    t1=$(now)
    secs=$(python3 -c "print(f'{$t1-$t0:.2f}')")
    echo "$host,$p,$kind,$secs,$st,\"$cmd\"" >> "$out"
    echo "$host $p $kind ${secs}s exit $st"
    [ $st -eq 0 ] || tail -5 "$work/$kind.log"
  done
  rm -rf "${work:?}"
done
rm -rf "${WARM:?}"

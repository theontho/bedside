#!/bin/sh
# Disk used by each port's development loop: debug build + test build, fresh
# copy, every cache pointed at an empty dir. usage: dev-disk.sh SRC OUT.csv [PORT...]
set -u
src=$1; out=$2; shift 2
ports=${*:-"zig rs c cpp odin go nim swift objc ts py"}
J=4
[ -f "$out" ] || echo "port,total_kb,in_tree_kb,cache_kb,status,what" > "$out"
dev_cmd() {
  case $1 in
  zig)   echo "cd testlangs/zig && export ZIG_LOCAL_CACHE_DIR=\$C/zl ZIG_GLOBAL_CACHE_DIR=\$C/zg; zig build -j$J && zig build test -j$J" ;;
  rs)    echo "export CARGO_TARGET_DIR=\$C/target CARGO_BUILD_BUILD_DIR=\$C/build; cargo build --offline -j $J && cargo test --no-run --offline -j $J" ;;
  c)     echo "cd testlangs/c && make -j$J all build/unit-tests build/vitals-c-asan" ;;
  cpp)   echo "cd testlangs/cpp && make -j$J debug build/unit-tests" ;;
  odin)  echo "cd testlangs/odin && ./build.sh debug && ./build.sh test" ;;
  go)    echo "cd testlangs/go && export GOCACHE=\$C/go; go build -p $J -o build/vitals-go ./cmd/vitals-go && go test -p $J -count=1 -run '^\$' ./..." ;;
  nim)   echo "cd testlangs/nim && export NIMCACHE=\$C/nim JOBS=$J; ./build.sh debug && ./build.sh test" ;;
  swift) echo "cd testlangs/swift && swift build -j $J --scratch-path \$C/swift && swift build -j $J --build-tests --scratch-path \$C/swift" ;;
  objc)  echo "cd testlangs/objc && make -j$J debug build/unit-tests" ;;
  ts)    echo "cd testlangs/ts && export BUN_INSTALL_CACHE_DIR=\$C/bun; bun install && ./build.sh local && bunx tsc --noEmit -p ." ;;
  py)    echo "cd testlangs/python && python3 -m compileall -q -j $J vitals_py tests" ;;
  esac
}
for p in $ports; do
  cmd=$(dev_cmd "$p")
  work=$(mktemp -d "${TMPDIR:-/tmp}/devdisk-$p.XXXXXX")
  mkdir -p "$work/src" "$work/cache"
  (cd "$src" && tar cf - --exclude .git --exclude .zig-cache --exclude zig-out --exclude .claude \
     --exclude target --exclude .build --exclude build --exclude dist \
     --exclude __pycache__ --exclude node_modules .) | (cd "$work/src" && tar xf -)
  base=$(du -sk "$work/src" | cut -f1)
  (cd "$work/src" && C="$work/cache" && export C && timeout 1500 sh -c "$cmd") > "$work/log" 2>&1
  st=$?
  after=$(du -sk "$work/src" | cut -f1); cache=$(du -sk "$work/cache" | cut -f1)
  echo "$p,$((after-base+cache)),$((after-base)),$cache,$st,debug+tests" >> "$out"
  echo "$p dev disk $(( (after-base+cache)/1024 )) MB (tree $(( (after-base)/1024 )), caches $((cache/1024))) exit $st"
  [ $st -eq 0 ] || tail -4 "$work/log"
  rm -rf "${work:?}"
done

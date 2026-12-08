#!/bin/sh
# Split Zig's and Go's build disk into the shared per-machine standard-library
# cache and this project's own output, for release and development builds.
set -u
src=$1; J=4
pk() { du -sk "$1" 2>/dev/null | cut -f1; }
copy() { w=$(mktemp -d "${TMPDIR:-/tmp}/split.XXXXXX"); mkdir -p "$w/src" "$w/c"
  (cd "$src" && tar cf - --exclude .git --exclude .zig-cache --exclude zig-out --exclude .claude --exclude target --exclude build .) | (cd "$w/src" && tar xf -); echo "$w"; }
for kind in release dev; do
  w=$(copy); b=$(pk "$w/src")
  if [ $kind = release ]; then (cd "$w/src/testlangs/zig" && ZIG_LOCAL_CACHE_DIR=$w/c/zl ZIG_GLOBAL_CACHE_DIR=$w/c/zg zig build -Drelease -j$J) >/dev/null 2>&1
  else (cd "$w/src/testlangs/zig" && ZIG_LOCAL_CACHE_DIR=$w/c/zl ZIG_GLOBAL_CACHE_DIR=$w/c/zg zig build -j$J && ZIG_LOCAL_CACHE_DIR=$w/c/zl ZIG_GLOBAL_CACHE_DIR=$w/c/zg zig build test -j$J) >/dev/null 2>&1; fi
  echo "zig,$kind,shared_std_kb,$(pk "$w/c/zg"),project_kb,$(( $(pk "$w/src") - b + $(pk "$w/c/zl") )),exit,$?"
  rm -rf "${w:?}"
done
PK="bufio bytes cmp compress/flate compress/gzip context crypto crypto/cipher crypto/sha256 crypto/subtle encoding encoding/base32 encoding/base64 encoding/binary encoding/hex encoding/json errors flag fmt go/ast go/build/constraint go/parser go/scanner go/token hash hash/crc32 hash/crc64 io io/fs iter math math/bits math/rand math/rand/v2 net net/netip os os/exec os/signal os/user path path/filepath reflect regexp regexp/syntax runtime runtime/cgo runtime/debug runtime/pprof runtime/trace slices sort strconv strings sync sync/atomic syscall testing text/tabwriter time unicode unicode/utf16 unicode/utf8 unique unsafe weak"
for kind in release dev; do
  w=$(copy); export GOCACHE=$w/c/go
  if [ $kind = release ]; then (cd "$w/src/testlangs/go" && go build -p $J -trimpath $PK) >/dev/null 2>&1; else (cd "$w/src/testlangs/go" && go build -p $J $PK) >/dev/null 2>&1; fi
  std=$(pk "$GOCACHE"); b=$(pk "$w/src")
  if [ $kind = release ]; then (cd "$w/src/testlangs/go" && go build -p $J -trimpath -ldflags=-s -o build/vitals-go ./cmd/vitals-go) >/dev/null 2>&1
  else (cd "$w/src/testlangs/go" && go build -p $J -o build/vitals-go ./cmd/vitals-go && go test -p $J -count=1 -run '^$' ./...) >/dev/null 2>&1; fi
  st=$?
  echo "go,$kind,shared_std_kb,$std,project_kb,$(( $(pk "$GOCACHE") - std + $(pk "$w/src") - b )),exit,$st"
  rm -rf "${w:?}"
done

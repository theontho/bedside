#!/bin/sh
# vitals-nim build: Nim 2.x, stdlib only.
#   ./build.sh            release build/vitals-nim (-d:release -d:lto: optimized
#                         with link-time optimization; bounds
#                         and overflow checks stay ON)
#   ./build.sh debug      build/vitals-nim-debug (debug, stack traces)
#   ./build.sh test       unit tests (debug, checks on)
#   ./build.sh danger     build/vitals-nim-danger (-d:danger: checks OFF, benchmarks only)
#   MM=arc ./build.sh     choose the memory manager (default orc)
set -e
cd "$(dirname "$0")"
MM=${MM:-orc}
J=${JOBS:-4}   # C compiler jobs (--parallelBuild)
CACHE=${NIMCACHE:-build/cache}
mkdir -p build
case "${1:-release}" in
  release) nim c --hints:off --parallelBuild:$J --mm:$MM -d:release -d:lto --nimcache:$CACHE/release -o:build/vitals-nim src/vitals.nim
           strip build/vitals-nim 2>/dev/null || true ;;
  debug)   nim c --hints:off --parallelBuild:$J --mm:$MM --debugger:native --nimcache:$CACHE/debug -o:build/vitals-nim-debug src/vitals.nim ;;
  danger)  nim c --hints:off --parallelBuild:$J --mm:$MM -d:danger --nimcache:$CACHE/danger -o:build/vitals-nim-danger src/vitals.nim ;;
  test)    for t in tests/test_*.nim; do
             n=$(basename "$t" .nim)
             nim c --hints:off --parallelBuild:$J --mm:$MM --nimcache:$CACHE/$n -o:build/$n -r "$t"
           done ;;
  *) echo "usage: $0 [release|debug|test|danger]" >&2; exit 2 ;;
esac

#!/bin/sh
# vitals-lisp build: SBCL 2.6, its contribs only (sb-posix, sb-bsd-sockets).
#   ./build.sh            build/vitals-lisp: standalone executable (save-lisp-and-die)
#   ./build.sh test [F]   compile everything, run the unit tests (names containing F)
#   ./build.sh check      compile and load everything, report problems, no binary
#   ./build.sh compressed build/vitals-lisp-z: the same with a zstd-compressed core
# Environment: SBCL (default sbcl), BUILD_DIR (default build/; give each
# parallel worker its own), ONLY="package base ..." to load some modules
# only (undefined functions are then not errors), DYN (dynamic space, MB).
set -e
cd "$(dirname "$0")"
SBCL=${SBCL:-sbcl}
OUT=${BUILD_DIR:-build}
DYN=${DYN:-1024}
mkdir -p "$OUT"
if [ -n "$ONLY" ]; then
  only="(list $(for m in $ONLY; do printf '"%s" ' "$m"; done))"; strict=nil
else
  only=nil; strict=t
fi
run() {
  "$SBCL" --dynamic-space-size "$DYN" --noinform --non-interactive --no-sysinit --no-userinit \
    --load build.lisp --eval "$1"
}
case "${1:-release}" in
  release)
    run "(if (vitals-build:build :only $only :strict $strict) (vitals-build:save \"$OUT/vitals-lisp\") (sb-ext:exit :code 1))" ;;
  compressed)
    run "(if (vitals-build:build :only $only :strict $strict) (vitals-build:save \"$OUT/vitals-lisp-z\" :compress t) (sb-ext:exit :code 1))" ;;
  check)
    run "(sb-ext:exit :code (if (vitals-build:build :only $only :strict $strict) 0 1))" ;;
  test)
    run "(progn (unless (vitals-build:build :only $only :strict $strict) (format t \"~&build problems (see above)~%\") (sb-ext:exit :code 1)) (sb-ext:exit :code (if (vitals-build:run-tests ${2:+\"$2\"}) 0 1)))" ;;
  *) echo "usage: $0 [release|test [FILTER]|check|compressed]" >&2; exit 2 ;;
esac

#!/bin/sh
# Build vitals-odin. Usage: ./build.sh [release|debug|test]
# Release keeps Odin's bounds checks (-o:speed does not remove them).
set -eu
cd "$(dirname "$0")"
mkdir -p build
case "${1:-release}" in
release) odin build src -out:build/vitals-odin -o:speed ;;
debug) odin build src -out:build/vitals-odin -debug ;;
test) odin test src -out:build/tests ;;
*) echo "usage: $0 [release|debug|test]" >&2; exit 2 ;;
esac

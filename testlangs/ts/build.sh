#!/bin/sh
# Build vitals-ts.
#   ./build.sh            bundle for this machine (dist/)
#   ./build.sh linux      single self-contained Linux x86-64 executable
# macOS: `bun build --compile` output is killed by this macOS release's code
# signature checks, so the Mac install is the minified bundle run by bun.
set -eu
cd "$(dirname "$0")"
BUN=${BUN:-bun}
mkdir -p dist
case "${1:-local}" in
  linux)
    "$BUN" build --compile --minify --target=bun-linux-x64 src/main.ts --outfile dist/vitals-ts-linux-x64
    ;;
  linux-arm64)
    "$BUN" build --compile --minify --target=bun-linux-arm64 src/main.ts --outfile dist/vitals-ts-linux-arm64
    ;;
  windows)
    "$BUN" build --compile --minify --target=bun-windows-x64 src/main.ts --outfile dist/vitals-ts.exe
    ;;
  local)
    "$BUN" build --minify --target=bun src/main.ts --outfile dist/vitals-ts.js
    ;;
  *) echo "usage: $0 [local|linux|linux-arm64|windows]" >&2; exit 2 ;;
esac

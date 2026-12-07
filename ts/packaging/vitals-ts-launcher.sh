#!/bin/sh
# vitals-ts launcher, installed as ~/.local/bin/vitals-ts. Runs the
# self-contained executable (Linux) or the bundle with the pinned bun runtime
# (macOS, where compiled bun executables are killed by code signing).
# One JSC GC marker thread instead of one per core cuts idle CPU about 3x
# (daemon 1.3% -> 0.4%, TUI 1.9% -> 0.7% on gpu-box); JSC reads it only from
# the environment at startup, so it cannot be set from inside the program.
BUN_JSC_numberOfGCMarkers=${BUN_JSC_numberOfGCMarkers:-1}
export BUN_JSC_numberOfGCMarkers
d="$HOME/.local/opt/vitals-ts"
if [ -x "$d/vitals-ts" ]; then exec "$d/vitals-ts" "$@"; fi
exec "$d/bun" "$d/vitals-ts.js" "$@"

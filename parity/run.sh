#!/bin/sh
# vitals parity harness. Usage: parity/run.sh [options] [BIN ...]
#   BIN ...      binaries to compare; the first is the reference
#                (default: vitals vitals-zig vitals-c vitals-odin vitals-nim vitals-swift,
#                each port from PATH or else its build dir under testlangs/;
#                PARITY_REF=NAME replaces the reference, e.g. vitals-rs on a host
#                not yet migrated, which parity.py also picks by itself when
#                vitals on PATH is the legacy Python script)
#   --only G,..  groups: cli,flags,dump,dump-hist,daemon,hostile-daemon,hostile-client,hostile-auth,stall,nodaemon,keys
#   --quick      fewer sizes/seeds;  -j N  parallel processes (default 4);  --out DIR  results
#   --data DIR   data dir copied read-only for the CLI checks (~/.local/state/vitals)
# Scratch files go under $TMPDIR; nothing outside it is written.
here=$(cd "$(dirname "$0")" && pwd)
exec python3 -I "$here/parity.py" "$@"

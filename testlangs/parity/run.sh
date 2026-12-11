#!/bin/sh
# vitals parity harness for the comparison implementations. Usage:
#   testlangs/parity/run.sh [options] [BIN ...]
#   BIN ...      binaries to compare; the first is the reference
#                (default: vitals-zig vitals-rs vitals-c vitals-odin vitals-nim vitals-swift,
#                each from PATH or else its build dir under testlangs/;
#                PARITY_REF=NAME replaces the reference)
#   --only G,..  groups: cli,flags,dump,dump-hist,daemon,hostile-daemon,hostile-client,hostile-auth,stall,nodaemon,keys
#   --quick      fewer sizes/seeds;  -j N  parallel processes (default 4);  --out DIR  results
#   --data DIR   data dir copied read-only for the CLI checks
# Scratch files go under $TMPDIR; nothing outside it is written.
here=$(cd "$(dirname "$0")" && pwd)
exec python3 -I "$here/parity.py" "$@"

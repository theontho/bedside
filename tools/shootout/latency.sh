#!/bin/sh
# Latency of every port against its own installed daemon, one port at a time.
#
#   tools/shootout/latency.sh OUTDIR TAG ARCHIVE_DIR [N]
#
# Per port, N runs (default 5) of:
#   first-frame   exec to the first complete 160x48 TUI frame in a pty
#                 (first-frame.py; needs pyte in $PYTHON, default python3)
#   dump          vitals-X --dump 160x48
#   export-1d/7d  vitals-X export --since 1d|7d --csv   (raw rows, all series)
#   summary-1d/7d vitals-X summary --since 1d|7d
#   import        vitals-X import-host-telemetry ARCHIVE_DIR into a scratch
#                 data dir, a new one for every run (never a real one)
# Writes OUTDIR/TAG-latency.jsonl. Every command has a deadline.
set -u
out=$1; tag=$2; arch=$3; n=${4:-5}
here=$(cd "$(dirname "$0")" && pwd)
PY=${PYTHON:-python3}
impls=${IMPLS:-"zig rs c cpp odin go nim swift objc py ts"}
mkdir -p "$out"
res="$out/$tag-latency.jsonl"
scratch=$(mktemp -d "${TMPDIR:-/tmp}/shootout-import.XXXXXX")
for i in $impls; do
  case $i in  # rs is vitals itself; VITALS_RS_BIN=vitals-rs before the rename
    rs) b="$HOME/.local/bin/${VITALS_RS_BIN:-vitals}" ;;
    *) b="$HOME/.local/bin/vitals-$i" ;;
  esac
  for r in $(seq 1 "$n"); do
    timeout 30 "$PY" "$here/first-frame.py" --size 160x48 --timeout 10 -- "$b" |
      python3 -c "import json,sys; d=json.loads(sys.stdin.read()); d.update(impl='$i', test='first-frame', run=$r); print(json.dumps(d))" >> "$res"
  done
  t() { # t TEST CMD...
    test=$1; shift
    python3 "$here/timecmd.py" -n "$n" --timeout 300 --label "$i $test" -- "$@" |
      python3 -c "import json,sys
for l in sys.stdin:
    d=json.loads(l); d.update(impl='$i', test='$test'); print(json.dumps(d))" >> "$res"
  }
  t dump "$b" --dump 160x48
  t export-1d "$b" export --since 1d --csv
  t export-7d "$b" export --since 7d --csv
  t summary-1d "$b" summary --since 1d
  t summary-7d "$b" summary --since 7d
  python3 "$here/timecmd.py" -n "$n" --timeout 600 --label "$i import" \
    --fresh-dir "$scratch/$i" -- "$b" import-host-telemetry --data "{dir}" "$arch" |
    python3 -c "import json,sys
for l in sys.stdin:
    d=json.loads(l); d.update(impl='$i', test='import'); print(json.dumps(d))" >> "$res"
  echo "$i done"
done
rm -rf "${scratch:?}"

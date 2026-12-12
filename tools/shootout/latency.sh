#!/bin/sh
# Latency of every port, one port at a time.
#
#   tools/shootout/latency.sh OUTDIR TAG ARCHIVE_DIR [N [N_IMPORT]]
#
# Per port, N runs (default 5) of:
#   first-frame   exec to the first complete 160x48 TUI frame in a pty
#                 (first-frame.py; needs pyte in $PYTHON, default python3)
#   dump          vitals-X --dump 160x48
#   export-1d/7d  vitals-X export --since 1d|7d --csv   (raw rows, all series)
#   summary-1d/7d vitals-X summary --since 1d|7d
#   import        vitals-X import-host-telemetry ARCHIVE_DIR into a scratch
#                 data dir, a new one for every run (never a real one);
#                 N_IMPORT runs (default N)
# Writes OUTDIR/TAG-latency.jsonl. Every command has a deadline.
#
# By default every command talks to the port's own installed daemon, so each
# port exports and summarises its own history. With FIXED=1 every port does
# the same work instead: ARCHIVE_DIR is imported into a scratch data dir, a
# scratch daemon of that port serves it (empty config: no TCP, no [hosts];
# its own socket), every command goes to that daemon, and export and summary
# use fixed absolute ranges inside the archive ($EXPORT_1D, $EXPORT_7D:
# "--since A --until B"; $SUMMARY_1D, $SUMMARY_7D: "--since A"; summary has
# no --until, so it ends now and also sees the scratch daemon's few minutes of
# live samples). The scratch daemon is stopped by pid afterwards.
set -u
out=$1; tag=$2; arch=$3; n=${4:-5}; ni=${5:-$n}
here=$(cd "$(dirname "$0")" && pwd)
PY=${PYTHON:-python3}
impls=${IMPLS:-"zig rs c cpp odin go nim swift objc py ts java cs kt ktjvm lisp"}
fixed=${FIXED:-0}
E1=${EXPORT_1D:-"--since 2026-12-06T12:00:00 --until 2026-12-07T12:00:00"}
E7=${EXPORT_7D:-"--since 2026-12-01T00:00:00 --until 2026-12-08T00:00:00"}
S1=${SUMMARY_1D:-"--since 2026-12-06T12:00:00"}
S7=${SUMMARY_7D:-"--since 2026-12-01T00:00:00"}
mkdir -p "$out"
res="$out/$tag-latency.jsonl"
scratch=$(mktemp -d "${TMPDIR:-/tmp}/shootout-import.XXXXXX")
cfg="$scratch/empty.toml"
: > "$cfg"
# FF_MIN_SENSORS=N: sensor readings first-frame needs for a full frame (default 4;
# 1 on a Raspberry Pi, whose sensors box has one SoC temperature)
# FIRST_FRAME_ONLY=1: only the first-frame runs (the scratch daemon is still set up)
# SCRATCH_INTERVAL=N: the scratch daemons (and every client) get `interval = N`
[ -n "${SCRATCH_INTERVAL:-}" ] && echo "interval = $SCRATCH_INTERVAL" > "$cfg"
for i in $impls; do
  case $i in  # rs is vitals-rs (testlangs/rust); VITALS_RS_BIN overrides
    rs) b="$HOME/.local/bin/${VITALS_RS_BIN:-vitals-rs}" ;;
    *) b="$HOME/.local/bin/vitals-$i" ;;
  esac
  dpid=""
  if [ "$fixed" = 1 ]; then
    srv="$scratch/srv-$i"; mkdir -p "$srv"
    timeout 600 "$b" --config "$cfg" import-host-telemetry --data "$srv/data" "$arch" > "$srv/import.log" 2>&1 ||
      { echo "$i: import into the scratch daemon's data dir failed"; tail -3 "$srv/import.log"; continue; }
    # vitals-java's import leaves the lock file without its write bit (a port
    # bug), so its own daemon then cannot open the imported dir; restore it
    chmod u+rw "$srv/data/lock" 2>/dev/null
    "$b" --config "$cfg" daemon --data "$srv/data" --socket "$srv/sock" > "$srv/daemon.log" 2>&1 &
    dpid=$!
    k=0  # wait until the daemon answers, then give it two process scans
    until timeout 10 "$b" --config "$cfg" --socket "$srv/sock" status > /dev/null 2>&1; do
      k=$((k + 1)); [ "$k" -ge 60 ] && break; sleep 1
    done
    [ "$k" -ge 60 ] && { echo "$i: scratch daemon not answering"; cat "$srv/daemon.log"; }
    sleep 5
    set -- --config "$cfg" --socket "$srv/sock"
  else
    set --
    E1="--since 1d"; E7="--since 7d"; S1="--since 1d"; S7="--since 7d"
  fi
  for r in $(seq 1 "$n"); do
    timeout 30 "$PY" "$here/first-frame.py" --size 160x48 --timeout 10 --min-sensors "${FF_MIN_SENSORS:-4}" -- "$b" "$@" |
      python3 -c "import json,sys; d=json.loads(sys.stdin.read()); d.update(impl='$i', test='first-frame', run=$r); print(json.dumps(d))" >> "$res"
  done
  t() { # t TEST N CMD...
    test=$1; k=$2; shift 2
    python3 "$here/timecmd.py" -n "$k" --timeout 300 --label "$i $test" -- "$@" |
      python3 -c "import json,sys
for l in sys.stdin:
    d=json.loads(l); d.update(impl='$i', test='$test'); print(json.dumps(d))" >> "$res"
  }
  if [ "${FIRST_FRAME_ONLY:-0}" != 1 ]; then
  # shellcheck disable=SC2086
  {
    t dump "$n" "$b" "$@" --dump 160x48
    t export-1d "$n" "$b" "$@" export $E1 --csv
    t export-7d "$n" "$b" "$@" export $E7 --csv
    t summary-1d "$n" "$b" "$@" summary $S1
    t summary-7d "$n" "$b" "$@" summary $S7
  }
  [ "$fixed" = 1 ] && set -- --config "$cfg"  # import goes to a fresh dir, not to the daemon
  python3 "$here/timecmd.py" -n "$ni" --timeout 600 --label "$i import" \
    --fresh-dir "$scratch/$i" -- "$b" "$@" import-host-telemetry --data "{dir}" "$arch" |
    python3 -c "import json,sys
for l in sys.stdin:
    d=json.loads(l); d.update(impl='$i', test='import'); print(json.dumps(d))" >> "$res"
  fi
  if [ -n "$dpid" ]; then
    kill "$dpid" 2>/dev/null; wait "$dpid" 2>/dev/null
  fi
  [ -n "$dpid" ] && cp "$srv/daemon.log" "$out/$tag-daemon-$i.log" 2>/dev/null
  rm -rf "${scratch:?}/$i" "${scratch:?}/srv-$i"
  if [ "$fixed" = 1 ]; then  # every port must have done the same work as the first port
    python3 - "$res" "$i" <<'PYEOF'
import json, sys
rows = [json.loads(l) for l in open(sys.argv[1])]
ref = rows[0]["impl"]
want = {}
for r in rows:
    if r["impl"] == ref and r["test"] != "first-frame" and r["rc"] == 0:
        want.setdefault(r["test"], r["out_bytes"])
for r in rows:
    if r["impl"] != sys.argv[2] or r["test"] not in want or not r["test"].startswith(("export", "summary")):
        continue
    w, g = want[r["test"]], r["out_bytes"]
    ok = g == w if r["test"].startswith("export") else abs(g - w) <= 0.02 * w
    if r["rc"] != 0 or not ok:
        print("INVALID %s %s run %s: %d bytes, %s gave %d" % (r["impl"], r["test"], r["run"], g, ref, w))
PYEOF
  fi
  echo "$i done $(date +%H:%M:%S)"
done
rm -rf "${scratch:?}"

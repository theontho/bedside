#!/bin/sh
# One idle window on this host: wait for a start time, then sample every
# vitals daemon for SECONDS (no clients are started).
#
#   tools/shootout/idle-window.sh OUTDIR TAG SECONDS [START_EPOCH | GOFILE]
#
# With GOFILE (a path), it waits up to 75 minutes for that file to appear and
# reads the start epoch from it: the Mac driver writes it once every host's
# lease has been granted, so all hosts sample the same wall-clock window.
# Optional: CHILDREN=N spawns N idle `sleep` processes first (to raise the
# process count) and kills exactly those pids at the end. Only the
# installed daemons (daemon-pids.sh) and their children are sampled.
set -u
out=$1; tag=$2; secs=$3; start=${4:-0}
here=$(cd "$(dirname "$0")" && pwd)
case $start in
  /*) timeout 4500 sh -c "until [ -s '$start' ]; do sleep 2; done" || exit 3
      start=$(cat "$start") ;;
esac
pids=""
n=${CHILDREN:-0}
i=0
while [ "$i" -lt "$n" ]; do
  sleep $((secs + 900)) &
  pids="$pids $!"
  i=$((i + 1))
done
mkdir -p "$out"
"$here/daemon-pids.sh" > "$out/$tag-roots.txt"
timeout $((secs + 4000)) python3 "$here/sample.py" --duration "$secs" --interval 10 \
  --out "$out" --tag "$tag" --start-at "$start" --roots "$out/$tag-roots.txt"
rc=$?
[ -n "$pids" ] && kill $pids 2>/dev/null
exit $rc

#!/usr/bin/env bash
# WAL handoff: alternate two daemon implementations on one data dir, then
# check every sample survived. usage: tests/handoff.sh BIN_A BIN_B DIR [SECS]
set -u
A=$1 B=$2 D=$3 SECS=${4:-20}
E=$(mktemp); : >"$E"
rm -rf "${D:?}"; mkdir -p "$D"
args=(daemon --config "$E" --data "$D" --socket "$D/sock")  # empty config: no TCP listeners
start=$(date +%s)
for bin in "$A" "$B" "$A" "$B"; do
  "$bin" "${args[@]}" >>"$D/log" 2>&1 & p=$!
  sleep "$SECS"; kill "$p"; wait "$p" 2>/dev/null
done
end=$(date +%s)
# the open hour lives only in the WAL: read it back through a daemon of A
"$A" "${args[@]}" >>"$D/log" 2>&1 & p=$!
sleep 3
for bin in "$A" "$B"; do
  "$bin" export --config "$E" --data "$D" --socket "$D/sock" --since "$start" --until "$end" --step 2 --metrics cpu,load1 >"$D/export.$(basename "$bin")"
done
kill "$p"; wait "$p" 2>/dev/null
cmp -s "$D/export.$(basename "$A")" "$D/export.$(basename "$B")" && echo "exports identical"
awk -F, 'NR>1{n++; if ($3=="") e++} NR>2{g[$2-p]++} {p=$2} END{printf "%d rows, %d without cpu; gaps:", n, e; for (k in g) printf " %ss x%d", k, g[k]; print ""}' "$D/export.$(basename "$B")"
grep -h "WAL\|panic\|error" "$D/log" || true
rm -f "$E"

#!/usr/bin/env bash
# Compare CLI output of two vitals implementations on the same data dir.
# usage: tests/compare-cli.sh REF_BIN NEW_BIN DATA_DIR [SOCKET]
set -u
REF=$1 NEW=$2 DATA=$3 SOCK=${4:-/nonexistent/vitals.sock}
T=$(mktemp -d)
A=(--data "$DATA" --socket "$SOCK")
fail=0
while IFS= read -r line; do
  [ -z "$line" ] && continue
  read -r -a cmd <<<"$line"
  "$REF" "${cmd[@]}" "${A[@]}" >"$T/ref" 2>&1; r1=$?
  "$NEW" "${cmd[@]}" "${A[@]}" >"$T/new" 2>&1; r2=$?
  if cmp -s "$T/ref" "$T/new" && [ $r1 = $r2 ]; then
    echo "SAME  ($(wc -l <"$T/new" | tr -d ' ') lines, exit $r1): $line"
  else
    echo "DIFF  (exit $r1/$r2): $line"; diff "$T/ref" "$T/new" | head -${DIFFLINES:-8}; fail=1
  fi
done <<'CMDS'
fsck
status
export --since 2026-12-06 --until 2026-12-06T23:00 --step 1m
export --since 2026-12-06 --until 2026-12-06T23:00 --wall
export --since 2026-12-05 --until 2026-12-07 --step 1h --wall
export --since 2026-12-01 --until 2026-12-08 --step 15m --metrics cpu,mem.used,p.cpu,nope
export --since 1h --step 10s --metrics cpu
summary --since 1d
summary --since 1d --json
summary --since 30d
summary --since 2026-12-06T10:00
jobs
jobs --json
jobs --by label
CMDS
rm -rf "${T:?}"
exit $fail

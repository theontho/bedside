#!/usr/bin/env bash
# Compare CLI output of two vitals implementations on the same data dir.
# usage: tests/compare-cli.sh REF_BIN NEW_BIN DATA_DIR [SOCKET]
# Dates match data recorded on 2026-12-05/06; adjust for other data.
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
    echo "DIFF  (exit $r1/$r2): $line"; diff "$T/ref" "$T/new" | head -"${DIFFLINES:-8}"; fail=1
  fi
done <<'CMDS'
fsck
status
export --since 2026-12-06 --until 2026-12-06T23:00 --step 1m
export --since 2026-12-06 --until 2026-12-06T23:00 --wall
export --since 2026-12-05 --until 2026-12-07 --step 1h --wall
export --since 2026-12-01 --until 2026-12-08 --step 15m --metrics cpu,mem.used,p.cpu,nope
export --since 2026-12-06T15:00 --until 2026-12-06T15:30 --step 1
export --since 2026-12-06T15:00 --until 2026-12-06T15:30 --step 7s --wall --metrics cpu,,load1
export --since 2026-12-06 --until 2026-12-05 --step 1m
export --since 2026-12-06 --step 99999999999
export --since 1h --step 10s --metrics cpu
summary --since 1d
summary --since 1d --json
summary --since 30d
summary --since 2026-12-06T10:00
summary --since 2026-12-06T16:00 --json
summary --since yesterday
jobs
jobs --json
jobs --by label
jobs --by as --json
jobs --by bogus
--bogus-option
summary --since
frobnicate
summary --since 1d --interval 0
summary --since 1d --interval 999999
export --since 2026-12-06T15:00 --until 2026-12-06T15:10 --interval 0 --metrics cpu
export --since 9999y --step 1h --metrics cpu
export --since 2026-12-06 --until 2026-12-06T01:00 --step 4294967296
jobs --since 99999999999y
tui --dump 80x24 --zoom 5
tui --dump 80x24 --zoom 255
CMDS
rm -rf "${T:?}"
exit $fail

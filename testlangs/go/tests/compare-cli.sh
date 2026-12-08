#!/usr/bin/env bash
# Compare CLI output of two vitals implementations on the same data dir.
# usage: tests/compare-cli.sh REF_BIN NEW_BIN DATA_DIR [SOCKET_OR_--host ARGS...]
# With only DATA_DIR the commands read the chunk files (no daemon); a fourth
# argument such as "--socket /path" or "--host gpu-box" points both at a daemon.
set -u
REF=$1 NEW=$2 DATA=$3
shift 3
EXTRA=("$@")
[ ${#EXTRA[@]} -eq 0 ] && EXTRA=(--socket /nonexistent/vitals.sock)
T=$(mktemp -d)
A=(--data "$DATA" "${EXTRA[@]}")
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
export --since 2026-12-06T10:00 --until 2026-12-06T11:00 --step 1 --metrics cpu,c.0,load1
export --since 2026-12-06T10:00 --until 2026-12-06T12:00 --step 7 --wall
export --since 2026-12-06T12:00 --until 2026-12-06T10:00
export --since bogus
summary --since 2026-12-05 --json
summary --since 2026-12-06T10:00
summary --since 2026-12-01
jobs --since 2026-11-01
jobs --since 2026-11-01 --json
jobs --since 2026-11-01 --by label
jobs --since 2026-11-01 --by repo --json
jobs --since 2026-11-01 --by nope
CMDS
rm -rf "${T:?}"
exit $fail

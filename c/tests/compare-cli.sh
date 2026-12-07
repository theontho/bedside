#!/usr/bin/env bash
# Compare CLI output of two vitals implementations on the same data dir.
# usage: tests/compare-cli.sh REF_BIN NEW_BIN DATA_DIR [SOCKET]
# Commands use DAY (default today, local time); set DAY=YYYY-MM-DD to pin
# them to the day the data was recorded.
set -u
DAY=${DAY:-$(date +%Y-%m-%d)}
PREV=$(date -j -v-1d -f %Y-%m-%d "$DAY" +%Y-%m-%d 2>/dev/null || date -d "$DAY -1 day" +%Y-%m-%d)
NEXT=$(date -j -v+1d -f %Y-%m-%d "$DAY" +%Y-%m-%d 2>/dev/null || date -d "$DAY +1 day" +%Y-%m-%d)
REF=$1 NEW=$2 DATA=$3 SOCK=${4:-/nonexistent/vitals.sock}
T=$(mktemp -d)
A=(--data "$DATA" --socket "$SOCK")
fail=0
while IFS= read -r line; do
  [ -z "$line" ] && continue
  line=${line//@DAY/$DAY}
  line=${line//@PREV/$PREV}
  line=${line//@NEXT/$NEXT}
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
export --since @DAY --until @DAYT23:00 --step 1m
export --since @DAY --until @DAYT23:00 --wall
export --since @PREV --until @NEXT --step 1h --wall
export --since @PREV --until @NEXT --step 15m --metrics cpu,mem.used,p.cpu,nope
export --since 1h --step 10s --metrics cpu
export --since 30d --metrics cpu,mem.used
export --since 2h --step 1
export --since 2h --step 0
export --since 2h --step 5000000000
export --since 2h --step 7x
export --since 1h --until 2h
export --since 999999999999999999y
export --since 9223372036854775807
export --since 1h --until 9223372036854775807
export --since 1970-01-01 --metrics cpu
export --since nonsense
export --since 2h --metrics
export --since 2h --metrics ,,cpu,,
summary --since 1d
summary --since 1d --json
summary --since 30d
summary --since @DAYT10:00
summary --since 2h --json
summary --since 999999999999999999y
summary --since 9223372036854775807
summary --since 0
summary --since x
jobs
jobs --json
jobs --by label
jobs --by repo
jobs --by agent --json
jobs --since 1h
jobs --since 9223372036854775807
jobs --since 999999999999999999y --json
jobs --by nope
nosuchcommand
--nosuchflag
export --nosuchflag
CMDS
rm -rf "${T:?}"
exit $fail

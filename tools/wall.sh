#!/bin/sh
# Open every vitals implementation's TUI side by side in one Rex tab, in a
# 4x3 grid, with a live CPU/RAM monitor (tools/wall-mon.py) in the 12th pane.
#
#   tools/wall.sh                 run the TUIs here, each on its own daemon
#   tools/wall.sh HOST            run them on HOST over ssh (each port's
#                                 binaries must be installed there)
#   WALL_ARGS="--fleet" tools/wall.sh   extra arguments for every TUI
#
# Every pane is the same size, so the TUIs draw the same layout and their
# costs compare fairly. Close the tab to stop them all.
set -eu
host=${1:-}
dir=$(cd "$(dirname "$0")" && pwd)
args=${WALL_ARGS:-}
impls="zig rs c cpp odin go swift nim objc py ts"

cmd() { # the command for one pane, as words for rex
  if [ -n "$host" ]; then
    printf 'ssh -t %s exec ~/.local/bin/vitals-%s %s' "$host" "$1" "$args"
  else
    printf 'exec vitals-%s %s' "$1" "$args"
  fi
}
mon() {
  if [ -n "$host" ]; then
    printf 'ssh %s python3 -u - < %s' "$host" "$dir/wall-mon.py"
  else
    printf 'exec python3 -u %s' "$dir/wall-mon.py"
  fi
}
new_id() { jq -er '.block_ids[0]'; }
pane() { # pane TARGET DIRECTION RATIO LABEL COMMAND
  rex split -b "$1" --split="$2" --ratio "$3" --label "$4" --focus=false --json -- sh -c "$5" | new_id
}

title="vitals wall${host:+ ($host)}"
set -- $impls
first=$1
a=$(rex window new "$title" --json -- sh -c "$(cmd "$first")" | new_id)
rex block rename "$a" "$first" >/dev/null 2>&1 || true

# four columns, each 25% wide
b=$(pane "$a" right 75 "$2" "$(cmd "$2")")
c=$(pane "$b" right 67 "$3" "$(cmd "$3")")
d=$(pane "$c" right 50 "$4" "$(cmd "$4")")
# three rows in every column
a2=$(pane "$a" below 67 "$5" "$(cmd "$5")")
b2=$(pane "$b" below 67 "$6" "$(cmd "$6")")
c2=$(pane "$c" below 67 "$7" "$(cmd "$7")")
d2=$(pane "$d" below 67 "$8" "$(cmd "$8")")
pane "$a2" below 50 "$9"    "$(cmd "$9")"    >/dev/null
pane "$b2" below 50 "${10}" "$(cmd "${10}")" >/dev/null
pane "$c2" below 50 "${11}" "$(cmd "${11}")" >/dev/null
pane "$d2" below 50 monitor "$(mon)" >/dev/null
echo "opened: $title"

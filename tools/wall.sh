#!/bin/sh
# Open every vitals implementation's TUI side by side, in a 4x3 grid of equal
# panes, with a live CPU/RAM monitor (tools/wall-mon.py) in the twelfth pane.
#
#   tools/wall.sh                 a new tab in your Rex session, on this machine
#   tools/wall.sh HOST            a new Rex session on HOST, a host from
#                                 `rex hosts` (for example gpu-box); the TUIs,
#                                 daemons and monitor all run on HOST
#   WALL_ARGS="--fleet" tools/wall.sh   extra arguments for every TUI
#   VITALS_RS_BIN=vitals-rs tools/wall.sh   the Rust pane runs vitals-rs (a
#                                 host not yet migrated to the vitals name)
#
# Every pane is the same size, so the TUIs draw the same layout and their
# costs compare fairly. Close the tab (or session) to stop them all.
set -eu
host=${1:-}
dir=$(cd "$(dirname "$0")" && pwd)
args=${WALL_ARGS:-}
impls="zig rs c cpp odin go swift nim objc py ts"

if [ -n "$host" ]; then
  rex() { command rex -S "$host" "$@"; }
  rex cp "$dir/wall-mon.py" :.cache/vitals-wall-mon.py >/dev/null
  monitor='exec python3 -u "$HOME/.cache/vitals-wall-mon.py"'
else
  monitor="exec python3 -u '$dir/wall-mon.py'"
fi

# The command for one pane. Single quotes keep $HOME for the shell that runs
# the pane, so it names the home directory on the machine running the TUI.
# rs is vitals itself; VITALS_RS_BIN=vitals-rs picks the pre-rename binary.
bin() { case $1 in rs) echo "${VITALS_RS_BIN:-vitals}" ;; *) echo "vitals-$1" ;; esac; }
cmd() { printf 'exec "$HOME/.local/bin/%s" %s' "$(bin "$1")" "$args"; }
new_id() { jq -er '.block_ids[0] // .initial_windows[0].block_ids[0]'; }
pane() { # pane TARGET DIRECTION RATIO LABEL COMMAND
  rex split -b "$1" --split="$2" --ratio "$3" --label "$4" --focus=false --json -- sh -c "$5" | new_id
}

set -- $impls
if [ -n "$host" ]; then
  title="vitals wall"
  a=$(rex new "$title" --window "$title" --json -- sh -c "$(cmd "$1")" | new_id)
else
  title="vitals wall"
  a=$(rex window new "$title" --json -- sh -c "$(cmd "$1")" | new_id)
fi
rex block rename "$a" "$1" >/dev/null 2>&1 || true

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
pane "$d2" below 50 monitor "$monitor" >/dev/null
echo "opened: $title${host:+ on $host}"

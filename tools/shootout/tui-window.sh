#!/bin/sh
# Run every port's TUI side by side and sample TUIs and daemons.
#
#   tools/shootout/tui-window.sh OUTDIR TAG SECONDS [START_EPOCH] [-- TUI ARGS]
#
# Starts each installed TUI ($HOME/.local/bin/vitals-<impl>; for rs
# $VITALS_RS_BIN if set, else vitals-rs) in its own
# detached tmux session of 160x48 on a private tmux server, so every TUI draws
# the same layout (btop view with the process and sensors boxes). After a
# 60 s warm-up (or at START_EPOCH, whichever is later) it runs sample.py for
# SECONDS, then stops the private tmux server, which ends the TUIs.
set -u
out=$1; tag=$2; secs=$3; shift 3
start=0
if [ $# -gt 0 ] && [ "$1" != "--" ]; then start=$1; shift; fi
[ "${1:-}" = "--" ] && shift
args="$*"
here=$(cd "$(dirname "$0")" && pwd)
sock="vshoot-$$"
impls=${IMPLS:-"zig rs c cpp odin go nim swift objc py ts java cs kt ktjvm lisp"}
mkdir -p "$out"
for i in $impls; do
  case $i in rs) b=${VITALS_RS_BIN:-vitals-rs} ;; *) b=vitals-$i ;; esac
  tmux -L "$sock" new-session -d -s "$i" -x 160 -y 48 \
    "COLORTERM=truecolor exec \"\$HOME/.local/bin/$b\" $args"
done
tmux -L "$sock" ls
# track only these TUIs and the installed daemons (other copies of the same
# binaries, e.g. a parity run, are left out)
roots="$out/$tag-roots.txt"
"$here/daemon-pids.sh" > "$roots"
for i in $impls; do
  echo "$i tui $(tmux -L "$sock" list-panes -t "$i" -F '#{pane_pid}')" >> "$roots"
done
now=$(date +%s)
warm=$((now + 60))
[ "$start" -gt "$warm" ] 2>/dev/null && warm=$start
timeout $((secs + 3600)) python3 "$here/sample.py" --duration "$secs" --interval 10 \
  --out "$out" --tag "$tag" --start-at "$warm" --roots "$roots"
# a screen capture per TUI, to show what was drawn (not published)
for i in $impls; do
  tmux -L "$sock" capture-pane -p -t "$i" > "$out/$tag-screen-$i.txt" 2>/dev/null
done
tmux -L "$sock" kill-server

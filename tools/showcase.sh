#!/bin/sh
# Show how the vitals TUI adapts to its pane: one Rex tab with the same TUI in
# ten panes of deliberately different sizes and shapes, and different views.
#
#   tools/showcase.sh             a new tab "vitals showcase" in your Rex
#                                 session, on this machine
#   tools/showcase.sh HOST        a new Rex session on HOST, a host from
#                                 `rex hosts` (for example lin-gpu); every
#                                 TUI runs on HOST
#   tools/showcase.sh --phone [HOST]
#                                 a new Rex session "vitals phone" for a phone
#                                 (or any client) to open: tabs "vitals"
#                                 (host page), "fleet" and "classic", each one
#                                 full-screen pane that takes the size of
#                                 whichever client shows it
#   VITALS=vitals-rs tools/showcase.sh   another port (default vitals-zig)
#
# Every pane runs with --privacy 2 (no host, hardware or program names), so
# the tab is safe to screenshot. After the layout settles each pane is
# labelled with its view and size, e.g. "btop style 110x40". Close the tab (or
# session) to stop them all.
set -eu
phone=
if [ "${1:-}" = --phone ]; then phone=1; shift; fi
host=${1:-}
bin=${VITALS:-vitals-zig}
case $bin in
  *[!A-Za-z0-9._-]*|'') echo "showcase: bad VITALS name: $bin" >&2; exit 2 ;;
esac

if [ -n "$host" ]; then
  rex() { command rex -S "$host" "$@"; }
fi

# The command for one pane. Single quotes keep $HOME for the shell that runs
# the pane, so it names the home directory on the machine running the TUI.
cmd() { printf 'exec "$HOME/.local/bin/%s" --privacy 2 %s' "$bin" "$*"; }
new_id() { jq -er '.block_ids[0] // .initial_windows[0].block_ids[0]'; }
pane() { # pane TARGET DIRECTION RATIO LABEL ARGS...
  t=$1 d=$2 r=$3 l=$4; shift 4
  rex split -b "$t" --split="$d" --ratio "$r" --label "$l" --focus=false --json \
    -- sh -c "$(cmd "$@")" | new_id
}

if [ -n "$phone" ]; then
  # No fixed size: a session no client has claimed takes the size of the
  # client that shows it, so the phone app gets a phone-shaped TUI.
  title="vitals phone"
  if rex ls --json | jq -e --arg t "$title" '.sessions[] | select(.label == $t)' >/dev/null; then
    echo "showcase: a session \"$title\" is already open${host:+ on $host}" >&2; exit 1
  fi
  s=$(rex new "$title" --window vitals --json -- sh -c "$(cmd)" | jq -er .session_id)
  rex window new fleet -s "$s" --focus=false --json -- sh -c "$(cmd --fleet)" >/dev/null
  rex window new classic -s "$s" --focus=false --json -- sh -c "$(cmd --style classic)" >/dev/null
  echo "opened: session $title${host:+ on $host} (tabs vitals, fleet, classic)"
  exit 0
fi

title="vitals showcase"
if [ -n "$host" ]; then
  a=$(rex new "$title" --window "$title" --json -- sh -c "$(cmd)" | new_id)
else
  a=$(rex window new "$title" --json -- sh -c "$(cmd)" | new_id)
fi
rex block rename "$a" "btop style" >/dev/null 2>&1 || true

# Layout, as fractions of the tab (about 230x64 cells on a laptop screen):
#
#   +------------------------+-------------+---------+---+
#   | btop style (big)       | fleet       | btop    | s |
#   |                        |             | style   | i |
#   |                        +------+------+ phone   | d |
#   +------------------------+ btop |class-|(portrait| e |
#   | classic style          | style| ic   | shape)  | b |
#   |                        |small |small |         | a |
#   |                        +----+-+------+         | r |
#   |                        |tiny|fleet 4r|         |   |
#   +------------------------+----+--------+---------+---+
#   | btop style strip (short and wide, full width)      |
#   +----------------------------------------------------+
strip=$(pane "$a" below 12 "btop style strip")
side=$(pane "$a" right 8 "btop style sidebar")
phonep=$(pane "$a" right 25 "btop style phone")
fleet=$(pane "$a" right 35 fleet --fleet)
classic=$(pane "$a" below 40 "classic style" --style classic)
small=$(pane "$fleet" below 55 "btop style small")
tiny=$(pane "$small" below 18 "btop style tiny")
csmall=$(pane "$small" right 55 "classic style small" --style classic)
fmini=$(pane "$tiny" right 60 "fleet small" --fleet)

# Label every pane with its view and the size it ended up with, once a
# client shows the tab and sets the sizes (a tab nobody looks at keeps its
# panes at 80x24: then the labels stay without sizes).
i=0
while [ $i -lt 10 ] && [ "$(rex block call -b "$a" size | jq -r .owner)" = null ]; do
  sleep 0.5; i=$((i + 1))
done
sleep 0.5
for p in "btop style:$a" "btop style strip:$strip" "btop style sidebar:$side" \
         "btop style phone:$phonep" "fleet:$fleet" "classic style:$classic" \
         "btop style small:$small" "btop style tiny:$tiny" \
         "classic style small:$csmall" "fleet small:$fmini"; do
  id=${p#*:}
  size=$(rex block call -b "$id" size | jq -r 'select(.owner != null) | "\(.columns)x\(.rows)"') || continue
  [ -n "$size" ] && rex block rename "$id" "${p%%:*} $size" >/dev/null 2>&1 || true
done
echo "opened: $title${host:+ on $host}"

#!/bin/sh
# Render the vitals TUI as it looks on a phone in portrait, for the README:
#
#   tools/shoot-phone.sh          docs/phone.png (host page), docs/phone-fleet.png
#                                 (fleet view), docs/phone-scrolled.png (host
#                                 page after a few swipes down)
#
# Each image is the real TUI (VITALS, default vitals-zig, from ~/.local/bin,
# with --privacy 2) run in a private tmux server at a phone's terminal size,
# COLSxROWS (default 48x56: a 6.1" phone, about 393x852 pt, at a 13 pt
# monospace font), captured with `tmux capture-pane -e` and drawn by
# tools/shoot-phone.js with xterm.js in headless Chromium inside a plain
# phone-shaped frame. One-time setup for the renderer:
#
#   npm install --prefix ~/.cache/vitals-shot @xterm/xterm @xterm/addon-webgl playwright-core
#   npx --prefix ~/.cache/vitals-shot playwright-core install chromium
#
# (XTERM_DIR, PLAYWRIGHT and CHROME override where they are found.) Check
# every image for names before committing it: --privacy 2 hides host,
# hardware and program names.
set -eu
dir=$(cd "$(dirname "$0")" && pwd)
docs=$dir/../docs
bin=$HOME/.local/bin/${VITALS:-vitals-zig}
cols=${COLS:-48}
rows=${ROWS:-56}
settle=${SETTLE:-8}
sock=vshot-phone
work=$(mktemp -d "${TMPDIR:-/tmp}/vitals-phone.XXXXXX")
cleanup() {
  tmux -L "$sock" kill-server 2>/dev/null || true
  rm -rf "${work:?}"
}
trap cleanup EXIT INT TERM

cat >"$work/tmux.conf" <<'EOF'
set -g default-terminal "tmux-256color"
set -as terminal-features ",*:RGB"
set -g status off
set -g history-limit 0
EOF

shoot() { # shoot OUT.png SWIPES ARGS...
  out=$1 swipes=$2; shift 2
  tmux -L "$sock" kill-server 2>/dev/null || true
  tmux -L "$sock" -f "$work/tmux.conf" new-session -d -x "$cols" -y "$rows" \
    env COLORTERM=truecolor "$bin" --privacy 2 "$@"
  sleep "$settle"
  # A swipe arrives as wheel steps: SGR mouse reports, button 65 = wheel down.
  i=0
  while [ "$i" -lt "$swipes" ]; do
    tmux -L "$sock" send-keys -l "$(printf '\033[<65;20;20M')"
    i=$((i + 1))
  done
  [ "$swipes" -gt 0 ] && sleep 3
  tmux -L "$sock" capture-pane -e -p >"$work/screen.ans"
  tmux -L "$sock" kill-server
  node "$dir/shoot-phone.js" "$work/screen.ans" "$cols" "$rows" "$out"
  echo "wrote $out"
}

shoot "$docs/phone.png" 0
shoot "$docs/phone-fleet.png" 0 --fleet
shoot "$docs/phone-scrolled.png" 8

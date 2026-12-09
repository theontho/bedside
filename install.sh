#!/bin/sh
# Build bedside and install it for the current user.
#
#   ./install.sh [--service] [--force] [PREFIX]     (PREFIX defaults to ~/.local)
#
# Installs PREFIX/bin/bedside (release build). With --service it then runs
# `PREFIX/bin/bedside service enable`, which installs and (re)starts the daemon
# as a user service: contrib/bedside.service as a systemd user unit on Linux,
# contrib/com.theontho.bedside.plist as a LaunchAgent on macOS, replacing a
# service of its old name (vitals). Without it, an already enabled service
# keeps running the old binary until restarted (`bedside service enable`
# again). `bedside service disable` stops it.
#
# bedside was called vitals: an old PREFIX/bin/vitals binary becomes a link to
# bedside, so the old command keeps working and never runs stale code. A
# PREFIX/bin/vitals that is a script (the original Python monitor, now named
# vitals-legacy) is left alone unless --force is given.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
service= force=
while [ $# -gt 0 ]; do
  case $1 in
    --service) service=1 ;;
    --force) force=1 ;;
    -h|--help) sed -n '2,17p' "$0"; exit 0 ;;
    -*) echo "install.sh: unknown option $1" >&2; exit 2 ;;
    *) break ;;
  esac
  shift
done
prefix=${1:-$HOME/.local}
bin=$prefix/bin/bedside
old=$prefix/bin/vitals

(cd "$here" && cargo build --release --locked)
mkdir -p "$prefix/bin"
install -m 0755 "$here/target/release/bedside" "$bin.new"
mv -f "$bin.new" "$bin"
echo "installed $bin"

if [ -e "$old" ] || [ -L "$old" ]; then
  if [ ! -L "$old" ] && [ -z "$force" ] && [ "$(head -c 2 "$old")" = '#!' ]; then
    echo "install.sh: left $old alone: it is a script, probably the original Python vitals" >&2
  else
    ln -sfn bedside "$old"
    echo "linked $old -> bedside (the old name)"
  fi
fi

[ -n "$service" ] || exit 0
"$bin" service enable

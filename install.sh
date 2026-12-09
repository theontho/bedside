#!/bin/sh
# Build bedside and install it for the current user.
#
#   ./install.sh [--service] [PREFIX]     (PREFIX defaults to ~/.local)
#
# Installs PREFIX/bin/bedside (release build). With --service it then runs
# `PREFIX/bin/bedside service enable`, which installs and (re)starts the daemon
# as a user service: contrib/bedside.service as a systemd user unit on Linux,
# contrib/com.theontho.bedside.plist as a LaunchAgent on macOS. Without it,
# an already enabled service keeps running the old binary until restarted
# (`bedside service enable` again). `bedside service disable` stops it.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
service=
while [ $# -gt 0 ]; do
  case $1 in
    --service) service=1 ;;
    -h|--help) sed -n '2,11p' "$0"; exit 0 ;;
    -*) echo "install.sh: unknown option $1" >&2; exit 2 ;;
    *) break ;;
  esac
  shift
done
prefix=${1:-$HOME/.local}
bin=$prefix/bin/bedside

(cd "$here" && cargo build --release --locked)
mkdir -p "$prefix/bin"
install -m 0755 "$here/target/release/bedside" "$bin.new"
mv -f "$bin.new" "$bin"
echo "installed $bin"

[ -n "$service" ] || exit 0
"$bin" service enable

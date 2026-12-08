#!/bin/sh
# Build vitals and install it for the current user.
#
#   ./install.sh [--service] [--force] [PREFIX]     (PREFIX defaults to ~/.local)
#
# Installs PREFIX/bin/vitals (release build). With --service it then runs
# `PREFIX/bin/vitals service enable`, which installs and (re)starts the daemon
# as a user service: contrib/vitals.service as a systemd user unit on Linux,
# contrib/com.theontho.vitals.plist as a LaunchAgent on macOS. Without it,
# an already enabled service keeps running the old binary until restarted
# (`vitals service enable` again). `vitals service disable` stops it.
#
# An existing PREFIX/bin/vitals that is a script (the original Python monitor,
# now named vitals-legacy) is not overwritten unless --force is given.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
service= force=
while [ $# -gt 0 ]; do
  case $1 in
    --service) service=1 ;;
    --force) force=1 ;;
    -h|--help) sed -n '2,15p' "$0"; exit 0 ;;
    -*) echo "install.sh: unknown option $1" >&2; exit 2 ;;
    *) break ;;
  esac
  shift
done
prefix=${1:-$HOME/.local}
bin=$prefix/bin/vitals

if [ -f "$bin" ] && [ -z "$force" ] && [ "$(head -c 2 "$bin")" = '#!' ]; then
  echo "install.sh: $bin is a script, probably the original Python vitals." >&2
  echo "Rename it to vitals-legacy first, or pass --force to replace it." >&2
  exit 1
fi

(cd "$here" && cargo build --release --locked)
mkdir -p "$prefix/bin"
install -m 0755 "$here/target/release/vitals" "$bin.new"
mv -f "$bin.new" "$bin"
echo "installed $bin"

[ -n "$service" ] || exit 0
"$bin" service enable

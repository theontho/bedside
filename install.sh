#!/bin/sh
# Build vitals and install it for the current user.
#
#   ./install.sh [--service] [--force] [PREFIX]     (PREFIX defaults to ~/.local)
#
# Installs PREFIX/bin/vitals (release build). With --service it also installs
# and starts the daemon as a user service: contrib/vitals.service as a systemd
# user unit on Linux, contrib/com.theontho.vitals.plist as a LaunchAgent on
# macOS.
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
    -h|--help) sed -n '2,13p' "$0"; exit 0 ;;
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
case $(uname -s) in
  Linux)
    unit_dir=${XDG_CONFIG_HOME:-$HOME/.config}/systemd/user
    mkdir -p "$unit_dir"
    sed "s#%h/.local/bin/vitals#$bin#" "$here/contrib/vitals.service" > "$unit_dir/vitals.service"
    systemctl --user daemon-reload
    systemctl --user enable vitals.service
    systemctl --user restart vitals.service
    echo "started vitals.service"
    ;;
  Darwin)
    plist=$HOME/Library/LaunchAgents/com.theontho.vitals.plist
    mkdir -p "$HOME/Library/LaunchAgents" "$HOME/Library/Logs"
    sed -e "s#@HOME@/.local/bin/vitals#$bin#" -e "s#@HOME@#$HOME#g" \
      "$here/contrib/com.theontho.vitals.plist" > "$plist"
    launchctl bootout "gui/$(id -u)/com.theontho.vitals" 2>/dev/null || true
    # bootout returns before the old job is gone; bootstrapping too early
    # fails with "Bootstrap failed: 5: Input/output error"
    i=0
    while launchctl print "gui/$(id -u)/com.theontho.vitals" >/dev/null 2>&1 && [ $i -lt 50 ]; do
      sleep 0.2; i=$((i + 1))
    done
    launchctl bootstrap "gui/$(id -u)" "$plist"
    echo "started com.theontho.vitals"
    ;;
  *) echo "install.sh: no service support for $(uname -s)" >&2; exit 1 ;;
esac

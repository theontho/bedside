#!/bin/sh
# Build bedside and install it for the current user.
#
#   ./install.sh [--service] [PREFIX]     (PREFIX defaults to ~/.local)
#
# Installs PREFIX/bin/bedside (release build), and on Linux PREFIX/bin/bedside-rapl,
# the CPU power helper (give it its capability once; see the README). With
# --service it then runs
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
    -h|--help) sed -n '2,13p' "$0"; exit 0 ;;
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
if [ "$(uname -s)" = Linux ]; then
  rapl=$prefix/bin/bedside-rapl
  had_cap=
  if [ -e "$rapl" ] && command -v getcap > /dev/null && getcap "$rapl" | grep -q cap_dac_read_search; then
    had_cap=1
  fi
  # always replace it: an older helper (such as the Zig one) speaks a protocol
  # this bedside no longer reads. The capability belongs to the old file, so
  # it has to be given again.
  install -m 0755 "$here/target/release/bedside-rapl" "$rapl.new"
  mv -f "$rapl.new" "$rapl"
  if [ -n "$had_cap" ]; then
    echo "installed $rapl; it lost its capability: sudo setcap cap_dac_read_search=ep $rapl"
  else
    echo "installed $rapl (for CPU power: sudo setcap cap_dac_read_search=ep $rapl)"
  fi
fi

[ -n "$service" ] || exit 0
"$bin" service enable

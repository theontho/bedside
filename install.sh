#!/bin/sh
# Build bedside and install it for the current user.
#
#   ./install.sh [--service] [PREFIX]     (in any order; PREFIX defaults to ~/.local)
#
# Installs PREFIX/bin/bedside (release build), and on Linux PREFIX/bin/bedside-rapl,
# the CPU power helper (give it its capability once; see INSTALL.md). With
# --service it then runs
# `PREFIX/bin/bedside service enable`, which installs and (re)starts the daemon
# as a user service: contrib/bedside.service as a systemd user unit on Linux,
# contrib/com.theontho.bedside.plist as a LaunchAgent on macOS. Without it,
# an already enabled service keeps running the old binary until restarted
# (`bedside service enable` again). `bedside service disable` stops it.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
service=
prefix=
while [ $# -gt 0 ]; do
  case $1 in
    --service) service=1 ;;
    -h|--help) sed -n '2,13p' "$0"; exit 0 ;;
    -*) echo "install.sh: unknown option $1" >&2; exit 2 ;;
    *)
      [ -z "$prefix" ] || { echo "install.sh: more than one PREFIX: $prefix and $1" >&2; exit 2; }
      prefix=$1 ;;
  esac
  shift
done
prefix=${prefix:-$HOME/.local}
bin=$prefix/bin/bedside

(cd "$here" && cargo build --release --locked)
# where cargo put it: target/, or CARGO_TARGET_DIR when that is set (a
# relative one is relative to the checkout, where cargo ran)
case ${CARGO_TARGET_DIR:-} in
  "") out=$here/target/release ;;
  /*) out=$CARGO_TARGET_DIR/release ;;
  *) out=$here/$CARGO_TARGET_DIR/release ;;
esac
mkdir -p "$prefix/bin"
install -m 0755 "$out/bedside" "$bin.new"
mv -f "$bin.new" "$bin"
echo "installed $bin"
case :$PATH: in
  *:"$prefix/bin":*) ;;
  *) echo "  $prefix/bin is not on your PATH: add it in your shell's profile (export PATH=\"$prefix/bin:\$PATH\")" ;;
esac
if [ "$(uname -s)" = Linux ]; then
  rapl=$prefix/bin/bedside-rapl
  had_cap=
  if [ -e "$rapl" ] && command -v getcap > /dev/null && getcap "$rapl" | grep -q cap_dac_read_search; then
    had_cap=1
  fi
  # replace it unless it is byte for byte the same: an older helper (such as
  # the Zig one) speaks a protocol this bedside no longer reads. The
  # capability belongs to the old file, so a new one has to be given it again.
  if [ -e "$rapl" ] && cmp -s "$out/bedside-rapl" "$rapl"; then
    echo "$rapl unchanged"
  else
    install -m 0755 "$out/bedside-rapl" "$rapl.new"
    mv -f "$rapl.new" "$rapl"
    if [ -n "$had_cap" ]; then
      echo "installed $rapl; it lost its capability: sudo setcap cap_dac_read_search=ep $rapl"
      echo "  (the daemon picks the helper up within a minute; no restart needed)"
    else
      echo "installed $rapl (for CPU power: sudo setcap cap_dac_read_search=ep $rapl; picked up within a minute)"
    fi
  fi
fi

[ -n "$service" ] || exit 0
"$bin" service enable
# the optional macOS root helper runs this binary too: restart it, through
# sudo -n or an active sudo-session, else say how
helper=/Library/LaunchDaemons/com.theontho.bedside-helper.plist
if [ "$(uname -s)" = Darwin ] && [ -f "$helper" ]; then
  if sudo -n launchctl kickstart -k system/com.theontho.bedside-helper > /dev/null 2>&1 \
    || { command -v sudo-session > /dev/null && sudo-session status > /dev/null 2>&1 \
      && sudo-session run -- launchctl kickstart -k system/com.theontho.bedside-helper > /dev/null; }; then
    echo "root helper restarted"
  else
    echo "the root helper still runs the old binary: sudo launchctl kickstart -k system/com.theontho.bedside-helper"
  fi
fi

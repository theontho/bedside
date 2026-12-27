#!/bin/sh
# Build bedside and install it for the current user.
#
#   ./install.sh [--fast] [--bin-only] [--service] [PREFIX]
#                                                (in any order; PREFIX defaults to ~/.local)
#
# Installs PREFIX/bin/bedside (fat-LTO release build by default; pass --fast to
# build with Cargo's `release-fast` thin-LTO profile, ~3x faster for local dev
# deploys at a slightly larger binary size), and on Linux the three optional
# helpers PREFIX/bin/bedside-read (Tier-1 read-only counters),
# PREFIX/bin/bedside-smart (Tier-2 SMART ioctls) and PREFIX/bin/bedside-vcio
# (Raspberry Pi PMIC/temperature); see INSTALL.md. Pass --bin-only on Linux for
# fast iterative dev deploys when helper binaries have not changed (builds only
# `--bin bedside` and skips helper installation; non-Linux builds always pass
# `--bin bedside`). With --service it then runs `PREFIX/bin/bedside service
# enable`, which installs and (re)starts the daemon as a user service:
# contrib/bedside.service as a systemd user unit on Linux,
# contrib/com.theontho.bedside.plist as a LaunchAgent on macOS. Without it,
# an already enabled service keeps running the old binary until restarted
# (`bedside service enable` again). `bedside service disable` stops it.
set -eu
here=$(cd "$(dirname "$0")" && pwd)
os=$(uname -s)
fast=
bin_only=
service=
prefix=
while [ $# -gt 0 ]; do
  case $1 in
    --fast) fast=1 ;;
    --bin-only) bin_only=1 ;;
    --service) service=1 ;;
    -h|--help) sed -n '2,20p' "$0"; exit 0 ;;
    -*) echo "install.sh: unknown option $1" >&2; exit 2 ;;
    *)
      [ -z "$prefix" ] || { echo "install.sh: more than one PREFIX: $prefix and $1" >&2; exit 2; }
      prefix=$1 ;;
  esac
  shift
done
prefix=${prefix:-$HOME/.local}
bin=$prefix/bin/bedside

bin_args=
if [ "$os" != Linux ] || [ -n "$bin_only" ]; then
  bin_args="--bin bedside"
fi

if [ -n "$fast" ]; then
  profile_dir=release-fast
  # shellcheck disable=SC2086 # $bin_args is empty or `--bin bedside`
  (cd "$here" && cargo build --profile release-fast --locked $bin_args)
else
  profile_dir=release
  # shellcheck disable=SC2086 # $bin_args is empty or `--bin bedside`
  (cd "$here" && cargo build --release --locked $bin_args)
fi
# where cargo put it: target/, or CARGO_TARGET_DIR when that is set (a
# relative one is relative to the checkout, where cargo ran)
case ${CARGO_TARGET_DIR:-} in
  "") out=$here/target/$profile_dir ;;
  /*) out=$CARGO_TARGET_DIR/$profile_dir ;;
  *) out=$here/$CARGO_TARGET_DIR/$profile_dir ;;
esac
mkdir -p "$prefix/bin"
install -m 0755 "$out/bedside" "$bin.new"
mv -f "$bin.new" "$bin"
echo "installed $bin"
case :$PATH: in
  *:"$prefix/bin":*) ;;
  *) echo "  $prefix/bin is not on your PATH: add it in your shell's profile (export PATH=\"$prefix/bin:\$PATH\")" ;;
esac
if [ "$os" = Linux ] && [ -z "$bin_only" ]; then
  has_all_caps() (
    caps_out=$(getcap "$1" 2> /dev/null) || exit 1
    [ -n "$caps_out" ] || exit 1
    IFS=,
    for c in $2; do
      case "$caps_out" in
        *"$c"*) ;;
        *) exit 1 ;;
      esac
    done
    exit 0
  )
  install_helper() {
    hname=$1
    cap=$2
    desc=$3
    dst=$prefix/bin/$hname
    had_cap=
    if [ -e "$dst" ] && command -v getcap > /dev/null && has_all_caps "$dst" "$cap"; then
      had_cap=1
    fi
    if [ -e "$dst" ] && cmp -s "$out/$hname" "$dst"; then
      echo "$dst unchanged"
    else
      install -m 0755 "$out/$hname" "$dst.new"
      mv -f "$dst.new" "$dst"
      if [ -n "$had_cap" ]; then
        echo "installed $dst; it lost its capability: sudo setcap $cap=ep $dst"
        echo "  (the daemon picks the helper up automatically; no restart needed)"
      else
        echo "installed $dst (for $desc: sudo setcap $cap=ep $dst)"
      fi
    fi
  }
  # Migrate obsolete single-purpose Tier-1 helpers into bedside-read
  migrated_read_cap=
  for old in bedside-rapl bedside-qcom; do
    old_dst=$prefix/bin/$old
    if [ -e "$old_dst" ]; then
      if command -v getcap > /dev/null && has_all_caps "$old_dst" cap_dac_read_search; then
        migrated_read_cap=1
      fi
      rm -f "$old_dst"
      echo "removed obsolete $old_dst (replaced by $prefix/bin/bedside-read)"
    fi
  done
  install_helper bedside-read cap_dac_read_search "read-only counters (RAPL CPU power, Qualcomm NPU/GPU debugfs)"
  if [ -n "$migrated_read_cap" ] && ! { command -v getcap > /dev/null && has_all_caps "$prefix/bin/bedside-read" cap_dac_read_search; }; then
    echo "migration: grant cap_dac_read_search to the unified helper:"
    echo "  sudo setcap cap_dac_read_search=ep $prefix/bin/bedside-read"
  fi
  install_helper bedside-smart cap_dac_read_search,cap_sys_rawio,cap_sys_admin "drive SMART"
  install_helper bedside-vcio cap_dac_override "Raspberry Pi VideoCore voltage/PMIC"
fi

[ -n "$service" ] || exit 0
"$bin" service enable
# the optional macOS root helper runs from its own root-owned copy: update it,
# through `sudo -n` or an active sudo-session
helper=/Library/LaunchDaemons/com.theontho.bedside-helper.plist
copy=/Library/PrivilegedHelperTools/bedside
as_root() {
  sudo -n "$@" > /dev/null 2>&1 && return 0
  command -v sudo-session > /dev/null && sudo-session status > /dev/null 2>&1 && sudo-session run -- "$@" > /dev/null
}
if [ "$os" = Darwin ] && [ -f "$helper" ]; then
  if ! grep -qF "<string>$copy</string>" "$helper"; then
    echo "the root helper must run from a root-owned copy now: see \"root helper\" in INSTALL.md"
  elif as_root install -o root -g wheel -m 755 "$bin" "$copy" && as_root launchctl kickstart -k system/com.theontho.bedside-helper; then
    echo "root helper updated"
  else
    echo "the root helper still runs the old binary: sudo install -o root -g wheel -m 755 $bin $copy && sudo launchctl kickstart -k system/com.theontho.bedside-helper"
  fi
fi

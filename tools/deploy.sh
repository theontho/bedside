#!/bin/sh
# Build bedside once per needed architecture and install it on your machines.
#
#   tools/deploy.sh [--fast] [--no-build] HOST...
#
# HOST is an ssh destination (user@host), or `local` for this machine (which
# runs ./install.sh --service, plus --fast when given). With --fast, builds use
# Cargo's `release-fast` thin-LTO profile (~3x faster for dev deploys; default
# is fat-LTO --release). Target hosts are probed with `uname -sm` first so only
# the needed Linux architecture(s) (x86_64 and/or aarch64) are built in one
# Docker container here (Debian bookworm, glibc 2.36, so they run on any
# distribution with glibc 2.36 or newer); a macOS host other than this one is
# built for on this Mac. Each host gets ~/.local/bin/bedside (and bedside-read,
# bedside-smart, bedside-vcio on Linux) and its user service restarted. Remote
# operations reuse one multiplexed SSH ControlMaster connection per host,
# compare binary checksums before streaming only changed files in a single
# tar|ssh stream, and poll `bedside status` for readiness instead of sleeping.
# An unchanged helper is left in place, keeping its file capabilities (the
# capability belongs to the file); a changed one that had it gets it back
# through `sudo -n` or an active sudo-session there, else the command to run
# is printed. On macOS the root helper's copy is updated the same way.
set -eu
here=$(cd "$(dirname "$0")/.." && pwd)
build=1
fast=
while [ $# -gt 0 ]; do
  case $1 in
    --no-build) build= ;;
    --fast) fast=1 ;;
    -h|--help) sed -n '2,21p' "$0"; exit 0 ;;
    --) shift; break ;;
    -*) echo "deploy.sh: unknown option $1" >&2; exit 2 ;;
    *) break ;;
  esac
  shift
done
if [ $# -eq 0 ]; then
  sed -n '2,21p' "$0" >&2
  exit 2
fi

if [ -n "$fast" ]; then
  profile_dir=release-fast
  cargo_profile_args="--profile release-fast"
else
  profile_dir=release
  cargo_profile_args="--release"
fi

image=bedside-build:bookworm
out=$here/target/docker
linux_bin() { echo "$out/$1/$profile_dir"; }

ctl_dir=
cleanup() {
  if [ -n "${ctl_dir:-}" ] && [ -d "$ctl_dir" ]; then
    for s in "$ctl_dir"/*; do
      [ -S "$s" ] || continue
      ssh -o BatchMode=yes -S "$s" -O exit _ > /dev/null 2>&1 || true
    done
    rm -rf -- "$ctl_dir"
  fi
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

has_remote=
for h in "$@"; do
  if [ "$h" != local ]; then
    has_remote=1
    break
  fi
done
if [ -n "$has_remote" ]; then
  ctl_dir=$(mktemp -d "${TMPDIR:-/tmp}/bedside-deploy.XXXXXX")
fi

ssh_run() {
  ssh -o BatchMode=yes -o ControlMaster=auto -o "ControlPath=$ctl_dir/%C" -o ControlPersist=60 "$@"
}

file_hash() {
  if command -v sha256sum > /dev/null 2>&1; then
    printf 'sha256:%s\n' "$(sha256sum "$1" | awk '{print $1}')"
  elif command -v shasum > /dev/null 2>&1; then
    printf 'sha256:%s\n' "$(shasum -a 256 "$1" | awk '{print $1}')"
  else
    printf 'cksum:%s\n' "$(cksum "$1" | awk '{print $1 ":" $2}')"
  fi
}

tab=$(printf '\t')
nl='
'
need_linux_x86_64=
need_linux_aarch64=
host_sys_map=
for h in "$@"; do
  [ "$h" = local ] && continue
  sys=$(ssh_run "$h" 'uname -sm')
  host_sys_map="${host_sys_map}${h}${tab}${sys}${nl}"
  case $sys in
    "Linux x86_64") need_linux_x86_64=1 ;;
    "Linux aarch64") need_linux_aarch64=1 ;;
  esac
done

lookup_map() {
  target_k=$1
  printf '%s\n' "$2" | while IFS="$tab" read -r mk mv; do
    if [ "$mk" = "$target_k" ]; then
      printf '%s\n' "$mv"
      break
    fi
  done
}

built_linux=
built_mac=
build_linux() {
  [ -n "$build" ] && [ -z "$built_linux" ] || return 0
  targets=
  arches=
  if [ -n "$need_linux_x86_64" ]; then
    targets="$targets --target x86_64-unknown-linux-gnu"
    arches="x86_64"
  fi
  if [ -n "$need_linux_aarch64" ]; then
    targets="$targets --target aarch64-unknown-linux-gnu"
    arches="${arches:+$arches and }aarch64"
  fi
  [ -n "$targets" ] || return 0
  built_linux=1
  if ! docker image inspect "$image" > /dev/null 2>&1; then
    echo "building the $image image (once)"
    docker build -q -t "$image" - <<'EOF'
FROM rust:slim-bookworm
RUN apt-get update && apt-get install -y --no-install-recommends gcc-x86-64-linux-gnu libc6-dev-amd64-cross gcc-aarch64-linux-gnu libc6-dev-arm64-cross \
 && rm -rf /var/lib/apt/lists/* \
 && rustup target add x86_64-unknown-linux-gnu aarch64-unknown-linux-gnu
ENV CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_LINKER=x86_64-linux-gnu-gcc \
    CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_LINKER=aarch64-linux-gnu-gcc
EOF
  fi
  echo "building Linux $arches ($profile_dir)"
  # the container has no git: tell its build script what this checkout is
  # (a dev build, and its branch or commit) unless HEAD is the release tag
  version=$(sed -n 's/^version = "\(.*\)"/\1/p' "$here/Cargo.toml" | head -1)
  # no git or no checkout (a source archive): a release, as build.rs says
  buildenv="-e BEDSIDE_BUILD=release"
  if label=$(git -C "$here" symbolic-ref --short -q HEAD 2>/dev/null || git -C "$here" rev-parse --short HEAD 2>/dev/null) \
    && ! git -C "$here" tag --points-at HEAD 2>/dev/null | grep -qxF "v$version"; then
    buildenv="-e BEDSIDE_BUILD=dev -e BEDSIDE_BUILD_LABEL=$label -e BEDSIDE_BUILD_SHA=$(git -C "$here" rev-parse --short HEAD) -e BEDSIDE_BUILD_TIME=$(git -C "$here" log -1 --format=%ct)"
  fi
  # mounted by itself: `target` may be a link to a place outside the checkout
  mkdir -p "$out"
  # shellcheck disable=SC2086 # $buildenv is several words on purpose
  docker run --rm -v "$here:/src" -v "$(cd "$out" && pwd -P):/out" -v bedside-cargo-registry:/usr/local/cargo/registry $buildenv \
    -w /src -e CARGO_TARGET_DIR=/out -e CARGO_BUILD_BUILD_DIR=/out/build "$image" \
    sh -c "cargo build -q --locked $cargo_profile_args$targets"
}

for h in "$@"; do
  echo "== $h"
  if [ "$h" = local ]; then
    if [ -n "$fast" ]; then
      "$here/install.sh" --fast --service
    else
      "$here/install.sh" --service
    fi
    continue
  fi
  sys=$(lookup_map "$h" "$host_sys_map")
  case $sys in
    "Linux x86_64") build_linux; dir=$(linux_bin x86_64-unknown-linux-gnu); files="bedside bedside-read bedside-smart bedside-vcio" ;;
    "Linux aarch64") build_linux; dir=$(linux_bin aarch64-unknown-linux-gnu); files="bedside bedside-read bedside-smart bedside-vcio" ;;
    Darwin*)
      if [ -n "$build" ] && [ -z "$built_mac" ]; then
        built_mac=1
        # shellcheck disable=SC2086 # $cargo_profile_args is 1 or 2 words
        (cd "$here" && cargo build -q --locked $cargo_profile_args --bin bedside)
      fi
      case ${CARGO_TARGET_DIR:-} in
        "") dir=$here/target/$profile_dir ;;
        /*) dir=$CARGO_TARGET_DIR/$profile_dir ;;
        *) dir=$here/$CARGO_TARGET_DIR/$profile_dir ;;
      esac
      files=bedside ;;
    *) echo "  skipped: no build for $sys"; continue ;;
  esac
  for f in $files; do
    [ -x "$dir/$f" ] || { echo "  missing $dir/$f (run without --no-build)"; exit 1; }
  done
  # shellcheck disable=SC2086 # $files is space-separated binary basenames
  remote_hashes=$(ssh_run "$h" sh -s -- $files <<'HASH_EOF'
set -eu
mkdir -p "$HOME/.local/bin"
cd "$HOME/.local/bin"
for f in "$@"; do
  [ -f "$f" ] || continue
  if command -v sha256sum > /dev/null 2>&1; then
    printf '%s\tsha256:%s\n' "$f" "$(sha256sum "$f" | awk '{print $1}')"
  elif command -v shasum > /dev/null 2>&1; then
    printf '%s\tsha256:%s\n' "$f" "$(shasum -a 256 "$f" | awk '{print $1}')"
  else
    printf '%s\tcksum:%s\n' "$f" "$(cksum "$f" | awk '{print $1 ":" $2}')"
  fi
done
HASH_EOF
)
  to_send=
  skipped=
  for f in $files; do
    local_h=$(file_hash "$dir/$f")
    remote_h=$(lookup_map "$f" "$remote_hashes")
    if [ -n "$remote_h" ] && [ "$local_h" = "$remote_h" ]; then
      skipped="${skipped:+$skipped }$f"
    else
      to_send="${to_send:+$to_send }$f"
    fi
  done
  if [ -n "$skipped" ]; then
    echo "  unchanged: $skipped"
  fi
  if [ -n "$to_send" ]; then
    echo "  copying: $to_send"
    # shellcheck disable=SC2086 # $to_send is space-separated binary basenames
    COPYFILE_DISABLE=1 tar -cf - -C "$dir" $to_send \
      | ssh_run "$h" 'sh -c '\''d="$HOME/.local/bin/.deploy.$$"; (set -eu; mkdir -p "$d"; tar -xf - -C "$d"; for f in "$d"/*; do [ -f "$f" ] || continue; chmod 0755 "$f"; mv -f "$f" "$HOME/.local/bin/$(basename "$f").new"; done); rc=$?; rm -rf -- "$d"; exit "$rc"'\'''
  fi
  ssh_run "$h" sh -s <<'EOF'
set -eu
cd ~/.local/bin
# root without a password prompt: sudo -n, or an active sudo-session
as_root() {
  sudo -n "$@" 2> /dev/null && return 0
  command -v sudo-session > /dev/null && sudo-session status > /dev/null 2>&1 && sudo-session run -- "$@"
}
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
restore_helper() {
  hname=$1
  cap_name=$2
  label=$3
  if [ -f "$hname.new" ] && [ -e "$hname" ] && cmp -s "$hname.new" "$hname"; then
    rm -f "$hname.new"
  fi
  had=
  had_partial=
  if [ -f "$hname.new" ] && [ -e "$hname" ] && command -v getcap > /dev/null; then
    if has_all_caps "$hname" "$cap_name"; then
      had=1
    elif [ -n "$(getcap "$hname" 2> /dev/null)" ]; then
      had_partial=1
    fi
  fi
  if [ -f "$hname.new" ]; then
    chmod 0755 "$hname.new" && mv -f "$hname.new" "$hname"
  fi
  if [ -n "$had" ]; then
    if as_root setcap "$cap_name=ep" "$HOME/.local/bin/$hname"; then
      echo "  $hname: capability restored"
    else
      echo "  $hname: for $label run there: sudo setcap \"$cap_name=ep\" \"$HOME/.local/bin/$hname\""
    fi
  elif [ -n "$had_partial" ]; then
    echo "  $hname: updated with new capabilities required; for $label run there: sudo setcap \"$cap_name=ep\" \"$HOME/.local/bin/$hname\""
  fi
}
migrated_read=
for old in bedside-rapl bedside-qcom; do
  if [ -e "$old" ]; then
    if command -v getcap > /dev/null && has_all_caps "$old" cap_dac_read_search; then
      migrated_read=1
    fi
    rm -f "$old"
    echo "  removed obsolete $old (replaced by bedside-read)"
  fi
done
restore_helper bedside-read cap_dac_read_search "read-only counters (RAPL, Qualcomm)"
if [ -n "$migrated_read" ] && ! { command -v getcap > /dev/null && has_all_caps bedside-read cap_dac_read_search; }; then
  if as_root setcap cap_dac_read_search=ep "$HOME/.local/bin/bedside-read"; then
    echo "  bedside-read: capability migrated"
  else
    echo "  bedside-read: migrate capability there: sudo setcap cap_dac_read_search=ep \"$HOME/.local/bin/bedside-read\""
  fi
fi
restore_helper bedside-smart cap_dac_read_search,cap_sys_rawio,cap_sys_admin "drive SMART"
restore_helper bedside-vcio cap_dac_override "Raspberry Pi VideoCore voltage/PMIC"
if [ -f bedside.new ]; then
  chmod 0755 bedside.new && mv -f bedside.new bedside
fi
./bedside service enable > /dev/null
helper=/Library/LaunchDaemons/com.theontho.bedside-helper.plist
copy=/Library/PrivilegedHelperTools/bedside
if [ -f "$helper" ]; then
  if ! grep -qF "<string>$copy</string>" "$helper"; then
    echo "  the root helper must run from a root-owned copy now: see INSTALL.md"
  elif as_root install -o root -g wheel -m 755 "$HOME/.local/bin/bedside" "$copy" && as_root launchctl kickstart -k system/com.theontho.bedside-helper > /dev/null; then
    echo "  root helper updated"
  else
    echo "  root helper still runs the old binary: sudo install -o root -g wheel -m 755 ~/.local/bin/bedside $copy && sudo launchctl kickstart -k system/com.theontho.bedside-helper"
  fi
fi
status_out=
i=0
while [ "$i" -lt 50 ]; do
  if status_out=$(./bedside status 2> /dev/null); then
    break
  fi
  i=$((i + 1))
  sleep 0.1 2> /dev/null || sleep 1
done
note=$(printf '%s\n' "$status_out" | grep -E '^  (rapl|note.rapl|qcom|note.qcom)=' | sed 's/^ *//' | head -1 || true)
echo "  $(./bedside --version) · $note"
EOF
done

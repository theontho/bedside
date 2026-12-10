#!/bin/sh
# Build bedside once per architecture and install it on your machines.
#
#   tools/deploy.sh [--no-build] HOST...
#
# HOST is an ssh destination (user@host), or `local` for this machine (which
# runs ./install.sh --service). Linux binaries for x86_64 and aarch64 are
# built in one Docker container here (Debian bookworm, glibc 2.36, so they
# run on any distribution with glibc 2.36 or newer); a macOS host other than
# this one is built for on this Mac. Each host gets ~/.local/bin/bedside (and
# bedside-rapl on Linux) and its user service restarted. A bedside-rapl that
# had cap_dac_read_search gets it back (the capability belongs to the file):
# through `sudo -n` or an active sudo-session there, else the command to run
# is printed.
set -eu
here=$(cd "$(dirname "$0")/.." && pwd)
build=1
if [ "${1:-}" = --no-build ]; then
  build=
  shift
fi
case ${1:-} in
  ''|-h|--help) sed -n '2,15p' "$0"; exit 2 ;;
esac

image=bedside-build:bookworm
out=$here/target/docker
linux_bin() { echo "$out/$1/release"; }

if [ -n "$build" ]; then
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
  echo "building Linux x86_64 and aarch64"
  docker run --rm -v "$here:/src" -v bedside-cargo-registry:/usr/local/cargo/registry \
    -w /src -e CARGO_TARGET_DIR=/src/target/docker -e CARGO_BUILD_BUILD_DIR=/src/target/docker/build "$image" \
    sh -c 'cargo build -q --locked --release --target x86_64-unknown-linux-gnu --target aarch64-unknown-linux-gnu'
fi

for h in "$@"; do
  echo "== $h"
  if [ "$h" = local ]; then
    "$here/install.sh" --service
    continue
  fi
  sys=$(ssh -o BatchMode=yes "$h" 'uname -sm')
  case $sys in
    "Linux x86_64") dir=$(linux_bin x86_64-unknown-linux-gnu); files="bedside bedside-rapl" ;;
    "Linux aarch64") dir=$(linux_bin aarch64-unknown-linux-gnu); files="bedside bedside-rapl" ;;
    Darwin*)
      [ -n "$build" ] && (cd "$here" && cargo build -q --locked --release)
      dir=$here/target/release
      files=bedside ;;
    *) echo "  skipped: no build for $sys"; continue ;;
  esac
  for f in $files; do
    [ -x "$dir/$f" ] || { echo "  missing $dir/$f (run without --no-build)"; exit 1; }
  done
  ssh -o BatchMode=yes "$h" 'mkdir -p ~/.local/bin'
  for f in $files; do
    scp -q "$dir/$f" "$h:.local/bin/$f.new"
  done
  ssh -o BatchMode=yes "$h" sh -s <<'EOF'
set -eu
cd ~/.local/bin
cap=
if [ -f bedside-rapl.new ] && [ -e bedside-rapl ] && command -v getcap > /dev/null && getcap bedside-rapl | grep -q cap_dac_read_search; then
  cap=1
fi
for f in bedside bedside-rapl; do
  [ -f "$f.new" ] && chmod 0755 "$f.new" && mv -f "$f.new" "$f"
done
if [ -n "$cap" ]; then
  set_cap="setcap cap_dac_read_search=ep $HOME/.local/bin/bedside-rapl"
  if sudo -n $set_cap 2> /dev/null; then
    echo "  bedside-rapl: capability restored"
  elif command -v sudo-session > /dev/null && sudo-session status > /dev/null 2>&1 && sudo-session run -- $set_cap; then
    echo "  bedside-rapl: capability restored (sudo-session)"
  else
    echo "  bedside-rapl: run 'sudo $set_cap' there for CPU power"
  fi
fi
./bedside service enable > /dev/null
sleep 2
echo "  $(./bedside --version) · $(./bedside status 2> /dev/null | grep -E '^  (rapl|note.rapl)=' | sed 's/^ *//' | head -1)"
EOF
done

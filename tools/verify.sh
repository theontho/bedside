#!/bin/sh
# One-shot local or remote verification for bedside (always dev/test profile).
#
#   ./tools/verify.sh [--features] [--targets]
#                     [--remote HOST [--remote-dir DIR] [--remote-target-dir DIR]]
#
# Default checks:
#   - cargo fmt --all -- --check
#   - python3 tools/check-links.py
#   - python3 tools/check-features.py
#   - cargo clippy --locked --workspace --all-targets -- -D warnings
#   - cargo test --locked --workspace
#
# Options:
#   --features               Also run the 7 CI feature-combo clippy checks
#                            (--no-deps --bin bedside --tests),
#                            bedside-client --no-default-features clippy,
#                            and rustdoc with RUSTDOCFLAGS="-D warnings".
#   --targets                Run clippy for any installed cross targets
#                            (aarch64-apple-darwin, x86_64-pc-windows-msvc,
#                            x86_64-unknown-linux-gnu) via rustup; skips
#                            missing targets cleanly with a note.
#   --remote HOST            Sync checkout (excluding .git/ and target/) via
#                            one rsync and run verify.sh in one SSH session
#                            reusing a persistent CARGO_TARGET_DIR.
#   --remote-dir DIR         Remote source mirror directory
#                            (default: ~/.cache/bedside-verify).
#   --remote-target-dir DIR  Remote persistent CARGO_TARGET_DIR
#                            (default: ~/src/bedside/target).
#   -h, --help               Show this help text and exit.
set -eu

here=$(cd "$(dirname "$0")/.." && pwd)

usage() {
  sed -n '2,30p' "$0" | sed 's/^# \{0,1\}//'
}

with_features=
with_targets=
remote_host=
remote_dir=
remote_target_dir=

while [ $# -gt 0 ]; do
  case $1 in
    --features) with_features=1 ;;
    --targets) with_targets=1 ;;
    --remote)
      [ $# -ge 2 ] || { echo "verify.sh: --remote requires HOST" >&2; exit 2; }
      remote_host=$2
      shift
      ;;
    --remote=*) remote_host=${1#--remote=} ;;
    --remote-dir)
      [ $# -ge 2 ] || { echo "verify.sh: --remote-dir requires DIR" >&2; exit 2; }
      remote_dir=$2
      shift
      ;;
    --remote-dir=*) remote_dir=${1#--remote-dir=} ;;
    --remote-target-dir)
      [ $# -ge 2 ] || { echo "verify.sh: --remote-target-dir requires DIR" >&2; exit 2; }
      remote_target_dir=$2
      shift
      ;;
    --remote-target-dir=*) remote_target_dir=${1#--remote-target-dir=} ;;
    -h|--help)
      usage
      exit 0
      ;;
    *)
      echo "verify.sh: unknown option: $1" >&2
      echo "Run './tools/verify.sh --help' for usage." >&2
      exit 2
      ;;
  esac
  shift
done

if [ -z "$remote_host" ] && { [ -n "$remote_dir" ] || [ -n "$remote_target_dir" ]; }; then
  echo "verify.sh: --remote-dir and --remote-target-dir require --remote HOST" >&2
  exit 2
fi

sh_quote() {
  printf "'%s'" "$(printf '%s' "$1" | sed "s/'/'\\\\''/g")"
}

if [ -n "$remote_host" ]; then
  command -v rsync > /dev/null 2>&1 || { echo "verify.sh: rsync is required for --remote" >&2; exit 1; }
  command -v ssh > /dev/null 2>&1 || { echo "verify.sh: ssh is required for --remote" >&2; exit 1; }

  case $remote_dir in
    "") rsync_dest=".cache/bedside-verify" ;;
    "/"|"~"|"~/"|".")
      echo "verify.sh: refusing unsafe --remote-dir: $remote_dir" >&2
      exit 2
      ;;
    "~/"*) rsync_dest=${remote_dir#~/} ;;
    *) rsync_dest=$remote_dir ;;
  esac

  total_t0=$(date +%s)
  echo "==> rsync checkout to $remote_host:$rsync_dest"
  rsync -az --delete \
    --exclude='.git/' \
    --exclude='target/' \
    --exclude='.DS_Store' \
    --rsync-path="mkdir -p -- $(sh_quote "$rsync_dest") && rsync" \
    "$here/" "$remote_host:$rsync_dest/"

  echo "==> remote verify on $remote_host"
  ssh -o BatchMode=yes "$remote_host" \
    "sh -s -- $(sh_quote "$remote_dir") $(sh_quote "$remote_target_dir") $(sh_quote "$with_features") $(sh_quote "$with_targets")" <<'REMOTE_EOF'
set -eu
rdir=$1
rtarget=$2
rfeat=$3
rtarg=$4

case $rdir in
  "") rdir="$HOME/.cache/bedside-verify" ;;
  "~/"*) rdir="$HOME/${rdir#"~/"}" ;;
esac
case $rtarget in
  "") rtarget="$HOME/src/bedside/target" ;;
  "~") rtarget="$HOME" ;;
  "~/"*) rtarget="$HOME/${rtarget#"~/"}" ;;
esac

for p in "$HOME/.cargo/bin" /opt/homebrew/bin /usr/local/bin; do
  if [ -d "$p" ]; then
    case ":$PATH:" in
      *":$p:"*) ;;
      *) PATH="$p:$PATH" ;;
    esac
  fi
done
export PATH

mkdir -p "$rtarget"
export CARGO_TARGET_DIR="$rtarget"
cd "$rdir"

set --
if [ -n "$rfeat" ]; then
  set -- "$@" --features
fi
if [ -n "$rtarg" ]; then
  set -- "$@" --targets
fi
exec ./tools/verify.sh "$@"
REMOTE_EOF
  echo "verify.sh: remote verification on $remote_host passed ($(( $(date +%s) - total_t0 ))s)"
  exit 0
fi

cd "$here"
total_t0=$(date +%s)

run_step() {
  label=$1
  shift
  step_t0=$(date +%s)
  echo "==> $label"
  "$@"
  step_dt=$(( $(date +%s) - step_t0 ))
  echo "    ok (${step_dt}s)"
}

run_step "cargo fmt --all -- --check" cargo fmt --all -- --check
run_step "tools/check-links.py" python3 tools/check-links.py
run_step "tools/check-features.py" python3 tools/check-features.py
run_step "clippy (workspace)" cargo clippy --locked --workspace --all-targets -- -D warnings
run_step "test (workspace)" cargo test --locked --workspace

if [ -n "$with_features" ]; then
  run_step "clippy (bedside: none)" cargo clippy --locked -p bedside --no-deps --bin bedside --tests --no-default-features -- -D warnings
  run_step "clippy (bedside: tui)" cargo clippy --locked -p bedside --no-deps --bin bedside --tests --no-default-features --features tui -- -D warnings
  run_step "clippy (bedside: storage)" cargo clippy --locked -p bedside --no-deps --bin bedside --tests --no-default-features --features storage -- -D warnings
  run_step "clippy (bedside: collector)" cargo clippy --locked -p bedside --no-deps --bin bedside --tests --no-default-features --features collector -- -D warnings
  run_step "clippy (bedside: net)" cargo clippy --locked -p bedside --no-deps --bin bedside --tests --no-default-features --features net -- -D warnings
  run_step "clippy (bedside: tui,net)" cargo clippy --locked -p bedside --no-deps --bin bedside --tests --no-default-features --features tui,net -- -D warnings
  run_step "clippy (bedside: storage,net)" cargo clippy --locked -p bedside --no-deps --bin bedside --tests --no-default-features --features storage,net -- -D warnings
  run_step "clippy (bedside-client: no-default-features)" cargo clippy --locked -p bedside-client --all-targets --no-default-features -- -D warnings
  run_step "doc (bedside-proto, bedside-client)" env RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps -p bedside-proto -p bedside-client
fi

if [ -n "$with_targets" ]; then
  if ! command -v rustup > /dev/null 2>&1; then
    echo "note: rustup not found; skipping cross-target clippy checks"
  else
    host_target=$(rustc -vV 2> /dev/null | sed -n 's/^host: //p' || true)
    installed=$(rustup target list --installed 2> /dev/null || true)
    for t in aarch64-apple-darwin x86_64-pc-windows-msvc x86_64-unknown-linux-gnu; do
      if [ "$t" = "$host_target" ]; then
        echo "note: target $t is the host target (already checked); skipping"
      elif printf '%s\n' "$installed" | grep -qxF "$t"; then
        run_step "clippy (target $t)" cargo clippy --locked --workspace --all-targets --target "$t" -- -D warnings
      else
        echo "note: target $t not installed; skipping (install with: rustup target add $t)"
      fi
    done
  fi
fi

echo "verify.sh: all checks passed ($(( $(date +%s) - total_t0 ))s)"

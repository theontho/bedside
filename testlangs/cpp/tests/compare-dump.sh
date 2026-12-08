#!/usr/bin/env bash
# Compare TUI --dump output of vitals-cpp with the Zig reference, byte for
# byte, against the same daemon at the same moment.
#
#   tests/compare-dump.sh ZIG_BIN CPP_BIN [OUT_DIR]
#
# Both binaries run in parallel for each case (so they see the same live
# frames); a case that differs is retried up to RETRIES times, because a
# sample or the clock can tick between the two runs. Prints SAME / DIFF per
# case and keeps the last differing pair under OUT_DIR.
#
# Environment:
#   SIZES     sizes to sweep (default: a wide spread incl. degenerate ones)
#   MODES     "|"-separated argument sets (default: every view and mode)
#   ANSI      1 to also compare --dump-ansi for every mode at a few sizes
#   ARGS      extra arguments for both (e.g. "--config /path/config.toml")
#   RETRIES   attempts per case (default 4)
#   JOBS      cases run concurrently (default 2)
set -u
ZIG=${1:?usage: compare-dump.sh ZIG_BIN CPP_BIN [OUT_DIR]}
CPP=${2:?usage: compare-dump.sh ZIG_BIN CPP_BIN [OUT_DIR]}
OUT=${3:-$(mktemp -d "${TMPDIR:-/tmp}/compare-dump.XXXXXX")}
mkdir -p "$OUT"
SIZES=${SIZES:-"1x1 10x3 20x5 30x8 39x12 39x20 40x12 60x20 80x24 100x30 120x5 120x40 160x50 200x60 250x70"}
MODES=${MODES:-"btop|--style classic|--fleet|--jobs|--privacy 1|--privacy 2|--style classic --privacy 2|--zoom 1|--zoom 2|--zoom 3|--zoom 4|--style classic --zoom 2|--jobs --style classic"}
ANSI=${ANSI:-0}
ARGS=${ARGS:-}
RETRIES=${RETRIES:-4}
JOBS=${JOBS:-2}

run_case() { # name flag size modeargs
    local name=$1 flag=$2 size=$3 mode=$4 try z c
    [ "$mode" = btop ] && mode=""
    for try in $(seq 1 "$RETRIES"); do
        z="$OUT/$name.zig" c="$OUT/$name.cpp"
        # shellcheck disable=SC2086
        "$ZIG" $ARGS $flag "$size" $mode >"$z" 2>"$z.err" &
        local zp=$!
        # shellcheck disable=SC2086
        "$CPP" $ARGS $flag "$size" $mode >"$c" 2>"$c.err"
        wait "$zp"
        if cmp -s "$z" "$c" && cmp -s "$z.err" "$c.err"; then
            [ "$try" -gt 1 ] && echo "SAME  $name (try $try)" || echo "SAME  $name"
            rm -f "$z" "$c" "$z.err" "$c.err"
            return 0
        fi
    done
    echo "DIFF  $name  (diff $z $c)"
    return 1
}

pids=()
for mode in $(echo "$MODES" | tr '|' '\n' | sed 's/ /~/g'); do
    m=${mode//\~/ }
    for size in $SIZES; do
        name="$(echo "${m:-btop}" | tr -d '-' | tr ' ' '_')-$size"
        run_case "$name" --dump "$size" "$m" &
        pids+=($!)
        if [ "${#pids[@]}" -ge "$JOBS" ]; then
            wait "${pids[0]}"
            pids=("${pids[@]:1}")
        fi
    done
    if [ "$ANSI" = 1 ]; then
        for size in 40x12 120x40; do
            name="ansi-$(echo "${m:-btop}" | tr -d '-' | tr ' ' '_')-$size"
            run_case "$name" --dump-ansi "$size" "$m" &
            pids+=($!)
            if [ "${#pids[@]}" -ge "$JOBS" ]; then
                wait "${pids[0]}"
                pids=("${pids[@]:1}")
            fi
        done
    fi
done
wait
echo "outputs: $OUT"

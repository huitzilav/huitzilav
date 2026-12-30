#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# Times every input of a corpus with a normal (uninstrumented) build and lists the slowest.
# Usage: slowest.sh <program> <directory> [count]
# Build the programs with: cargo +nightly build --release --bin <target>   (in fuzz/)
set -euo pipefail

program=$1 dir=$2 count=${3:-5}
[[ $program == */* ]] || program=./$program
log=$(mktemp)
trap 'rm -f "$log"' EXIT

total=$(find "$dir" -type f | wc -l)
# libFuzzer runs each named file once and prints "Executed <file> in <n> ms".
status=0
# -r: without a file the program would start to fuzz instead.
find "$dir" -type f -print0 | xargs -0 -r "$program" > "$log" 2>&1 || status=$?

awk -v total="$total" -v name="$(basename "$program")" '
    /^Executed .* in [0-9]+ ms$/ { n++; ms = $(NF - 1); sum += ms; if (ms >= 100) slow++ }
    END { printf "%s: %d of %d inputs, %.1f s in all, %d took 100 ms or more\n", name, n, total, sum / 1000, slow }
' "$log"
awk '/^Executed .* in [0-9]+ ms$/ { print $(NF - 1), $2 }' "$log" | sort -rn > "$log.sorted"
trap 'rm -f "$log" "$log.sorted"' EXIT
awk -v count="$count" 'NR <= count' "$log.sorted" | while read -r ms file; do
    printf '%6d ms  %7d bytes  %s\n' "$ms" "$(stat -c %s "$file")" "$(basename "$file")"
done
if ((status != 0)); then
    echo "STOPPED EARLY (exit $status), last lines:"
    tail -n 5 "$log"
    exit 1
fi

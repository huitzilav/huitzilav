#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# One line per fuzzer: is it running, did it finish loading, how often did it restart, what did it find.
# Usage: status.sh <directory with logs/<target>.log and <target>/{corpus,artifacts}>
# A unit named huitzil-fuzz-<target> is looked up in systemd when there is one.
set -euo pipefail

dir=$1
found() { find "$dir/$1/artifacts" -type f -name "$2-*" 2> /dev/null | wc -l; }

printf '%-10s %-9s %6s %6s %10s %7s %7s %9s  %s\n' \
    target unit starts loaded runs/start cov corpus "new input" "crash/oom/leak/timeout/slow"
for log in "$dir"/logs/*.log; do
    t=$(basename "$log" .log)
    [[ -d $dir/$t ]] || continue
    unit=$(systemctl is-active "huitzil-fuzz-$t" 2> /dev/null || true)
    # The counts of the last start only matter once it printed INITED.
    read -r starts loaded last runs cov < <(awk '
        /^INFO: seed corpus:/ { starts++; last = 0; runs = 0 }
        /INITED/ { loaded++; last = 1 }
        /^#[0-9]+/ { runs = substr($1, 2); for (i = 2; i < NF; i++) if ($i == "cov:") cov = $(i + 1) }
        END { print starts + 0, loaded + 0, last + 0, runs + 0, cov + 0 }' "$log")
    newest=$(find "$dir/$t/corpus" -type f -printf '%T@\n' | sort -rn | awk 'NR == 1 { print int($1) }')
    age=never
    [[ -n $newest ]] && age="$((($(date +%s) - newest) / 60)) min"
    printf '%-10s %-9s %6d %6d %10d %7d %7d %9s  %d/%d/%d/%d/%d\n' "$t" "${unit:-none}" "$starts" "$loaded" \
        "$runs" "$cov" "$(find "$dir/$t/corpus" -type f | wc -l)" "$age" \
        "$(found "$t" crash)" "$(found "$t" oom)" "$(found "$t" leak)" "$(found "$t" timeout)" "$(found "$t" slow-unit)"
    if ((last == 0)); then
        echo "  WARNING $t: the last start has not finished loading the corpus"
    fi
    if ((starts - loaded >= 3)); then
        echo "  WARNING $t: $((starts - loaded)) of $starts starts stopped before fuzzing anything"
    fi
done

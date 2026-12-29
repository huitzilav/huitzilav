#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""sum.py <results.jsonl>...: medians for each film and side, different landings, and failed runs."""
import json
import statistics
import sys
from collections import defaultdict

NET_VALUES = {
    "one_second_ms": "one second more (ms)",
    "late_ms": "latest picture (ms)",
    "play_cpu_ms": "playback CPU (ms)",
    "peak_memory_mib": "peak memory (MiB)",
}
LOCAL_VALUES = {"wall_ms": "time (ms)", "cpu_ms": "CPU (ms)", "peak_memory_mib": "peak memory (MiB)"}


def read_runs(paths):
    for path in paths:
        with open(path) as lines:
            yield from (json.loads(line) for line in lines)


def group_of(run):
    if run["kind"] == "local":
        return f"{run['film']}, local file"
    return (f"{run['film']}, {run['protocol']}, {run['delay_ms']} ms one way, {run['rate_mbit']} Mbit/s, "
            f"queue {run['queue']}")


def values_of(run):
    """Pairs of a row's name and a value."""
    if run["kind"] == "local":
        for key, name in LOCAL_VALUES.items():
            yield name, run[key]
        return
    start = "resume" if run["start_s"] > 0 else "start"
    yield f"{start} (ms)", run["first_ms"]
    for skip in run["skips_ms"]:
        yield "skip (ms)", skip
    for key, name in NET_VALUES.items():
        # 0 when the run ended before that second was read.
        if key != "one_second_ms" or run[key] > 0:
            yield f"{start}, {name}", run[key]


def check_of(run):
    """What was read, and the result that has to be the same on all sides."""
    if run["kind"] == "local":
        return "packets and bytes", (run["packets"], run["bytes"])
    places = f"start {run['start_s']:g} s, skips to {run['skips_s']}"
    return places, (run["landed_ms"], *run["skips_landed_ms"])


def print_table(rows, sides):
    print((" " * 32 + "".join(f"{side:<30}" for side in sides)).rstrip())
    for name, by_side in rows.items():
        cells = []
        for side in sides:
            values = by_side.get(side)
            cells.append(f"{statistics.median(values):.0f} ({min(values):.0f} to {max(values):.0f}, n={len(values)})"
                         if values else "")
        print(f"  {name:<30}" + "".join(f"{cell:<30}" for cell in cells).rstrip())


def main():
    if len(sys.argv) < 2:
        sys.exit(__doc__)
    tables = defaultdict(lambda: defaultdict(lambda: defaultdict(list)))
    checks = defaultdict(lambda: defaultdict(set))
    failed = []
    for run in read_runs(sys.argv[1:]):
        if "error" in run:
            failed.append(run)
            continue
        group = group_of(run)
        for name, value in values_of(run):
            tables[group][name][run["side"]].append(value)
        what, result = check_of(run)
        checks[group, what][result].add(run["side"])

    for group, rows in tables.items():
        print(group)
        print_table(rows, sorted({side for row in rows.values() for side in row}, reverse=True))
        print()
    different = {key: results for key, results in checks.items() if len(results) > 1}
    print(f"different landings or packets: {len(different)} of {len(checks)}")
    for (group, what), results in different.items():
        print(f"  {group}, {what}")
        for result, sides in results.items():
            print(f"    {', '.join(sorted(sides))}: {result}")
    print(f"failed runs: {len(failed)}")
    for run in failed:
        print(" ", json.dumps(run))


if __name__ == "__main__":
    main()

#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""run.py [--no-seeks] <work-dir> <compare-bin> <side>: full-read instructions, peak RSS, and multi-seek matrix."""
import json
import os
import re
import statistics
import subprocess
import sys

CONTAINERS = ("mkv", "mp4", "fmp4", "ts", "avi")
SEEK_POINTS = ("10", "30", "60", "90", "110", "20", "80", "50")


def split_clip_name(name: str) -> tuple[str, str] | None:
    if name in ("a.wav", "v.mkv"):
        return None
    if name.endswith(".fmp4.mp4"):
        return name[: -len(".fmp4.mp4")], "fmp4"
    for c in ("mkv", "mp4", "ts", "avi"):
        if name.endswith(f".{c}"):
            return name[: -(len(c) + 1)], c
    return None


def perf_run(args: list[str]) -> tuple[int, dict]:
    p = subprocess.run(
        ["perf", "stat", "-x,", "-e", "instructions:u", *args],
        capture_output=True,
        text=True,
        check=False,
    )
    m = re.search(r"^(\d+),,instructions:u", p.stderr, re.M)
    if not m:
        raise RuntimeError(f"perf stat failed for {' '.join(args)}:\n{p.stderr}")
    insns = int(m.group(1))
    rec: dict = {}
    for line in p.stdout.splitlines():
        if line.startswith("{"):
            rec |= json.loads(line)
    return insns, rec


def main() -> int:
    argv = sys.argv[1:]
    do_seeks = True
    if argv and argv[0] == "--no-seeks":
        do_seeks = False
        argv = argv[1:]
    if len(argv) != 3:
        print(f"usage: {sys.argv[0]} [--no-seeks] <work-dir> <compare-bin> <side>", file=sys.stderr)
        return 2
    work, exe, side = argv

    clips: list[tuple[str, str, str]] = []
    for name in sorted(os.listdir(work)):
        parsed = split_clip_name(name)
        if parsed:
            clips.append((parsed[0], parsed[1], os.path.join(work, name)))

    full_table: dict[tuple[str, str], tuple[float, float, float]] = {}
    seek_table: dict[tuple[str, str], tuple[float, float, float]] = {}
    codecs = sorted({codec for codec, _, _ in clips})
    present = [c for c in CONTAINERS if any(cc == c for _, cc, _ in clips)]

    for codec, container, path in clips:
        try:
            insns, rec = perf_run([exe, "full", path, side])
        except RuntimeError as e:
            print(f"{codec}.{container} (full): {e}", file=sys.stderr)
            continue
        if "packets" not in rec or not rec.get("bytes"):
            print(f"{codec}.{container}: failed", file=sys.stderr)
            continue
        full_table[(codec, container)] = (
            insns / rec["bytes"],
            insns / rec["packets"],
            float(rec.get("peak_memory_mib", 0.0)),
        )

        if do_seeks:
            try:
                s_insns, s_rec = perf_run([exe, "play", path, side, "0", "0", *SEEK_POINTS])
            except RuntimeError as e:
                print(f"{codec}.{container} (seek): {e}", file=sys.stderr)
                continue
            skips = s_rec.get("skips_ms") or []
            if skips:
                seek_table[(codec, container)] = (
                    statistics.median(skips),
                    s_insns / 1e6,
                    float(s_rec.get("peak_memory_mib", 0.0)),
                )

    print("Full read: instructions/byte | instructions/pkt | peak MiB")
    print(f"{'':8}" + "".join(f"{c:>26}" for c in present))
    for codec in codecs:
        row = []
        for c in present:
            val = full_table.get((codec, c))
            if val:
                row.append(f"{val[0]:7.2f} | {val[1]:6.0f} | {val[2]:4.1f}M ")
            else:
                row.append(" " * 26)
        print(f"{codec:8}" + "".join(row))

    if do_seeks and seek_table:
        print(f"\nSeeks ({len(SEEK_POINTS)} points): median ms | M insns | peak MiB")
        print(f"{'':8}" + "".join(f"{c:>26}" for c in present))
        for codec in codecs:
            row = []
            for c in present:
                val = seek_table.get((codec, c))
                if val:
                    row.append(f"{val[0]:6.2f}ms | {val[1]:5.1f}M | {val[2]:4.1f}M ")
                else:
                    row.append(" " * 26)
            print(f"{codec:8}" + "".join(row))

    return 0


if __name__ == "__main__":
    raise SystemExit(main())

#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""run.py <work-dir> <compare-bin> <side>: user-space instructions per byte and per packet for every clip."""
import json
import os
import re
import subprocess
import sys


def run_clip(exe: str, side: str, path: str) -> tuple[int, dict]:
    p = subprocess.run(
        ["perf", "stat", "-x,", "-e", "instructions:u", exe, "full", path, side],
        capture_output=True,
        text=True,
        check=False,
    )
    m = re.search(r"^(\d+),,instructions:u", p.stderr, re.M)
    if not m:
        raise RuntimeError(f"perf stat failed for {path}:\n{p.stderr}")
    insns = int(m.group(1))
    rec: dict = {}
    for line in p.stdout.splitlines():
        if line.startswith("{"):
            rec |= json.loads(line)
    return insns, rec


def main() -> int:
    if len(sys.argv) != 4:
        print(f"usage: {sys.argv[0]} <work-dir> <compare-bin> <side>", file=sys.stderr)
        return 2
    work, exe, side = sys.argv[1:4]
    out = []
    for name in sorted(os.listdir(work)):
        if name == "a.wav" or not name.endswith((".mkv", ".mp4", ".ts")):
            continue
        insns, rec = run_clip(exe, side, os.path.join(work, name))
        if "packets" not in rec or not rec.get("bytes"):
            print(f"{name}: failed", file=sys.stderr)
            continue
        out.append((insns / rec["bytes"], name, insns / 1e6, rec["packets"], rec["bytes"] / 1e6))

    names = sorted({f.rsplit(".", 1)[0] for _, f, *_ in out})
    table = {f: (per_byte, insns_m / pkts * 1e6) for per_byte, f, insns_m, pkts, _ in out}
    print(f"{'':8}" + "".join(f"{c:>20}" for c in ("mkv", "mp4", "ts")) + "     instructions per byte | per packet")
    for n in names:
        row = []
        for c in ("mkv", "mp4", "ts"):
            key = f"{n}.{c}"
            if key in table:
                row.append(f"{table[key][0]:9.2f} | {table[key][1]:6.0f}  ")
            else:
                row.append(" " * 20)
        print(f"{n:8}" + "".join(row))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

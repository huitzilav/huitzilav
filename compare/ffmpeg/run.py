#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Runs the comparison and appends one line of JSON for each run to a file. See README.md.

run.py net <film in $WWW>...   over HTTP or HTTPS, each run in a network of its own
run.py local <file>...         every packet of a local file, as fast as possible
"""
import argparse
import json
import os
import subprocess
import sys
from pathlib import Path
from urllib.parse import quote

SERVER_SCRIPT = Path(__file__).resolve().parents[2] / "testing/servers/run.sh"
ADDRESSES = {"http": "http://localhost:8080/", "https": "https://localhost:8443/"}
SIDES = ["huitzil", "ffmpeg", "ffmpeg-keep"]
# For questions about HuitzilAV alone, see README.md.
MORE_SIDES = ["huitzil-c", "huitzil-kept", "huitzil-known", "huitzil-late"]


def programs(options):
    """Pairs of a version's name and its program. Without --versions there is one, and it has no name."""
    if not options.versions:
        return [("", program())]
    pairs = [version.partition("=")[::2] for version in options.versions]
    for name, path in pairs:
        if not name or not os.path.isfile(path):
            sys.exit(f"--versions takes name=program, and {path or name} is no program.")
    return [(name, os.path.abspath(path)) for name, path in pairs]


def program():
    path = os.environ.get("PROGRAM") or os.path.join(os.environ.get("CARGO_TARGET_DIR", ""), "compare-ffmpeg")
    if not os.path.isfile(path):
        sys.exit("Program not found. Run build.sh, and set CARGO_TARGET_DIR as for the build, or PROGRAM.")
    return os.path.abspath(path)


def run(command, timeout, environment=None):
    """Runs the program and returns its result, with the server's own count of connections and requests."""
    try:
        done = subprocess.run(command, capture_output=True, text=True, timeout=timeout, env=environment)
    except subprocess.TimeoutExpired:
        return {"error": f"no result after {timeout:.0f} s"}
    result = {}
    for line in done.stdout.splitlines():
        if line.startswith("{"):
            result.update(json.loads(line))
        elif line.startswith("server: "):
            result["server"] = line.removeprefix("server: ")
    if done.returncode != 0 or not result.keys() & {"first_ms", "wall_ms"}:
        result.setdefault("error", f"exit code {done.returncode}")
        result["messages"] = done.stderr[-500:]
    return result


def net_runs(options):
    """Every repeat goes through all films, starts and sides, so that slow changes of the machine hit all sides."""
    for name in ("WWW", "WORK", "CERT") + (("CA",) if options.protocol == "https" else ()):
        if name not in os.environ:
            sys.exit(f"{name} is not set, see testing/servers/README.md")
    # SLOWIDLE=1 keeps the kernel's usual behaviour for connections that have been idle.
    environment = {**os.environ, "SLOWIDLE": "1"}
    timeout = 60 + 2 * options.watch * (1 + len(options.skips))
    line = [options.delay, options.rate, options.queue]
    variants = [(side, name, path) for side in options.sides for name, path in programs(options)]
    for repeat in range(options.repeat):
        moved = repeat * options.move
        skips = [skip + moved for skip in options.skips]
        for film in options.films:
            for start in options.starts:
                start = start + moved if start > 0 else 0
                # The other way round every second time, so that no side always comes first.
                for side, name, path in variants[::-1] if repeat % 2 else variants:
                    about = {"kind": "net", "film": film, "protocol": options.protocol,
                             "side": f"{side} {name}".strip(),
                             "delay_ms": options.delay, "rate_mbit": options.rate, "queue": options.queue,
                             "start_s": start, "watch_s": options.watch, "skips_s": skips}
                    play = [path, "play", ADDRESSES[options.protocol] + quote(film), side, start, options.watch]
                    command = [SERVER_SCRIPT, options.server, *line, 0, *play, *skips]
                    yield about | run([str(word) for word in command], timeout, environment)


def local_runs(options):
    for file in options.films:
        # Read once, so that every run finds the file in memory.
        with open(file, "rb") as data:
            while data.read(1 << 20):
                pass
        for _ in range(options.repeat):
            for side in options.sides:
                about = {"kind": "local", "film": os.path.basename(file), "side": side}
                yield about | run([program(), "full", file, side], 600)


def parse_arguments():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    kinds = parser.add_subparsers(dest="kind", required=True)
    net = kinds.add_parser("net", formatter_class=argparse.ArgumentDefaultsHelpFormatter)
    net.add_argument("--protocol", choices=ADDRESSES, default="http")
    net.add_argument("--delay", type=int, default=25, help="one-way time of the line in ms, half the round trip")
    net.add_argument("--rate", type=int, default=100, help="speed of the line in Mbit/s")
    net.add_argument("--queue", type=int, default=1700, help="queue of the line in packets")
    net.add_argument("--starts", type=float, nargs="+", default=[0, 600], help="where to start, in s")
    net.add_argument("--watch", type=float, default=4, help="s of playback after the start and after each skip")
    net.add_argument("--skips", type=float, nargs="*", default=[3300, 1500, 5000], help="where to skip to, in s")
    net.add_argument("--move", type=float, default=97, help="each repeat moves all places but 0 on by this many s")
    net.add_argument("--server", default="nginx", help="nginx and its options, see testing/servers/README.md")
    net.add_argument("--versions", nargs="+", metavar="name=program", help="compare several builds of the program")
    local = kinds.add_parser("local", formatter_class=argparse.ArgumentDefaultsHelpFormatter)
    for kind, sides in ((net, SIDES), (local, SIDES[:2])):
        kind.add_argument("films", nargs="+", metavar="film")
        kind.add_argument("--sides", choices=sides + (MORE_SIDES if kind is net else []), nargs="+", default=sides)
        kind.add_argument("--repeat", type=int, default=3)
        kind.add_argument("--out", default="results.jsonl", help="file to append to")
    return parser.parse_args()


def summary(result):
    if "error" in result:
        return f"FAILED: {result['error']}"
    if result["kind"] == "local":
        return f"{result['wall_ms']} ms"
    return f"start {result['start_s']:g} s: first picture {result['first_ms']} ms, skips {result['skips_ms']} ms"


def main():
    options = parse_arguments()
    failed = False
    with open(options.out, "a") as out:
        for result in (net_runs if options.kind == "net" else local_runs)(options):
            print(json.dumps(result), file=out, flush=True)
            print(result["film"], result["side"], summary(result), flush=True)
            failed |= "error" in result
    sys.exit(failed)


if __name__ == "__main__":
    main()

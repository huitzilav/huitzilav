#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""Plays films with huitzil-player over slowed lines and checks the numbers. See README.md.

lines.py make            makes the test films in $WWW
lines.py play [film...]  plays them, or other films in $WWW, and prints one line for each run
"""
import argparse
import json
import os
import subprocess
import sys
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from urllib.parse import quote

HERE = Path(__file__).resolve().parent
SERVER_SCRIPT = HERE.parent / "testing/servers/run.sh"
FILMS = ["film.mkv", "film.mp4"]
SECONDS = 60
SCRIPT = "wait 5; go 40.7; wait 3; go 12.9; wait 3; skip 10; skip 10; wait 3"
# One-way time in ms and speed as a multiple of what the film needs, or in Mbit/s.
LINES = {"near": (5, "100"), "far": (60, "100"), "tight": (25, "2x")}


def setting(name):
    if name not in os.environ:
        sys.exit(f"{name} is not set, see testing/servers/README.md")
    return os.environ[name]


def make_films():
    folder = Path(setting("WWW"))
    source = ["-f", "lavfi", "-i", "testsrc2=size=1920x1080:rate=24,noise=alls=12:allf=t",
              "-f", "lavfi", "-i", "sine=frequency=440:sample_rate=48000"]
    encode = ["-t", str(SECONDS), "-c:v", "libx264", "-preset", "veryfast", "-pix_fmt", "yuv420p", "-g", "48",
              "-b:v", "7M", "-maxrate", "8M", "-bufsize", "8M", "-c:a", "aac", "-b:a", "192k", "-ac", "2"]
    ffmpeg = ["ffmpeg", "-v", "error", "-y"]
    subprocess.run([*ffmpeg, *source, *encode, folder / "film.mkv"], check=True)
    copy = ["-i", folder / "film.mkv", "-c", "copy", "-movflags", "+faststart", folder / "film.mp4"]
    subprocess.run([*ffmpeg, *copy], check=True)


def film_rate(path):
    """Mean speed of a film in Mbit/s."""
    probe = ["ffprobe", "-v", "error", "-show_entries", "format=duration", "-of", "csv=p=0", path]
    seconds = float(subprocess.run(probe, capture_output=True, text=True, check=True).stdout)
    return path.stat().st_size * 8 / seconds / 1e6


def problems(report, delay, share):
    """What missed its mark. `share` is how much of the line the film needs. The marks leave room for a busy computer."""
    found = []

    def check(name, value, mark):
        if value is None or value > mark:
            found.append(f"{name} {value if value is None else round(value, 1)} (at most {mark:.0f})")

    # A start or a skip needs a few exchanges with the server, then up to 2 s of film and its decoding.
    wait = 1000 + 20 * delay + 2000 * share
    check("first picture", report["first_picture_ms"], wait)
    for number, skip in enumerate(report["skips"], 1):
        check(f"skip {number}", skip["picture_ms"], wait)
    check("sound ran dry", report["underruns"], 0)
    check("longest gap", report["longest_gap_ms"], 250)
    check("offset", abs(report["offset_ms"]["p95"] or 0), 40)
    check("dropped", report["pictures_dropped"], report["pictures_shown"] / 50)
    check("damaged", report["damaged_pictures"] + report["damaged_packets"], 0)
    return found


def play(player, film, name, options):
    delay, speed = LINES[name]
    needed = film_rate(Path(setting("WWW")) / film)
    rate = options.rate or (float(speed[:-1]) * needed if speed.endswith("x") else float(speed))
    url = "http://localhost:8080/" + quote(film)
    # The queue holds about 200 ms, as in many home routers.
    queue = max(50, round(rate * 1e6 / 8 / 1500 * 0.2))
    command = [SERVER_SCRIPT, options.server, delay, max(1, round(rate)), queue, 0,
               player, "--hidden", "--report", "--play", options.script, url]
    result = {"film": film, "line": name, "delay_ms": delay, "rate_mbit": round(rate)}
    try:
        done = subprocess.run([str(word) for word in command], capture_output=True, text=True, timeout=120,
                              env={**os.environ, "SLOWIDLE": "1"})
    except subprocess.TimeoutExpired:
        return result | {"problems": ["no result after 120 s"]}
    for text in done.stdout.splitlines():
        if text.startswith("{"):
            result["report"] = json.loads(text)
        elif text.startswith("server: "):
            result["server"] = text.removeprefix("server: ")
    if done.returncode or "report" not in result:
        return result | {"problems": [f"exit code {done.returncode}: {done.stderr[-300:].strip()}"]}
    return result | {"problems": problems(result["report"], delay, needed / rate)}


def summary(result):
    text = f"{'FAILED' if result['problems'] else 'ok':7}{result['film']:12}{result['line']:7}"
    text += f"{2 * result['delay_ms']:4} ms {result['rate_mbit']:4} Mbit/s"
    if report := result.get("report"):
        skips = " ".join(f"{skip['picture_ms'] or 0:.0f}" for skip in report["skips"])
        text += f"  first {report['first_picture_ms'] or 0:.0f} ms, skips {skips} ms, dry {report['underruns']}, "
        text += f"dropped {report['pictures_dropped']} of {report['pictures_shown'] + report['pictures_dropped']}"
    return "\n       ".join([text, *result["problems"]])


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    kinds = parser.add_subparsers(dest="kind", required=True)
    kinds.add_parser("make")
    run = kinds.add_parser("play", formatter_class=argparse.ArgumentDefaultsHelpFormatter)
    run.add_argument("films", nargs="*", default=FILMS, metavar="film")
    run.add_argument("--lines", choices=LINES, nargs="+", default=list(LINES))
    run.add_argument("--script", default=SCRIPT, help="what the player does, see README.md")
    run.add_argument("--rate", type=float, help="speed of every line in Mbit/s")
    run.add_argument("--server", default="nginx", help="nginx and its options, see testing/servers/README.md")
    run.add_argument("--jobs", type=int, default=3, help="runs at the same time")
    run.add_argument("--out", help="file for the full reports, one line of JSON each")
    options = parser.parse_args()
    if options.kind == "make":
        return make_films()
    for name in ("WWW", "WORK", "CERT"):
        setting(name)
    player = os.environ.get("PLAYER") or os.path.join(os.environ.get("CARGO_TARGET_DIR", HERE / "target"),
                                                     "release/huitzil-player")
    if not os.path.isfile(player):
        sys.exit("Player not found. Run cargo build --release, or set PLAYER.")
    failed = False
    with ThreadPoolExecutor(options.jobs) as pool:
        runs = [pool.submit(play, os.path.abspath(player), film, line, options)
                for film in options.films for line in options.lines]
        for done in runs:
            result = done.result()
            print(summary(result), flush=True)
            failed |= bool(result["problems"])
            if options.out:
                with open(options.out, "a") as out:
                    print(json.dumps(result), file=out)
    sys.exit(failed)


if __name__ == "__main__":
    main()

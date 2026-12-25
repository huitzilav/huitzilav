#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
set -euo pipefail
repo=$(realpath "$(dirname "$0")/../..")
dest=$(realpath -m -- "${1:?usage: fixtures.sh DIRECTORY [--short]}")
case "$dest/" in "$repo/"*) echo 'Choose a directory outside the repository' >&2; exit 2;; esac
mkv=120 mp4=1800
case ${2:-} in --short) mkv=5 mp4=5;; '') ;; *) exit 2;; esac
mkdir -p -- "$dest"
cd -- "$dest"
generate() {
    ffmpeg -nostdin -v error -n -f lavfi -i "testsrc2=size=$1:rate=60" \
        -f lavfi -i sine=frequency=440:sample_rate=48000 -t "$2" -c:a aac "${@:3}"
}
# A non-seekable pipe keeps the muxer from writing a seek index.
set -C
generate 3840x2160 "$mkv" -c:v libx265 -preset fast -b:v 8M \
    -x265-params pools=4:frame-threads=2:log-level=error cues.mkv
ffmpeg -nostdin -v error -n -i cues.mkv -map 0 -c copy -f matroska pipe:1 > no-cues.mkv
python3 - <<'PY'
import mmap
for name, expected in [('no-cues.mkv', False), ('cues.mkv', True)]:
    with open(name, 'rb') as f, mmap.mmap(f.fileno(), 0, access=mmap.ACCESS_READ) as data:
        found = data.find(bytes.fromhex('1c53bb6b')) >= 0
        print(name, 'Cues ID present:', found)
        if found != expected:
            raise SystemExit('unexpected Cues byte search result')
PY
generate 1920x1080 "$mp4" -c:v libx264 -threads 4 -preset veryfast -g 30 -b:v 5M tail.mp4
ffmpeg -nostdin -v error -n -i tail.mp4 -map 0 -c copy -movflags +faststart faststart.mp4
wc -c no-cues.mkv cues.mkv tail.mp4 faststart.mp4

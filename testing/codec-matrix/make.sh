#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# Build a two-minute film in MKV, MP4 and TS with each audio format (small video so audio dominates).
set -euo pipefail

if [ $# -lt 2 ]; then
	echo "usage: $0 <source-film> <work-dir>" >&2
	exit 2
fi

SRC=$(realpath "$1")
WORK=$2
mkdir -p "$WORK"
cd "$WORK"

ffmpeg -v error -y -t 120 -i "$SRC" -map 0:v:0 -vf scale=320:-2 -c:v libx264 -preset veryfast -b:v 200k v.mkv
ffmpeg -v error -y -t 120 -i "$SRC" -map 0:a:0 -ac 6 -ar 48000 -c:a pcm_s24le a.wav

mk() {
	local n=$1
	shift
	if ! ffmpeg -v error -y -i a.wav "$@" "s-$n.mka" 2>"s-$n.err"; then
		echo "skip $n: $(sed -n 1p "s-$n.err")" >&2
		rm -f "s-$n.mka" "s-$n.err"
		return
	fi
	for c in mkv mp4 fmp4 ts avi; do
		local x=() out="$n.$c"
		case "$c" in
		mp4) x=(-strict -2 -movflags +faststart) ;;
		fmp4)
			x=(-strict -2 -movflags +frag_keyframe+empty_moov+default_base_moof)
			out="$n.fmp4.mp4"
			;;
		avi) x=(-bsf:v h264_mp4toannexb) ;;
		esac
		ffmpeg -v error -y -i v.mkv -i "s-$n.mka" -map 0:v -map 1:a -c copy "${x[@]}" "$out" 2>/dev/null || rm -f "$out"
	done
	rm -f "s-$n.mka" "s-$n.err"
}

export -f mk
mk aac -c:a aac -b:a 384k &
mk ac3 -c:a ac3 -b:a 640k &
mk eac3 -c:a eac3 -b:a 1536k &
mk dts -c:a dca -strict -2 -b:a 1509k &
wait

mk truehd -c:a truehd -strict -2 &
mk flac -c:a flac -strict -2 &
mk opus -c:a libopus -mapping_family 1 -b:a 384k &
mk vorbis -c:a libvorbis -b:a 384k &
wait

mk mp3 -ac 2 -c:a libmp3lame -b:a 320k &
mk mp2 -ac 2 -c:a mp2 -b:a 384k &
mk pcm -c:a copy &
mk alac -c:a alac &
wait

rm -f a.wav
ls -la

#!/usr/bin/env bash
# Made with FFmpeg 9.0.2 and libopus: 0.4 s with another tone in each channel. In WAVE order the tones are 300, 470,
# 640 Hz and so on, but 60 Hz for the bass channel, of which AAC and Opus keep only the lowest part.
set -eu
cd "$(dirname "$0")"
tones() { # <channel layout> <place of the bass channel, or -1> <channels>
  local sum='' i f
  for ((i = 0; i < $3; i++)); do
    f=$((i == $2 ? 60 : 300 + 170 * i))
    sum+="${sum:+|}0.3*sin(2*PI*$f*t)"
  done
  echo "aevalsrc=$sum:s=48000:c=$1:d=0.4"
}
make() { # <file> <layout> <bass> <channels> <options>
  local file=$1 input
  input=$(tones "$2" "$3" "$4")
  shift 4
  ffmpeg -v error -y -f lavfi -i "$input" -fflags +bitexact -flags +bitexact -map_metadata -1 "$@" "$file"
}
aac=(-c:a aac)
make aac-1.mkv mono -1 1 "${aac[@]}"
make aac-2.mp4 stereo -1 2 "${aac[@]}"
make aac-2.ts stereo -1 2 "${aac[@]}"
make aac-3.mkv 3.0 -1 3 "${aac[@]}"
make aac-4.mp4 4.0 -1 4 "${aac[@]}"
make aac-5.mkv 5.0 -1 5 "${aac[@]}"
make aac-6.mp4 5.1 3 6 "${aac[@]}"
make aac-6.ts 5.1 3 6 "${aac[@]}"
make aac-8.mkv '7.1(wide)' 3 8 "${aac[@]}"
opus=(-c:a libopus -vbr off)
make opus-1.mkv mono -1 1 "${opus[@]}" -b:a 48k
make opus-2.mp4 stereo -1 2 "${opus[@]}" -b:a 64k
surround=("${opus[@]}" -mapping_family 1)
make opus-3.mkv 3.0 -1 3 "${surround[@]}" -b:a 96k
make opus-4.mp4 quad -1 4 "${surround[@]}" -b:a 128k
make opus-5.mkv 5.0 -1 5 "${surround[@]}" -b:a 160k
make opus-6.mkv 5.1 3 6 "${surround[@]}" -b:a 192k
make opus-6.mp4 5.1 3 6 "${surround[@]}" -b:a 192k
make opus-7.mkv 6.1 3 7 "${surround[@]}" -b:a 224k
make opus-8.mkv 7.1 3 8 "${surround[@]}" -b:a 256k

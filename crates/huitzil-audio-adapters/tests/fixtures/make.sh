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
make aac-7.mkv 6.1 3 7 "${aac[@]}"
make aac-8.mkv '7.1(wide)' 3 8 "${aac[@]}"
make aac-8-side.mkv 7.1 3 8 "${aac[@]}"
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
# HE-AAC with libfdk_aac: with settings that say so, with settings that don't, and with ADTS headers in MPEG-TS. The
# second version (parametric stereo) keeps one channel and how loud each part is on both sides, so its two channels
# get the same tone, one of them quieter.
he=(-c:a libfdk_aac -profile:a aac_he)
make he-2.mkv stereo -1 2 "${he[@]}" -b:a 64k
make he-2.mp4 stereo -1 2 "${he[@]}" -b:a 64k
make he-2-unsaid.mp4 stereo -1 2 "${he[@]}" -b:a 64k -signaling implicit
make he-2.ts stereo -1 2 "${he[@]}" -b:a 64k
make he-6.mkv 5.1 3 6 "${he[@]}" -b:a 192k
sides() {
  ffmpeg -v error -y -f lavfi -i 'aevalsrc=0.4*sin(2*PI*640*t)|0.1*sin(2*PI*640*t):s=48000:c=stereo:d=0.8' \
    -fflags +bitexact -flags +bitexact -map_metadata -1 -c:a libfdk_aac -profile:a aac_he_v2 -b:a 32k "$@"
}
sides he2-2.mkv
sides he2-2.ts
# Kinds of AAC that only the Fraunhofer library plays: in LATM as European television sends it, and with low delay.
make latm-2.ts stereo -1 2 "${aac[@]}" -mpegts_flags latm
make latm-6.ts 5.1 3 6 "${aac[@]}" -mpegts_flags latm
fdk=(-c:a libfdk_aac -b:a 128k)
make ld-2.mkv stereo -1 2 "${fdk[@]}" -profile:a aac_ld
make eld-2.mkv stereo -1 2 "${fdk[@]}" -profile:a aac_eld
# TrueHD and MLP, made with FFmpeg 9.0.3. Its encoder has no more than six channels.
thd=(-strict -2 -c:a truehd -sample_fmt s16p -t 0.31)
make truehd-1.mkv mono -1 1 "${thd[@]}"
make truehd-2.mp4 stereo -1 2 "${thd[@]}"
make truehd-4.mkv 4.0 -1 4 "${thd[@]}"
make truehd-6.m2ts '5.1(side)' 3 6 "${thd[@]}" -f mpegts -mpegts_m2ts_mode 1
make truehd-2-192.mkv stereo -1 2 "${thd[@]}" -sample_fmt s32p -ar 192000 -t 0.05
make mlp-2.mkv stereo -1 2 "${thd[@]}" -c:a mlp
make mlp-5.mkv 4.1 3 5 "${thd[@]}" -c:a mlp

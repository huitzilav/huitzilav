#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# Makes the files in this folder and their reference samples again.
# Needs ffmpeg with libvorbis (9.0.2 was used) and GStreamer's vorbisdec, for what ffmpeg doesn't read (1.28 was used).
set -euo pipefail
cd "$(dirname "$0")"
raw=$(mktemp -d)
trap 'rm -r "$raw"' EXIT

# make <file> <filter source> <options>...
make() {
    local file=$1 source=$2
    shift 2
    ffmpeg -v error -y -f lavfi -i "$source" "$@" -flags +bitexact -fflags +bitexact "$file"
    ffmpeg -v error -y -i "$file" -c:a pcm_f32le -f f32le "$raw/$file.f32"
}
# A tone of its own for each channel.
tones() {
    local channels=$1 layout=$2 rate=$3 seconds=$4 all='' i
    for ((i = 0; i < channels; i++)); do
        all+="${all:+|}0.3*sin(2*PI*$((220 + i * 170))*t)*(1+0.5*sin(3*t))"
    done
    echo "aevalsrc=$all:c=$layout:s=$rate:d=$seconds"
}
# Quiet tones with a loud burst every 0.21 s, so that short and long blocks alternate.
bursts() {
    local on='gte(mod(t\,0.21)\,0.17)' fade='(mod(t\,0.21)-0.17)'
    echo "aevalsrc=exprs='0.02*sin(2*PI*330*t)+$on*0.9*sin(2*PI*1900*t)*exp(-60*$fade)|0.02*sin(2*PI*500*t)+$on*0.8*(random(0)*2-1)*exp(-40*$fade)':c=stereo:s=$1:d=$2"
}

make mono_8k.ogg "$(tones 1 mono 8000 1)" -c:a libvorbis -q:a 0
make bursts_48k.mkv "$(bursts 48000 1.2)" -c:a libvorbis -q:a 5
make bursts_96k.ogg "$(bursts 96000 0.5)" -c:a libvorbis -q:a 10
make noise_44k.webm "anoisesrc=r=44100:d=0.5:a=0.9:seed=7,aformat=channel_layouts=stereo" -c:a libvorbis -q:a 3
make builtin_44k.mkv "$(bursts 44100 0.6)" -c:a vorbis -strict -2 -b:a 128k
make ch3.mkv "$(tones 3 3.0 48000 0.35)" -c:a libvorbis -q:a 1
make ch4.ogg "$(tones 4 quad 48000 0.35)" -c:a libvorbis -q:a 1
make ch5.mkv "$(tones 5 5.0 48000 0.35)" -c:a libvorbis -q:a 1
make ch6.ogg "$(tones 6 5.1 48000 0.35)" -c:a libvorbis -q:a 1
make ch7.mkv "$(tones 7 6.1 48000 0.35)" -c:a libvorbis -q:a 1
make ch8.ogg "$(tones 8 7.1 48000 0.35)" -c:a libvorbis -q:a 1

# The streams that no encoder writes come from tests/vorbis_support.
HUITZIL_FIXTURES=$PWD cargo test -q -p huitzil-audio --test vorbis_streams -- --ignored write_files
for file in floor0 submaps large_book; do
    gst-launch-1.0 -q filesrc location="$file.ogg" ! oggdemux ! vorbisdec ! audio/x-raw,format=F32LE \
        ! filesink location="$raw/$file.ogg.f32"
done
HUITZIL_RAW=$raw cargo test -q -p huitzil-audio --test vorbis -- --ignored write_reference

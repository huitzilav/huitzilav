#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
set -euo pipefail
root=${1:?usage: make-hls-parity.sh DIRECTORY}
encoders=$(ffmpeg -hide_banner -encoders)
make_stream() {
    local name=$1 video=$2 audio=$3 fps=24 gop=48 channels=2 rate=44100 pixel=yuv420p filter=null
    local x265='pools=2:frame-threads=1:log-level=error:open-gop=0:scenecut=0'
    local -a options=() input=()
    for encoder in "$video" "$audio"; do
        if [[ $encoder != none && $encoders != *" $encoder "* ]]; then
            echo "skip $type-$name (missing $encoder)" >&2
            return
        fi
    done
    case $name in
        bframes) options=(-bf 3) ;;
        hdr10)
            channels=6
            pixel=yuv420p10le
            options=(-color_primaries bt2020 -color_trc smpte2084 -colorspace bt2020nc)
            x265+=':colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc:master-display=G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)L(10000000,1):max-cll=1000,400'
            ;;
        hlg) x265+=':colorprim=bt2020:transfer=arib-std-b67:colormatrix=bt2020nc'; pixel=yuv420p10le; options=(-color_primaries bt2020 -color_trc arib-std-b67 -colorspace bt2020nc) ;;
        film) fps=24000/1001 ;;
        interlaced) options=(-flags +ilme+ildct -x264-params tff=1) ;;
        offset) options=(-output_ts_offset 10) ;;
        multi) gop=12 ;;
        *48) rate=48000 ;;
        surround) rate=48000; channels=6 ;;
        anamorphic) filter=setsar=4/3 ;;
        fullrange) options=(-color_range pc) ;;
    esac
    if [[ $video != none ]]; then
        input=(-f lavfi -i "testsrc2=size=160x96:rate=$fps,$filter")
        options+=(-c:v "$video" -threads:v 2 -preset ultrafast -pix_fmt "$pixel" -g "$gop" -sc_threshold 0)
        if [[ $video == libx265 ]]; then options+=(-x265-params "$x265"); fi
    fi
    mkdir -p "$root/$type-$name"
    # Some x265 builds print a missing quality model on every run, so show the output only on failure.
    local log
    if ! log=$(ffmpeg -nostdin -v error -y "${input[@]}" -f lavfi -i sine=frequency=440:sample_rate=$rate \
        -t 12 "${options[@]}" -c:a "$audio" -ac "$channels" -f hls -hls_playlist_type vod \
        -hls_time 2 -hls_segment_type "$type" "$root/$type-$name/index.m3u8" 2>&1); then
        printf '%s\n' "$log" >&2
        return 1
    fi
}
# Join two streams with the same codecs as one programme with a break in the timestamps.
join_streams() {
    local name=$type-break first=$root/$type-avc second=$root/$type-multi
    [[ -f $first/index.m3u8 && -f $second/index.m3u8 ]] || { echo "skip $name (missing parts)" >&2; return; }
    mkdir -p "$root/$name"
    {
        sed -e '/^#EXT-X-ENDLIST/d' -e "s|URI=\"|URI=\"../$type-avc/|" -e "s|^index|../$type-avc/index|" "$first/index.m3u8"
        echo '#EXT-X-DISCONTINUITY'
        sed -e '/^#EXTM3U/d' -e '/^#EXT-X-\(VERSION\|TARGETDURATION\|MEDIA-SEQUENCE\|PLAYLIST-TYPE\|INDEPENDENT\)/d' \
            -e "s|URI=\"|URI=\"../$type-multi/|" -e "s|^index|../$type-multi/index|" "$second/index.m3u8"
    } > "$root/$name/index.m3u8"
}
for type in mpegts fmp4; do
    make_stream avc libx264 aac
    make_stream bframes libx264 ac3
    make_stream hevc libx265 eac3
    make_stream hdr10 libx265 aac
    make_stream hlg libx265 aac
    make_stream film libx264 aac
    make_stream interlaced libx264 aac
    make_stream multi libx264 aac
    make_stream audio none aac
    make_stream aac48 libx264 aac
    make_stream ac3-48 libx264 ac3
    make_stream eac3-48 libx265 eac3
    make_stream surround libx264 ac3
    make_stream anamorphic libx264 aac
    make_stream fullrange libx264 aac
    join_streams
done
type=mpegts
make_stream offset libx264 aac

#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# Writes seed inputs for every fuzz target to $FUZZ_DIR/<target>/seeds.
# Needs ffmpeg. A demuxer seed is an 8-byte control header (see fuzz/src/lib.rs) followed by a test fixture.
set -euo pipefail

: "${FUZZ_DIR:?set FUZZ_DIR to a directory outside the repository}"
repo=$(cd "$(dirname "$0")/.." && pwd)
container=$repo/crates/huitzil-container/tests/fixtures
hls=$repo/crates/huitzil-hls/tests/fixtures

for t in audio audio_convert audio_alac audio_mp3 audio_opus audio_vorbis mp4 ts mkv capi client_saved file_source hls_playlist hls_demux hls_live http_parse http_answer http_plan http_pieces http_alt_svc http3_answer audio_profile rawaudio flac ogg wav avi subtitles sup subtitle_images subtitle_text captions; do
    mkdir -p "$FUZZ_DIR/$t/seeds" "$FUZZ_DIR/$t/corpus" "$FUZZ_DIR/$t/artifacts"
done

# Split elementary streams at packet boundaries, resetting every fifth packet.
for f in "$repo"/crates/huitzil-audio/tests/fixtures/mpa/*.mp[123]; do
    {
        i=0
        while IFS=, read -r size pos; do
            printf '%b' "$(printf '\\%03o\\%03o\\%03o' "$((i % 5 == 0))" "$((size % 256))" "$((size / 256))")"
            dd if="$f" bs=1 skip="$pos" count="$size" status=none
            i=$((i+1))
        done < <(ffprobe -v error -show_entries packet=size,pos -of csv=p=0 "$f")
    } > "$FUZZ_DIR/audio_mp3/seeds/$(basename "$f")"
done

audio=$FUZZ_DIR/audio/seeds
# Codec, channels minus one, settings length, then flags, cuts and packet length.
printf '\x00\x01\x00\x00\x00\x00\x0f\x00\xff\xf8\x69\x18\x00\x00\xbf\x03\x58\xfd\x03\x12\x8b\xaa\x9a' > "$audio/appendix"
printf '\x09\x00\x00\x00\x03\x00\x02\x00ab\x03\x00\x01\x04\x00abcd' > "$audio/pcm"
for f in "$repo"/crates/huitzil-audio/tests/fixtures/*.flac; do
    {
        printf '\x00\x00\x22'
        dd if="$f" bs=1 skip=8 count=34 status=none
        printf '\x00\x00\x00\xff\xff'
        ffmpeg -v error -i "$f" -map 0:a -frames:a 1 -c copy -f data -
    } > "$audio/$(basename "$f")"
done

audio_alac=$FUZZ_DIR/audio_alac/seeds
# Channels minus one, settings length (24-byte config), then flags, cuts, packet length and payload.
for f in "$repo"/crates/huitzil-audio/tests/fixtures/alac/*.mkv; do
    {
        printf '\x01\x18'
        dd if="$f" bs=1 skip=348 count=24 status=none
        printf '\x00\x00\x00\xff\xff'
        ffmpeg -v error -i "$f" -map 0:a -frames:a 1 -c copy -f data -
    } > "$audio_alac/$(basename "$f")"
done

# shellcheck disable=SC2034 # the modes are used by name in seeds()
{
    # Control headers: plain seekable, forward-only without size, short reads with interrupts,
    # data repeated into a long file, and a host that announces its resume position at open.
    plain='\x00\x00\x00\x03\x05\x32\xff\x00'
    forward='\x03\x00\x00\x02\x10\x00\x00\x00'
    rough='\x18\x40\x07\x03\x20\xfe\x40\x00'
    long='\x80\x00\x00\x04\x05\x32\x80\xff'
    resume='\x10\xff\x00\x0c\x19\x32\x00\x00'
}

# seeds <target> <name> <file>...: one seed per control header, from the concatenated files.
seeds() {
    local target=$1 name=$2
    shift 2
    local mode
    for mode in plain forward rough long resume; do
        { printf '%b' "${!mode}"; cat "$@"; } > "$FUZZ_DIR/$target/seeds/$name.$mode"
    done
}

# head_seed <target> <name> <file> <bytes>: a short seed, which mutates faster.
head_seed() {
    { printf '%b' "$plain"; head -c "$4" "$3"; } > "$FUZZ_DIR/$1/seeds/$2.head"
}

seeds capi additions "$container/mkv/cues.mkv"
seeds capi captions "$repo/test-media/open/captions.mkv"
for f in "$repo"/test-media/open/{tone.opus,tone.flac,vorbis.ogg,pcm.wav} "$repo"/crates/huitzil-audio/tests/fixtures/{1-16.mp4,mpa/tones.mkv,alac/*.mkv}; do
    { printf '\x40\x00\x00\x03\x05\x32\xff\x00'; cat "$f"; } > "$FUZZ_DIR/capi/seeds/sound_$(basename "$f")"
done
# This target takes plain files.
cp "$container"/*.mp4 "$container"/mkv/*.mkv "$FUZZ_DIR/file_source/seeds/"
seeds mp4 tiny "$container/tiny_h264_aac.mp4"
# The MP4 fixtures are fragmented: remux others for files with full sample tables.
for f in mkv_h264_aac.mkv mkv_hevc_ac3_flac_vorbis.mkv mkv_av1_opus.mkv webm_vp9_opus.webm; do
    ffmpeg -v error -y -i "$container/mkv/$f" -map 0:v:0 -map 0:a:0 -c copy -movflags +faststart \
        -f mp4 "$FUZZ_DIR/mp4/remux.tmp"
    seeds mp4 "progressive_$f" "$FUZZ_DIR/mp4/remux.tmp"
    head_seed mp4 "progressive_$f" "$FUZZ_DIR/mp4/remux.tmp" 5000
done
rm "$FUZZ_DIR/mp4/remux.tmp"
vod=$hls/fmp4_vod
seeds mp4 fragmented "$vod/init.mp4" "$vod/seg0.m4s" "$vod/seg1.m4s"
cat "$vod/init.mp4" "$vod/seg0.m4s" > "$FUZZ_DIR/mp4/fmp4.tmp"
head_seed mp4 fragmented "$FUZZ_DIR/mp4/fmp4.tmp" 6000
rm "$FUZZ_DIR/mp4/fmp4.tmp"

for f in "$container"/ts/*.ts "$container"/ts/*.m2ts; do
    seeds ts "$(basename "$f")" "$f"
    head_seed ts "$(basename "$f")" "$f" 7520
done
for f in "$container"/mkv/*.mkv "$container"/mkv/*.webm; do
    seeds mkv "$(basename "$f")" "$f"
    head_seed mkv "$(basename "$f")" "$f" 6000
done
# Films with subtitles whose cues tell where they are.
seeds mkv lines "$repo/test-media/open/lines.mkv"
seeds mkv signs "$repo/test-media/open/signs.mkv"

for f in "$hls"/*/index.m3u8; do
    cp "$f" "$FUZZ_DIR/hls_playlist/seeds/$(basename "$(dirname "$f")").m3u8"
done
cat > "$FUZZ_DIR/hls_playlist/seeds/multivariant.m3u8" <<'M3U'
#EXTM3U
#EXT-X-VERSION:12
#EXT-X-INDEPENDENT-SEGMENTS
#EXT-X-DEFINE:NAME="host",VALUE="cdn"
#EXT-X-DEFINE:QUERYPARAM="token"
#EXT-X-START:TIME-OFFSET=-4.5,PRECISE=YES
#EXT-X-SESSION-KEY:METHOD=SAMPLE-AES,URI="skd://k",KEYFORMAT="com.example",KEYFORMATVERSIONS="1/2",IV=0x0123456789abcdef0123456789abcdef
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="English",LANGUAGE="en",DEFAULT=YES,AUTOSELECT=YES,CHANNELS="6",URI="{$host}/a.m3u8"
#EXT-X-MEDIA:TYPE=SUBTITLES,GROUP-ID="s",NAME="Forced",FORCED=YES,CHARACTERISTICS="public.easy-to-read",URI="s.m3u8"
#EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS,GROUP-ID="c",NAME="CC",INSTREAM-ID="CC1"
#EXT-X-STREAM-INF:BANDWIDTH=1280000,AVERAGE-BANDWIDTH=1000000,CODECS="avc1.4d401f,mp4a.40.2",RESOLUTION=1280x720,FRAME-RATE=29.970,HDCP-LEVEL=NONE,VIDEO-RANGE=PQ,AUDIO="a",SUBTITLES="s",CLOSED-CAPTIONS="c"
v/{$token}.m3u8
#EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=86000,URI="i.m3u8"
M3U
cat > "$FUZZ_DIR/hls_playlist/seeds/media_event.m3u8" <<'M3U'
#EXTM3U
#EXT-X-VERSION:11
#EXT-X-TARGETDURATION:6
#EXT-X-MEDIA-SEQUENCE:18446744073709551600
#EXT-X-DISCONTINUITY-SEQUENCE:3
#EXT-X-PLAYLIST-TYPE:EVENT
#EXT-X-DEFINE:IMPORT="dir"
#EXT-X-START:TIME-OFFSET=1.5
#EXT-X-MAP:URI="../i.mp4",BYTERANGE="700@0"
#EXT-X-PROGRAM-DATE-TIME:2026-01-02T03:04:05.678+01:00
#EXTINF:5.005,title
#EXT-X-BYTERANGE:1000@700
/{$dir}/./x/../0.m4s#frag
#EXT-X-BITRATE:800
#EXT-X-DATERANGE:ID="d",START-DATE="2026-01-02T03:04:05Z",DURATION=2.0
#EXTINF:6,
#EXT-X-BYTERANGE:1000
//other/0.m4s
#EXT-X-GAP
#EXTINF:6,
?q=1
M3U

# shellcheck disable=SC2016 # {$a} is playlist syntax
printf '#EXTM3U\n#EXT-X-DEFINE:NAME="a",VALUE="xy"\n#EXT-X-DEFINE:NAME="a",VALUE="{$a}{$a}"\n#EXTINF:1,\n/./{$a}/../{$a}\n' \
    > "$FUZZ_DIR/hls_playlist/seeds/chained_defines.m3u8"

# Audio classifier seeds: the start of each raw elementary stream from the open clips, whole and
# behind the selector byte audio_profile reads first (0 DTS, 1 TrueHD, 2 E-AC-3).
open=$repo/test-media/open
ap=$FUZZ_DIR/audio_profile/seeds
# audio_seed <name> <selector> <raw format> <clip>
audio_seed() {
    ffmpeg -v error -y -i "$4" -map 0:a:0 -c copy -f "$3" "$ap/$1.tmp"
    head -c 4096 "$ap/$1.tmp" > "$ap/$1.4k"
    head -c 32768 "$ap/$1.tmp" > "$ap/$1.32k"
    { printf '%b' "$2"; head -c 4096 "$ap/$1.tmp"; } > "$ap/$1.sel"
    rm "$ap/$1.tmp"
}
audio_seed dts_mkv '\x00' dts "$open/dts.mkv"
audio_seed dts_ts '\x00' dts "$open/dts.ts"
audio_seed truehd_mkv '\x01' truehd "$open/truehd.mkv"
audio_seed truehd_ts '\x01' truehd "$open/truehd.ts"
audio_seed eac3_hevc_mkv '\x02' eac3 "$open/hevc.mkv"

# Raw audio demuxer seeds: up to 64 KiB of each elementary stream behind each control header.
ts=$container/ts
ra=$FUZZ_DIR/rawaudio/seeds
# raw_seed <name> <stream> <raw format> <clip>
raw_seed() {
    ffmpeg -v error -y -i "$4" -map "0:$2" -c copy -f "$3" "$ra/$1.tmp"
    head -c 65536 "$ra/$1.tmp" > "$ra/$1.raw"
    seeds rawaudio "$1" "$ra/$1.raw"
    head_seed rawaudio "$1" "$ra/$1.raw" 4096
    rm "$ra/$1.tmp" "$ra/$1.raw"
}
raw_seed ac3 a:1 ac3 "$open/languages.mkv"
raw_seed ac3_ts a:0 ac3 "$ts/ts_hevc_ac3.ts"
raw_seed eac3 a:0 eac3 "$open/hevc.mkv"
raw_seed eac3_ts a:0 eac3 "$ts/ts_eac3_mp2_mp3.ts"
raw_seed truehd a:0 truehd "$open/truehd.mkv"
raw_seed dts a:0 dts "$open/dts.mkv"
raw_seed dts_ts a:0 dts "$open/dts.ts"
raw_seed aac a:0 adts "$open/avc.mkv"
raw_seed mp2 a:1 mp2 "$ts/ts_eac3_mp2_mp3.ts"
raw_seed mp3 a:2 mp3 "$ts/ts_eac3_mp2_mp3.ts"

# Audio file seeds: each open fixture behind each control header, plus a 4 KiB head.
for f in tone table; do
    seeds flac "$f" "$open/$f.flac"
    head_seed flac "$f" "$open/$f.flac" 4096
done
for f in flac.oga vorbis.ogg tone.opus; do
    seeds ogg "${f%%.*}" "$open/$f"
    head_seed ogg "${f%%.*}" "$open/$f" 4096
done
for f in pcm pcm24 float surround rf64 dts; do
    seeds wav "$f" "$open/$f.wav"
    head_seed wav "$f" "$open/$f.wav" 4096
done

# AVI seeds: legacy idx1 (visual, bframes) and OpenDML (odml), plus a 4 KiB head.
for f in visual bframes odml; do
    seeds avi "$f" "$open/$f.avi"
    head_seed avi "$f" "$open/$f.avi" 4096
done

# HLS demuxer seeds: playlist and segments, separated by FF "SEG" FF.
# TS and fMP4 live lists. Advance, pause, interrupt, seek, receive old or damaged lists.
printf '\x00\xc0\x03\xfe\xc1\x03\xfe\x04\x05\xfe' > "$FUZZ_DIR/hls_live/seeds/pause"
printf '\x01\xc8\x03\xca\x03\x22\x03\x0c\xfe\xd0\x03' > "$FUZZ_DIR/hls_live/seeds/break"
# Both lists go on, a break in each, skips to the live point and the oldest place
sound='\xc0\x07\xc0\x03\xfe\xc8\x07\xc8\x03\xfe\x0c\xfe\x04\x7e'
printf '%b' "\\x02$sound" > "$FUZZ_DIR/hls_live/seeds/sound-ts"
printf '%b' "\\x03$sound" > "$FUZZ_DIR/hls_live/seeds/sound-fmp4"
sep=$FUZZ_DIR/hls_demux/sep.tmp
printf '\xffSEG\xff' > "$sep"
seeds hls_demux ts_vod "$hls/ts_vod/index.m3u8" "$sep" "$hls/ts_vod/seg0.ts" "$sep" \
    "$hls/ts_vod/seg1.ts" "$sep" "$hls/ts_vod/seg2.ts"
seeds hls_demux byterange "$hls/byterange/index.m3u8" "$sep" "$hls/byterange/all.ts"
seeds hls_demux discontinuity "$hls/discontinuity/index.m3u8" "$sep" \
    "$hls/discontinuity/run0.ts" "$sep" "$hls/discontinuity/run1.ts"
seeds hls_demux bframes "$hls/bframes_discontinuity/index.m3u8" "$sep" \
    "$hls/bframes_discontinuity/run0.ts" "$sep" "$hls/bframes_discontinuity/run1.ts"
seeds hls_demux overlap "$hls/ts_overlap/index.m3u8" "$sep" "$hls/ts_overlap/seg0.ts" "$sep" \
    "$hls/ts_overlap/seg1.ts"
fmp4=$FUZZ_DIR/hls_demux/fmp4.tmp
sed -e 's/seg2/seg3/;s/seg1/seg2/;s/seg0/seg1/;s/init/init0/' "$vod/index.m3u8" > "$fmp4"
seeds hls_demux fmp4 "$fmp4" "$sep" "$vod/init.mp4" "$sep" "$vod/seg0.m4s" "$sep" \
    "$vod/seg1.m4s" "$sep" "$vod/seg2.m4s"
# EVENT playlist that grows by one segment when reloaded (control bit 6).
event=$FUZZ_DIR/hls_demux/event.tmp
sed -e 's/VOD/EVENT/;/ENDLIST/d' "$hls/ts_overlap/index.m3u8" > "$event"
{
    printf '%b' '\x40\x00\x00\x02\x05\x40\x00\x00'
    head -n 7 "$event"
    cat "$sep" "$hls/ts_vod/seg0.ts" "$sep" "$hls/ts_vod/seg1.ts" "$sep" "$event"
} > "$FUZZ_DIR/hls_demux/seeds/event_reload"
    # The C functions play the same inputs.
    for f in "$FUZZ_DIR"/hls_demux/seeds/*; do
        cp "$f" "$FUZZ_DIR/capi/seeds/hls_$(basename "$f")"
    done
    rm "$sep" "$fmp4" "$event"

    http=$FUZZ_DIR/http_parse/seeds
    printf 'bytes 0-99/1234' > "$http/range"
    printf 'bytes 5-18446744073709551615/*' > "$http/range_star"
    printf 'Sun, 06 Nov 1994 08:49:37 GMT' > "$http/imf"
    printf 'Sunday, 06-Nov-94 08:49:37 GMT' > "$http/rfc850"
    printf 'Sun Nov  6 08:49:37 1994' > "$http/asctime"
    printf '120' > "$http/retry"
    printf 'etag: "abc"\ncontent-range: bytes 0-9/100\nlast-modified: Sun, 06 Nov 1994 08:49:37 GMT\ndate: Sun, 06 Nov 1994 08:49:39 GMT\n\netag: "abd"\ncontent-range: bytes 10-19/100\nlast-modified: Sunday, 06-Nov-94 08:49:37 GMT\n' > "$http/strong"
    printf 'etag: W/"abc"\ncontent-range: bytes 0-9/*\n\netag: w/"abc"\nlast-modified: Sun Nov  6 08:49:37 1994\n' > "$http/weak"

seeds subtitles srt "$container/subtitles/cues.srt"
seeds subtitles webvtt "$container/subtitles/cues.vtt"
seeds subtitles ass "$container/subtitles/sample.ass"
seeds subtitles fonts "$container/subtitles/fonts.ass"

printf 'PG\0\0\0\0\0\0\0\0\x16\0\x08\x07\x80\x04\x38\0\0\0\x80PG\0\0\0\0\0\0\0\0\x80\0\0' > "$FUZZ_DIR/sup/set"
seeds sup sets "$FUZZ_DIR/sup/set" "$FUZZ_DIR/sup/set"

answer=$FUZZ_DIR/http_answer/seeds
printf '\0\0\0\0HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 206 OK\r\nContent-Range: bytes 0-2/4\r\nContent-Length: 3\r\n\r\nabcHTTP/1.0 200\r\nContent-Length: 0\r\n\r\n' > "$answer/paired"
printf '\x01\x03\x00\xffHTTP/1.1 206 OK\r\nContent-Range: bytes 1-3/4\r\nTransfer-Encoding: chunked\r\n\r\n3;x=y\r\nabc\r\n0\r\nX: y\r\n\r\n' > "$answer/chunked"
printf '\0\0\0\0HTTP/1.1 200\r\nContent-Length: 3\r\nContent-Length: 4\r\n\r\n' > "$answer/duplicate"

printf '\x07\x20\x01\xff\x03\x01\x81\xff\x10\x01\x20\x00\x02\x40\x03\x01\x05\x60\x00\x08' > "$FUZZ_DIR/http_pieces/seeds/mixed"

printf '\x48\x5a\x33\x53\x01\x00\x0c\x6a\xde\x7a\x99\xcb\x56\x2a' > "$FUZZ_DIR/client_saved/seeds/empty"
printf '\x48\x5a\x33\x53\x01\x01\x01\x61\xbb\x01\xfb\x20\x00\x20\x4a\xa9\xd1\x01\x00\x00\x01\x4b\x00\x00\x00\x00\x00\x00\x00\x01\xe8\x03\x00\x00\x00\x00\x00\x00\x01\x01\x00\x38\xd3\x60\xba\x01\x00\x00\x8f\xc0\x82\xf1\xbb\xd2\x9f\x59' > "$FUZZ_DIR/client_saved/seeds/one"

offer=$FUZZ_DIR/http_alt_svc/seeds
printf 'h3=":443"; ma=86400; persist=1, h3-29=":443"' > "$offer/usual"
printf 'h2="other.example:443", h%%33="film.example:8443"; ma=60; x="a\\"b,"' > "$offer/quoted"
printf 'clear' > "$offer/clear"

http3=$FUZZ_DIR/http3_answer/seeds
# Two whole answers, one of them in pieces, and one that is cut off.
printf '\x00\x01\x22\x02\xc8\x00\x09\x09\x00\x11\x41\x12\x64\x03\x07\x02\x5a\x04\x00\x00\x00\x11\x09\x14\x00\x09\x00\x21\x01\x22\x28\x25\x05' > "$http3/answers"
# The server leaves, and one answer is cancelled.
printf '\x00\x01\x22\x09\x00\x0a\x01\x02\xff\x00\x40\x18\x00\x0e\x10\x0f\x0a\x02\x20\x04\x00' > "$http3/goaway"
# A frame type of HTTP/2, a stream of an unknown type and a second SETTINGS frame.
printf '\x00\x01\x22\x0b\x03\x06\x01\x00\x0c\x03\x21\x01\x02\x0d\x02\x04\x00' > "$http3/raw"

plan=$FUZZ_DIR/http_plan/seeds
printf '\x00\x00\x00\x00\x00\x07\x00\x17\x00\x27\x00\x04\x01' > "$plan/one"
printf '\x23\xff\x10\x0d\x19\x17\x00\x27\x00\x03\x80\x15\x80\x19\x00\x1a\x00\x0e\x01\x0c\x64\x0f\x00\x0b\xff\x27\x00' > "$plan/jump"
printf '\x10\x50\x20\x00\x04\x05\x80\x00\x40\x07\x00\x04\x01\x17\x00\x01\x40\x02\x08' > "$plan/read"
# The end of the file, asked for at opening, arrives in a cell that another request has half filled.
printf '\x10\x50\x20\x03\xf4\x07\x00\x05\x40\x15\xff\x0b\x00' > "$plan/overlap"
# The same, where the other request stopped exactly at the end's first byte.
printf '\x10\x50\x20\x03\xf6\x07\x00\xf6\x00\x00\xd5\x2d\x17\x76\xeb\x07\x0d\x6c\x6c' > "$plan/same_byte"

vorbis=$FUZZ_DIR/audio_vorbis/seeds
opus=$FUZZ_DIR/audio_opus/seeds
# Each fixture (see src/sound.rs), from its start and from later on: packets as they are, damaged ones, a reset, changed
# settings.
sound() { # <folder> <number of fixtures>
    local n start
    for ((n = 1; n <= $2; n++)); do
        for start in 00 0b 16 21 2c 37; do
            { printf '%b' "\\x0$n\\x$start"; printf '\x03%.0s' {1..16}; } > "$1/packets$n-$start"
            { printf '%b' "\\x0$n\\x$start"; printf '\x03\x04\x05\x00\x21\x03\x03\x05\x20\x00\x03\x01\x03\x03\x04\x00\x00\x40\x03'; } > "$1/damaged$n-$start"
            { printf '%b' "\\x0$n\\x$start"; printf '\x03\x00\x80\x00\x01\x03\x03\x00\x15\x00\x01\x00\x20\x01\x10\x03\x03'; } > "$1/settings$n-$start"
        done
    done
}
sound "$vorbis" 7
sound "$opus" 3
# Settings and packets from the input.
printf '\x00\x00\x04\x00\x02\x01\x01\x01\x02\x03\x00\x01\x02' > "$vorbis/own"
printf '\x00\x00\x13\x00OpusHead\x01\x02\x00\x00\x00\x00\x00\x00\x00\x00\x00\x02\x01\xfc\x02\x08\x78\x91\x22\x73\x04\x95\xa6\xb7' > "$opus/own"

# One subtitle with two crops of an object, then an empty screen, as PGS packets and through ffmpeg as DVD and DVB.
images=$FUZZ_DIR/subtitle_images/seeds
work=$(mktemp -d)
packet() { # <flags> <file>
    local size
    size=$(stat -c %s "$2")
    printf '%b' "$(printf '\\x%02x\\x%02x\\x%02x' "$1" $((size % 256)) $((size / 256)))"
    cat "$2"
}
segment() { # <type> <data>: without the times of a file into set, with them into set.sup
    local size head
    size=$(printf '%b' "$2" | wc -c)
    head=$(printf '\\x%s\\x%02x\\x%02x' "$1" $((size / 256)) $((size % 256)))
    printf '%b' "$head$2" >> "$work/set"
    { printf 'PG\0\0\0\0\0\0\0\0'; printf '%b' "$head$2"; } >> "$work/set.sup"
}
canvas='\x07\x80\x04\x38\x10\x00\x01'
segment 16 "$canvas"'\x80\x00\x00\x02\x00\x07\x00\x00\x00\x40\x03\x80\x00\x07\x00\x80\x00\x80\x03\x80\x00\x01\x00\x01\x00\x04\x00\x02'
segment 17 '\x01\x00\x00\x00\x00\x00\x07\x80\x04\x38'
segment 14 '\x00\x00\x01\xeb\x80\x80\xff\x02\x10\x80\x80\x80\x03\x51\xf0\x5a\xff'
segment 15 '\x00\x07\x00\xc0\x00\x00\x24\x00\x48\x00\x04\x00\x81\x01\x00\xc0\x46\x02\x01\x00\x00\x00\x05\x03\x03\x00\x40\x40\x02\x00\x00\x00\x40\x47\x01\x00\x00\x00\xc0\x48\x01\x00\x00'
segment 80 ''
printf '%b' '\x16\x00\x0b'"$canvas"'\x00\x00\x00\x00\x80\x00\x00' > "$work/clear"
{ printf '\x00\x00'; packet 0 "$work/set"; packet 64 "$work/clear"; packet 32 "$work/set"; } > "$images/pgs"
for format in dvd dvb; do
    ffmpeg -v error -y -i "$work/set.sup" -map 0 -c:s "${format}sub" -f data "$work/$format"
done
settings='size: 720x480\npalette: 000000, ff0000, 00ff00, 0000ff, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, ffffff\n'
{ printf '\x01%b%b' "\\x$(printf '%02x' "$(printf '%b' "$settings" | wc -c)")" "$settings"; packet 2 "$work/dvd"; packet 64 "$work/dvd"; } > "$images/dvd"
{ printf '\x02\x05\x00\x01\x00\x01\x10'; packet 0 "$work/dvb"; packet 64 "$work/dvb"; } > "$images/dvb"

line() { # <flags> <settings> <text>
    printf '%b' "$(printf '\\x%02x\\x%02x\\x%02x\\x%02x' "$1" ${#2} $((${#3} % 256)) $((${#3} / 256)))"
    printf '%s%s' "$2" "$3"
}
text=$FUZZ_DIR/subtitle_text/seeds
{ printf '\x00'; line 2 '' '{\an8}<b>One</b> <font color="#ff0">two</font>'; line 33 '' '<i>a < b {c} \d</i>'; } > "$text/srt"
{ printf '\x82'; line 2 'line:10%,center position:20%,line-left size:50% align:left' '<v A><c.red.bg_blue>One</c> &amp; <ruby>two<rt>2</rt></ruby>'; line 33 'line:-2' '<00:01.000>&#65;'; } > "$text/vtt"
{ printf '\x23'; line 2 '' '0,0,Default,,0,0,0,,{\b1}One\Ntwo{\p1}m 0 0{\p0}\hthree'; } > "$text/ass"
printf '\x02\x00\x06\x14\x29Hi\x14\x28' > "$FUZZ_DIR/captions/seeds/paint"
printf '\xff\x10\x08\x14\x29Hi\x00\x00Yo' > "$FUZZ_DIR/captions/seeds/quicktime"
rm -r "$work"

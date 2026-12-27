#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# Regenerates Matroska/WebM black-box fixtures and their ffprobe expectations.
# Tiny fixtures (<100 KB each) go into crates/huitzil-container/tests/fixtures/mkv/.
# Larger fixtures go into SCRATCH_DIR (default: "${TMPDIR:-/tmp}/huitzil-mkv-fixtures").
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT_DIR="${REPO_ROOT}/crates/huitzil-container/tests/fixtures/mkv"
SCRATCH_DIR="${SCRATCH_DIR:-${TMPDIR:-/tmp}/huitzil-mkv-fixtures}"
WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/make-mkv-fixtures.XXXXXX")"
trap 'rm -rf "$WORK_DIR"' EXIT

mkdir -p "$OUT_DIR" "$SCRATCH_DIR"

FFMPEG="${FFMPEG:-ffmpeg}"
FFPROBE="${FFPROBE:-ffprobe}"
MKVMERGE="${MKVMERGE:-mkvmerge}"

X=(-y -v error -threads 1 -fflags +bitexact)
V=(-f lavfi -i testsrc2=size=64x64:rate=25:duration=2)
A48=(-f lavfi -i sine=frequency=440:sample_rate=48000:duration=2)
H264=(-c:v libx264 -preset veryfast -g 10 -bf 2 -pix_fmt yuv420p -x264-params bitexact=1)

# Chapters metadata file
cat > "$WORK_DIR/chapters.txt" <<'EOF'
;FFMETADATA1
title=Synthetic MKV Test
[CHAPTER]
TIMEBASE=1/1000
START=0
END=1000
title=Part One
[CHAPTER]
TIMEBASE=1/1000
START=1000
END=2000
title=Part Two
EOF

# 1. Standard Matroska: H.264 (B-frames) + AAC, Cues at end, chapters
"$FFMPEG" "${X[@]}" "${V[@]}" "${A48[@]}" -i "$WORK_DIR/chapters.txt" \
  -map 0 -map 1 -map_metadata 2 -map_chapters 2 \
  "${H264[@]}" -c:a aac -b:a 32k -ac 1 \
  -metadata:s:v:0 language=eng -metadata:s:v:0 title="Main Video" \
  -metadata:s:a:0 language=eng -metadata:s:a:0 title="Main Audio" \
  -disposition:v:0 default -disposition:a:0 default \
  -f matroska "$OUT_DIR/mkv_h264_aac.mkv"

# 2. Matroska with Cues at front (-cues_to_front 1)
"$FFMPEG" "${X[@]}" "${V[@]}" "${A48[@]}" -map 0 -map 1 \
  "${H264[@]}" -c:a aac -b:a 32k -ac 1 \
  -f matroska -cues_to_front 1 -reserve_index_space 4096 \
  "$OUT_DIR/mkv_cues_front.mkv"

# 3. WebM: VP9 + Opus (CodecDelay, SeekPreRoll, DiscardPadding)
"$FFMPEG" "${X[@]}" "${V[@]}" "${A48[@]}" -map 0 -map 1 \
  -c:v libvpx-vp9 -b:v 64k -g 10 -speed 8 -pix_fmt yuv420p \
  -c:a libopus -b:a 32k -ac 1 -metadata:s:a:0 language=eng \
  -f webm "$OUT_DIR/webm_vp9_opus.webm"

# 4. Multi-codec Matroska: HEVC + AC-3 + FLAC + Vorbis, flags & languages
"$FFMPEG" "${X[@]}" "${V[@]}" "${A48[@]}" -map 0 -map 1 -map 1 -map 1 \
  -c:v libx265 -preset ultrafast -x265-params "log-level=error:keyint=10:bframes=2" -pix_fmt yuv420p \
  -c:a:0 ac3 -b:a:0 64k -ac:a:0 1 -metadata:s:a:0 language=eng -disposition:a:0 default \
  -c:a:1 flac -ac:a:1 1 -metadata:s:a:1 language=fra -disposition:a:1 forced \
  -c:a:2 libvorbis -q:a:2 0 -ac:a:2 1 -metadata:s:a:2 language=deu -disposition:a:2 hearing_impaired+comment \
  -f matroska "$OUT_DIR/mkv_hevc_ac3_flac_vorbis.mkv"

# 5. AV1 + Opus with HDR/colour metadata
"$FFMPEG" "${X[@]}" -f lavfi -i testsrc2=size=64x64:rate=25:duration=1 \
  -f lavfi -i sine=frequency=440:sample_rate=48000:duration=1 \
  -map 0 -map 1 \
  -c:v libsvtav1 -preset 12 -g 10 -pix_fmt yuv420p \
  -color_primaries bt2020 -color_trc smpte2084 -colorspace bt2020nc -color_range tv \
  -c:a libopus -b:a 32k -ac 1 \
  -f matroska "$OUT_DIR/mkv_av1_opus.mkv"

# 6. Live-style unknown-size Segment and Clusters, no Cues
"$FFMPEG" "${X[@]}" "${V[@]}" "${A48[@]}" -map 0 -map 1 \
  "${H264[@]}" -c:a aac -b:a 32k -ac 1 \
  -f matroska -live 1 -cluster_size_limit 4096 -write_crc32 0 \
  "$OUT_DIR/mkv_live_no_cues.mkv"

# 7. Subtitles (SRT + ASS) + font attachment + cover-art JPEG attachment
cat > "$WORK_DIR/sub.srt" <<'EOF'
1
00:00:00,200 --> 00:00:00,900
First subtitle line

2
00:00:01,100 --> 00:00:01,800
Second subtitle line
EOF

cat > "$WORK_DIR/sub.ass" <<'EOF'
[Script Info]
ScriptType: v4.00+
PlayResX: 64
PlayResY: 64

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,TestFont,12,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1,0,2,2,2,2,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.25,0:00:00.95,Default,,0,0,0,,ASS line one
Dialogue: 0,0:00:01.15,0:00:01.85,Default,,0,0,0,,ASS line two
EOF

printf 'FAKE_TTF_FONT_DATA_FOR_TESTING_0123456789' > "$WORK_DIR/testfont.ttf"
"$FFMPEG" "${X[@]}" -f lavfi -i color=c=blue:s=16x16:d=0.04 -frames:v 1 -f mjpeg "$WORK_DIR/cover.jpg"

"$FFMPEG" "${X[@]}" "${V[@]}" -i "$WORK_DIR/sub.srt" -i "$WORK_DIR/sub.ass" \
  -map 0 -map 1 -map 2 \
  "${H264[@]}" -c:s:0 srt -c:s:1 ass \
  -metadata:s:s:0 language=eng -metadata:s:s:1 language=jpn \
  -attach "$WORK_DIR/testfont.ttf" -metadata:s:t:0 mimetype=application/x-truetype-font -metadata:s:t:0 filename=testfont.ttf \
  -attach "$WORK_DIR/cover.jpg" -metadata:s:t:1 mimetype=image/jpeg -metadata:s:t:1 filename=cover.jpg \
  -f matroska "$OUT_DIR/mkv_subs_attach.mkv"

# 8. Laced audio + header-stripping / zlib ContentEncoding (via mkvmerge if available)
if command -v "$MKVMERGE" >/dev/null 2>&1; then
  "$FFMPEG" "${X[@]}" "${A48[@]}" -c:a ac3 -b:a 64k -ac 1 -f ac3 "$WORK_DIR/tone.ac3"
  "$FFMPEG" "${X[@]}" "${A48[@]}" -c:a libmp3lame -b:a 64k -ac 1 -f mp3 "$WORK_DIR/tone.mp3"
  # mkvmerge laces audio frames by default (EBML/Xiph/fixed lacing)
  "$MKVMERGE" -q -o "$OUT_DIR/mkv_laced_audio.mkv" "$WORK_DIR/tone.ac3" "$WORK_DIR/tone.mp3"
  # Explicit zlib compression on audio track
  "$MKVMERGE" -q -o "$OUT_DIR/mkv_zlib_comp.mkv" --compression 0:zlib "$WORK_DIR/tone.ac3"
  # HDR10 whose brightness is only in the pictures, not in the header
  hdr="hdr10=1:repeat-headers=1:colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc:max-cll=1000,400"
  hdr+=":master-display=G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)L(10000000,50)"
  "$FFMPEG" "${X[@]}" -f lavfi -i testsrc2=size=160x96:rate=12:duration=3 -c:v libx265 -pix_fmt yuv420p10le -crf 38 \
    -x265-params "log-level=none:info=0:keyint=12:min-keyint=12:$hdr" -f hevc "$WORK_DIR/hdr.hevc"
  "$MKVMERGE" -q --default-duration 0:12fps -o "$OUT_DIR/hdr_in_picture.mkv" "$WORK_DIR/hdr.hevc"
fi

# 9. Damaged Matroska: corrupt bytes inside the second Cluster to test resync
python3 - "$OUT_DIR/mkv_h264_aac.mkv" "$OUT_DIR/mkv_damaged.mkv" <<'PY'
import sys

src, dst = sys.argv[1:3]
data = bytearray(open(src, "rb").read())
CLUSTER_ID = b"\x1f\x43\xb6\x75"
positions = []
start = 0
while True:
    idx = data.find(CLUSTER_ID, start)
    if idx == -1:
        break
    positions.append(idx)
    start = idx + 4

if len(positions) >= 3:
    # Corrupt 32 bytes inside the second Cluster (after its header/timestamp)
    corrupt_at = positions[1] + 24
    for i in range(corrupt_at, min(corrupt_at + 32, positions[2])):
        data[i] = 0xFF
elif len(positions) >= 2:
    corrupt_at = positions[0] + 24
    for i in range(corrupt_at, min(corrupt_at + 32, positions[1])):
        data[i] = 0xFF

open(dst, "wb").write(data)
PY

# 10. Longer seek fixtures in SCRATCH_DIR (15s, with Cues and without Cues)
"$FFMPEG" "${X[@]}" -f lavfi -i testsrc2=size=64x64:rate=25:duration=15 \
  -f lavfi -i sine=frequency=440:sample_rate=48000:duration=15 \
  -map 0 -map 1 -c:v libx264 -preset veryfast -g 25 -bf 2 -pix_fmt yuv420p -x264-params bitexact=1 \
  -c:a aac -b:a 32k -ac 1 \
  -f matroska "$SCRATCH_DIR/mkv_seek_long.mkv"

"$FFMPEG" "${X[@]}" -f lavfi -i testsrc2=size=64x64:rate=25:duration=15 \
  -f lavfi -i sine=frequency=440:sample_rate=48000:duration=15 \
  -map 0 -map 1 -c:v libx264 -preset veryfast -g 25 -bf 2 -pix_fmt yuv420p -x264-params bitexact=1 \
  -c:a aac -b:a 32k -ac 1 \
  -f matroska -live 1 -cluster_size_limit 8192 -write_crc32 0 \
  "$SCRATCH_DIR/mkv_seek_long_nocues.mkv"

# Generate ffprobe expectations for every committed fixture (run inside the
# fixture directory on the bare filename so no local paths appear in the JSON).
probe_full() {
  local f="$1"
  local dir base
  dir="$(dirname "$f")"
  base="$(basename "$f")"
  (cd "$dir" && "$FFPROBE" -v error -show_format -show_streams -show_chapters -show_packets \
    -show_data_hash adler32 -of json "$base") > "${f}.ffprobe.json"
}

probe_seek() {
  local f="$1"
  local t="$2"
  local dir base
  dir="$(dirname "$f")"
  base="$(basename "$f")"
  (cd "$dir" && "$FFPROBE" -v error -read_intervals "${t}%+#5" -show_packets \
    -show_data_hash adler32 -of json "$base") > "${f}.seek.json"
}

for f in "$OUT_DIR"/*.mkv "$OUT_DIR"/*.webm; do
  [ -e "$f" ] || continue
  probe_full "$f"
done

probe_seek "$OUT_DIR/mkv_h264_aac.mkv" 0.8
probe_seek "$OUT_DIR/mkv_cues_front.mkv" 0.8
probe_seek "$OUT_DIR/webm_vp9_opus.webm" 0.8
probe_seek "$OUT_DIR/mkv_live_no_cues.mkv" 0.8

probe_full "$SCRATCH_DIR/mkv_seek_long.mkv"
probe_seek "$SCRATCH_DIR/mkv_seek_long.mkv" 7.5
probe_full "$SCRATCH_DIR/mkv_seek_long_nocues.mkv"
probe_seek "$SCRATCH_DIR/mkv_seek_long_nocues.mkv" 7.5

echo "Fixtures generated in $OUT_DIR and $SCRATCH_DIR"

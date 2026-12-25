#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "$0")/.." && pwd)"
OUT_DIR="$ROOT_DIR/crates/huitzil-hls/tests/fixtures"
rm -rf "$OUT_DIR"
mkdir -p "$OUT_DIR"/{ts_vod,fmp4_vod,discontinuity,discontinuity_pids,byterange,define_queryparam,nominal_extinf,gap,encrypted}

# 1. TS VOD: H.264 + AAC, 3 x 2s segments (small 160x120 @ 15fps).
ffmpeg -v error -y \
  -f lavfi -i "testsrc2=size=160x120:rate=15:duration=6" \
  -f lavfi -i "sine=frequency=440:sample_rate=44100:duration=6" \
  -c:v libx264 -preset ultrafast -tune zerolatency -profile:v baseline -g 30 -keyint_min 30 -sc_threshold 0 -b:v 80k \
  -c:a aac -b:a 32k -ac 1 \
  -f hls -hls_time 2 -hls_playlist_type vod \
  -hls_segment_filename "$OUT_DIR/ts_vod/seg%d.ts" \
  "$OUT_DIR/ts_vod/index.m3u8"

# 2. fMP4 VOD with EXT-X-MAP: H.264 + AAC, 3 x 2s segments.
ffmpeg -v error -y \
  -f lavfi -i "testsrc2=size=160x120:rate=15:duration=6" \
  -f lavfi -i "sine=frequency=440:sample_rate=44100:duration=6" \
  -c:v libx264 -preset ultrafast -tune zerolatency -profile:v baseline -g 30 -keyint_min 30 -sc_threshold 0 -b:v 80k \
  -c:a aac -b:a 32k -ac 1 \
  -f hls -hls_time 2 -hls_playlist_type vod -hls_segment_type fmp4 \
  -hls_fmp4_init_filename "init.mp4" \
  -hls_segment_filename "$OUT_DIR/fmp4_vod/seg%d.m4s" \
  "$OUT_DIR/fmp4_vod/index.m3u8"

# 3. Discontinuity with restarted timestamps: two 2s TS runs with EXT-X-DISCONTINUITY.
ffmpeg -v error -y \
  -f lavfi -i "testsrc2=size=160x120:rate=15:duration=2" \
  -f lavfi -i "sine=frequency=440:sample_rate=44100:duration=2" \
  -c:v libx264 -preset ultrafast -tune zerolatency -profile:v baseline -g 30 -keyint_min 30 -sc_threshold 0 -b:v 80k \
  -c:a aac -b:a 32k -ac 1 \
  -f mpegts "$OUT_DIR/discontinuity/run0.ts"

ffmpeg -v error -y \
  -f lavfi -i "testsrc2=size=160x120:rate=15:duration=2" \
  -f lavfi -i "sine=frequency=880:sample_rate=44100:duration=2" \
  -c:v libx264 -preset ultrafast -tune zerolatency -profile:v baseline -g 30 -keyint_min 30 -sc_threshold 0 -b:v 80k \
  -c:a aac -b:a 32k -ac 1 \
  -f mpegts "$OUT_DIR/discontinuity/run1.ts"

cat > "$OUT_DIR/discontinuity/index.m3u8" <<'EOF'
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:0
#EXT-X-PLAYLIST-TYPE:VOD
#EXTINF:2.000000,
run0.ts
#EXT-X-DISCONTINUITY
#EXTINF:2.000000,
run1.ts
#EXT-X-ENDLIST
EOF

# 3b. Discontinuity where run1 uses different MPEG-TS PIDs (-mpegts_start_pid 0x0200).
ffmpeg -v error -y \
  -f lavfi -i "testsrc2=size=160x120:rate=15:duration=2" \
  -f lavfi -i "sine=frequency=880:sample_rate=44100:duration=2" \
  -c:v libx264 -preset ultrafast -tune zerolatency -profile:v baseline -g 30 -keyint_min 30 -sc_threshold 0 -b:v 80k \
  -c:a aac -b:a 32k -ac 1 \
  -mpegts_start_pid 0x0200 \
  -f mpegts "$OUT_DIR/discontinuity_pids/run1_altpid.ts"

cat > "$OUT_DIR/discontinuity_pids/index.m3u8" <<'EOF'
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:0
#EXT-X-PLAYLIST-TYPE:VOD
#EXTINF:2.000000,
../discontinuity/run0.ts
#EXT-X-DISCONTINUITY
#EXTINF:2.000000,
run1_altpid.ts
#EXT-X-ENDLIST
EOF

# 4. Byte-range playlist into a single concatenated TS file (uses implicit offset for seg1 & seg2).
cat "$OUT_DIR/ts_vod/seg0.ts" "$OUT_DIR/ts_vod/seg1.ts" "$OUT_DIR/ts_vod/seg2.ts" > "$OUT_DIR/byterange/all.ts"
SZ0="$(stat -c%s "$OUT_DIR/ts_vod/seg0.ts")"
SZ1="$(stat -c%s "$OUT_DIR/ts_vod/seg1.ts")"
SZ2="$(stat -c%s "$OUT_DIR/ts_vod/seg2.ts")"
cat > "$OUT_DIR/byterange/index.m3u8" <<EOF
#EXTM3U
#EXT-X-VERSION:4
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:0
#EXT-X-PLAYLIST-TYPE:VOD
#EXTINF:2.000000,
#EXT-X-BYTERANGE:${SZ0}@0
all.ts
#EXTINF:2.000000,
#EXT-X-BYTERANGE:${SZ1}
all.ts
#EXTINF:2.000000,
#EXT-X-BYTERANGE:${SZ2}
all.ts
#EXT-X-ENDLIST
EOF

# 5. EXT-X-DEFINE QUERYPARAM playlist (references ts_vod segments).
cat > "$OUT_DIR/define_queryparam/index.m3u8" <<'EOF'
#EXTM3U
#EXT-X-VERSION:11
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:0
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-DEFINE:QUERYPARAM="dir"
#EXTINF:2.000000,
../{$dir}/seg0.ts
#EXTINF:2.000000,
../{$dir}/seg1.ts
#EXTINF:2.000000,
../{$dir}/seg2.ts
#EXT-X-ENDLIST
EOF

# 6. Nominal (wrong) EXTINF playlist to exercise seek step-back.
# Real segments are 2s each (0-2s, 2-4s, 4-6s), but nominal EXTINF claims 1.0s each.
cat > "$OUT_DIR/nominal_extinf/index.m3u8" <<'EOF'
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:0
#EXT-X-PLAYLIST-TYPE:VOD
#EXTINF:1.000000,
../ts_vod/seg0.ts
#EXTINF:1.000000,
../ts_vod/seg1.ts
#EXTINF:1.000000,
../ts_vod/seg2.ts
#EXT-X-ENDLIST
EOF

# 7. GAP segment playlist.
cat > "$OUT_DIR/gap/index.m3u8" <<'EOF'
#EXTM3U
#EXT-X-VERSION:8
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:0
#EXT-X-PLAYLIST-TYPE:VOD
#EXTINF:2.000000,
../ts_vod/seg0.ts
#EXT-X-GAP
#EXTINF:2.000000,
missing.ts
#EXTINF:2.000000,
../ts_vod/seg2.ts
#EXT-X-ENDLIST
EOF

# 8. Encrypted playlist (rejected as unsupported).
cat > "$OUT_DIR/encrypted/index.m3u8" <<'EOF'
#EXTM3U
#EXT-X-VERSION:3
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:0
#EXT-X-PLAYLIST-TYPE:VOD
#EXT-X-KEY:METHOD=AES-128,URI="key.bin"
#EXTINF:2.000000,
../ts_vod/seg0.ts
#EXT-X-ENDLIST
EOF

# Generate expected ffprobe packet JSON (paths stripped) for playable parity fixtures.
dump_ffprobe() {
  local name="$1"
  local m3u8="$OUT_DIR/$name/index.m3u8"
  local json_out="$OUT_DIR/$name/expected_packets.json"
  ffprobe -v error -allowed_extensions ALL \
    -show_streams -show_packets -show_data_hash adler32 -of json "$m3u8" \
    | jq '{
        streams: [.streams[] | {index, id, codec_type, codec_name, time_base}],
        packets: [.packets[] | {stream_index, pts, dts, duration, size, flags, data_hash}]
      }' > "$json_out"
}

dump_ffprobe ts_vod
dump_ffprobe fmp4_vod
dump_ffprobe byterange
dump_ffprobe discontinuity

du -sh "$OUT_DIR"

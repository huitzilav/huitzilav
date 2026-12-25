#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
# Regenerates MPEG-TS black-box fixtures and their ffprobe expectations.
# Tiny fixtures (<100 KB each) go into crates/huitzil-container/tests/fixtures/ts/.
# Larger fixtures go into SCRATCH_DIR (default: "${TMPDIR:-/tmp}/huitzil-ts-fixtures").
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
OUT_DIR="${REPO_ROOT}/crates/huitzil-container/tests/fixtures/ts"
SCRATCH_DIR="${SCRATCH_DIR:-${TMPDIR:-/tmp}/huitzil-ts-fixtures}"
WORK_DIR="$(mktemp -d "${TMPDIR:-/tmp}/make-ts-fixtures.XXXXXX")"
trap 'rm -rf "$WORK_DIR"' EXIT

mkdir -p "$OUT_DIR" "$SCRATCH_DIR"

FFMPEG="${FFMPEG:-ffmpeg}"
FFPROBE="${FFPROBE:-ffprobe}"

X=(-y -v error -threads 1 -fflags +bitexact)
V=(-f lavfi -i testsrc2=size=64x64:rate=25:duration=2)
A48=(-f lavfi -i sine=frequency=440:sample_rate=48000:duration=2)
H264=(-c:v libx264 -preset veryfast -g 10 -bf 2 -pix_fmt yuv420p -x264-params bitexact=1)
M2TS=(-f mpegts -mpegts_m2ts_mode 1)

# 1. Standard 188-byte TS: H.264 (with B-frames) + AAC/ADTS
"$FFMPEG" "${X[@]}" "${V[@]}" "${A48[@]}" -map 0 -map 1 \
  "${H264[@]}" -c:a aac -b:a 32k -ac 1 -metadata:s:a:0 language=eng \
  -f mpegts "$OUT_DIR/ts_h264_aac.ts"

# 2. Standard 188-byte TS: HEVC + AC-3
"$FFMPEG" "${X[@]}" "${V[@]}" "${A48[@]}" -map 0 -map 1 \
  -c:v libx265 -preset ultrafast -x265-params "log-level=error:keyint=10:bframes=2" -pix_fmt yuv420p \
  -c:a ac3 -b:a 64k -ac 1 -metadata:s:a:0 language=eng \
  -f mpegts "$OUT_DIR/ts_hevc_ac3.ts"

# 3. 192-byte BDAV/M2TS: H.264 + AC-3
"$FFMPEG" "${X[@]}" "${V[@]}" "${A48[@]}" -map 0 -map 1 \
  "${H264[@]}" -c:a ac3 -b:a 64k -ac 1 \
  "${M2TS[@]}" "$OUT_DIR/m2ts_h264_ac3.m2ts"

# 4. E-AC-3 + MP2 + MP3 audio codecs with language metadata
"$FFMPEG" "${X[@]}" "${A48[@]}" \
  -map 0 -map 0 -map 0 \
  -c:a:0 eac3 -b:a:0 64k -ac:a:0 1 -metadata:s:a:0 language=eng \
  -c:a:1 mp2 -b:a:1 64k -ac:a:1 1 -metadata:s:a:1 language=fra \
  -c:a:2 libmp3lame -b:a:2 64k -ac:a:2 1 -metadata:s:a:2 language=deu \
  -f mpegts "$OUT_DIR/ts_eac3_mp2_mp3.ts"

# 5. Multiple programs in PAT
"$FFMPEG" "${X[@]}" "${V[@]}" "${A48[@]}" \
  -map 0 -map 1 -map 1 \
  "${H264[@]}" -c:a:0 aac -b:a:0 32k -ac:a:0 1 -c:a:1 mp2 -b:a:1 64k -ac:a:1 1 \
  -program "title=Prog1:program_num=1:st=0:st=1" \
  -program "title=Prog2:program_num=2:st=2" \
  -f mpegts "$OUT_DIR/ts_multi_program.ts"

# 6. Mid-stream PMT change (concatenating two streams with different audio PIDs/codecs)
"$FFMPEG" "${X[@]}" -f lavfi -i testsrc2=size=64x64:rate=25:duration=1 \
  -f lavfi -i sine=frequency=440:sample_rate=48000:duration=1 \
  -map 0 -map 1 "${H264[@]}" -c:a aac -b:a 32k -ac 1 \
  -mpegts_start_pid 0x100 -f mpegts "$WORK_DIR/part1.ts"
"$FFMPEG" "${X[@]}" -f lavfi -i testsrc2=size=64x64:rate=25:duration=1 \
  -f lavfi -i sine=frequency=660:sample_rate=48000:duration=1 \
  -map 0 -map 1 "${H264[@]}" -c:a mp2 -b:a 64k -ac 1 \
  -output_ts_offset 1 -mpegts_start_pid 0x200 -f mpegts "$WORK_DIR/part2.ts"
cat "$WORK_DIR/part1.ts" "$WORK_DIR/part2.ts" > "$OUT_DIR/ts_pmt_change.ts"

# 7. 33-bit PTS/DTS wrap-around (starts ~3 s before 2^33)
"$FFMPEG" "${X[@]}" "${V[@]}" "${A48[@]}" -map 0 -map 1 \
  "${H264[@]}" -c:a aac -b:a 32k -ac 1 \
  -output_ts_offset 95441 -f mpegts "$OUT_DIR/ts_wrap.ts"

# 7b. Opus-in-TS (stream_type 0x06 + Registration 'Opus' + Extension 0x7F tag 0x80)
"$FFMPEG" "${X[@]}" -f lavfi -i sine=frequency=440:sample_rate=48000:duration=1 \
  -c:a libopus -b:a 32k -ac 1 -metadata:s:a:0 language=eng \
  -f mpegts "$OUT_DIR/ts_opus.ts"

# 7c. HDMV TrueHD in M2TS (stream_type 0x83 with HDMV registration)
"$FFMPEG" "${X[@]}" -f lavfi -i sine=frequency=440:sample_rate=48000:duration=0.25 \
  -strict -2 -c:a truehd -ac 2 -metadata:s:a:0 language=eng \
  "${M2TS[@]}" "$OUT_DIR/m2ts_truehd.m2ts"

# 8 & 9. Re-cut H.264 PES boundaries (3 AUs per PES, and straddling PES boundaries) + damaged TS
python3 - "$OUT_DIR/ts_h264_aac.ts" "$OUT_DIR/ts_au_merge3.ts" "$OUT_DIR/ts_au_straddle.ts" "$OUT_DIR/ts_damaged.ts" <<'PY'
import sys

src_path, merge_path, straddle_path, damaged_path = sys.argv[1:5]
raw = open(src_path, "rb").read()
pkts = [raw[i:i+188] for i in range(0, len(raw), 188)]

def parse_ts(pkt):
    pusi = (pkt[1] & 0x40) != 0
    pid = ((pkt[1] & 0x1F) << 8) | pkt[2]
    afc = (pkt[3] >> 4) & 3
    off = 4
    if afc & 2:
        off += 1 + pkt[4]
    payload = pkt[off:] if (afc & 1) and off < 188 else b""
    return pid, pusi, payload

def extract_pes(pkts, target_pid):
    pes_list = []
    cur = bytearray()
    for p in pkts:
        pid, pusi, pl = parse_ts(p)
        if pid != target_pid or not pl:
            continue
        if pusi:
            if cur:
                pes_list.append(bytes(cur))
                cur.clear()
        cur.extend(pl)
    if cur:
        pes_list.append(bytes(cur))
    out = []
    for data in pes_list:
        hlen = 9 + data[8]
        out.append((data[:hlen], data[hlen:]))
    return out

def packetize(pid, payload, cc_ref):
    out = bytearray()
    first = True
    i = 0
    while i < len(payload) or first:
        chunk = payload[i:i+184]
        i += len(chunk)
        cc = cc_ref[0]
        cc_ref[0] = (cc + 1) & 0x0F
        hdr = bytearray([0x47, ((1 if first else 0) << 6) | ((pid >> 8) & 0x1F), pid & 0xFF])
        if len(chunk) < 184:
            hdr.append(0x30 | cc)
            af = 183 - len(chunk)
            hdr.append(af)
            if af > 0:
                hdr.append(0x00)
                hdr.extend(b"\xFF" * (af - 1))
        else:
            hdr.append(0x10 | cc)
        out.extend(hdr)
        out.extend(chunk)
        first = False
    return bytes(out)

def rewrite_video(pkts, new_pes_list, target_pid=0x100):
    # Replace video packets in place, keeping PAT/PMT and audio packets intact.
    non_vid = [p for p in pkts if (((p[1] & 0x1F) << 8) | p[2]) != target_pid]
    cc = [0]
    vid_bytes = b"".join(packetize(target_pid, h[:4] + b"\x00\x00" + h[6:] + body, cc) for h, body in new_pes_list)
    vid_pkts = [vid_bytes[i:i+188] for i in range(0, len(vid_bytes), 188)]
    # Emit PAT/PMT first (first 2 packets), then interleave video and audio roughly.
    head = non_vid[:2]
    rest = non_vid[2:]
    out = bytearray().join(head)
    vi = ai = 0
    while vi < len(vid_pkts) or ai < len(rest):
        if vi < len(vid_pkts):
            out += vid_pkts[vi]
            vi += 1
        if ai < len(rest):
            out += rest[ai]
            ai += 1
    return bytes(out)

vid_pes = extract_pes(pkts, 0x100)

# Merge 3 AUs per PES
merged = []
for i in range(0, len(vid_pes), 3):
    grp = vid_pes[i:i+3]
    merged.append((grp[0][0], b"".join(b for _, b in grp)))
open(merge_path, "wb").write(rewrite_video(pkts, merged))

# Straddle: shift PES boundaries 100 bytes forward into the next AU
straddled = []
carry = b""
for idx, (hdr, body) in enumerate(vid_pes):
    if idx == 0:
        straddled.append((hdr, body))
    else:
        cut = min(100, len(body))
        prev_h, prev_b = straddled[-1]
        straddled[-1] = (prev_h, prev_b + body[:cut])
        straddled.append((hdr, body[cut:]))
open(straddle_path, "wb").write(rewrite_video(pkts, straddled))

# Damaged TS: garbage prefix (17 bytes), TEI packet, duplicate CC packet, CC gap, mid-stream 19-byte garbage
dmg = bytearray(b"\xAA" * 17)
vid_indices = [idx for idx, p in enumerate(pkts) if ((((p[1] & 0x1F) << 8) | p[2]) == 0x100)]
gap_idx = vid_indices[len(vid_indices) // 2]
dup_idx = vid_indices[len(vid_indices) // 4]
tei_idx = vid_indices[len(vid_indices) // 3]
splice_idx = len(pkts) // 2

for idx, p in enumerate(pkts):
    b = bytearray(p)
    if idx == splice_idx:
        dmg.extend(b"\x55" * 19)
    if idx == tei_idx:
        tei_pkt = bytearray(b)
        tei_pkt[1] |= 0x80
        dmg.extend(tei_pkt)
    if idx >= gap_idx and ((((b[1] & 0x1F) << 8) | b[2]) == 0x100):
        b[3] = (b[3] & 0xF0) | ((b[3] + 1) & 0x0F)
    dmg.extend(b)
    if idx == dup_idx:
        dmg.extend(b)

open(damaged_path, "wb").write(dmg)
PY

# 10. Larger fixture in SCRATCH_DIR for timestamp-search seeking (15 s)
"$FFMPEG" "${X[@]}" -f lavfi -i testsrc2=size=64x64:rate=25:duration=15 \
  -f lavfi -i sine=frequency=440:sample_rate=48000:duration=15 \
  -map 0 -map 1 "${H264[@]}" -c:a aac -b:a 32k -ac 1 \
  -f mpegts "$SCRATCH_DIR/ts_seek_long.ts"

# Generate ffprobe expectations for all committed fixtures
for f in "$OUT_DIR"/*.ts "$OUT_DIR"/*.m2ts; do
  "$FFPROBE" -v error -show_format -show_streams -show_packets -show_data_hash adler32 \
    -of json "$f" \
    | jq --arg name "$(basename "$f")" 'if .format then .format.filename = $name else . end' \
    > "${f}.ffprobe.json"
done

# Generate ffprobe expectation for the scratch seek fixture (format + streams + seek probes)
"$FFPROBE" -v error -show_format -show_streams -of json \
  "$SCRATCH_DIR/ts_seek_long.ts" \
  | jq --arg name "ts_seek_long.ts" 'if .format then .format.filename = $name else . end' \
  > "$SCRATCH_DIR/ts_seek_long.ts.ffprobe.json"

# Generate seek expectations (ffprobe -read_intervals T%+#5) for key fixtures
make_seek_json() {
  local file="$1"
  local out="$2"
  shift 2
  local first=1
  {
    printf '{\n  "seeks": [\n'
    for t in "$@"; do
      if [ "$first" -eq 0 ]; then
        printf ',\n'
      fi
      first=0
      printf '    {"target_sec": "%s", "probe": ' "$t"
      "$FFPROBE" -v error -read_intervals "${t}%+#5" -show_packets -show_data_hash adler32 \
        -of json "$file"
      printf '}'
    done
    printf '\n  ]\n}\n'
  } > "$out"
}

make_seek_json "$OUT_DIR/ts_h264_aac.ts" "$OUT_DIR/ts_h264_aac.ts.seek.json" 0.0 0.5 1.5 5.0
make_seek_json "$OUT_DIR/m2ts_h264_ac3.m2ts" "$OUT_DIR/m2ts_h264_ac3.m2ts.seek.json" 0.5 1.5
make_seek_json "$OUT_DIR/ts_wrap.ts" "$OUT_DIR/ts_wrap.ts.seek.json" 0.5 1.5
make_seek_json "$SCRATCH_DIR/ts_seek_long.ts" "$SCRATCH_DIR/ts_seek_long.ts.seek.json" 0.0 3.0 7.5 14.5 20.0

echo "Fixtures generated successfully."

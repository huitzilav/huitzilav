#!/usr/bin/env bash
# SPDX-License-Identifier: MPL-2.0
set -euo pipefail
out=${1:-$(dirname "$0")}
mkdir -p "$out"
cd "$out"
font=$(fc-match -f '%{file}' 'Liberation Mono:style=Regular')
[[ ${font##*/} == LiberationMono-Regular.ttf ]]
cat > lines.srt <<'SRT'
1
00:00:00,100 --> 00:00:00,900
Line one

2
00:00:01,000 --> 00:00:02,100
Line two
SRT
cat > styled.ass <<'ASS'
[Script Info]
ScriptType: v4.00+
PlayResX: 160
PlayResY: 96

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Liberation Mono,12,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,1,0,2,4,4,4,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.10,0:00:00.90,Default,,0,0,0,,{\pos(80,40)\b1\c&H00FFFF&}Styled line
Dialogue: 0,0:00:01.00,0:00:02.10,Default,,0,0,0,,{\c&HFF8800&}Line two
ASS

encode() {
    local file=$1
    shift
    ffmpeg -nostdin -v error -y -fflags +bitexact "$@" -map_metadata -1 \
        -fflags +bitexact -flags "${flags:-+bitexact}" -threads 1 -t 2.2 "$file"
}
video=(-f lavfi -i testsrc2=s=160x96:r=24000/1001)
audio=(-f lavfi -i sine=frequency=440:sample_rate=48000)
avc=(-c:v libx264 -bf 0 -g 24)
for ext in mkv mp4 ts; do
    opts=()
    if [[ $ext == mp4 ]]; then opts=(-movflags +faststart); fi
    encode "avc.$ext" "${video[@]}" "${audio[@]}" "${avc[@]}" -c:a aac "${opts[@]}"
    if [[ $ext != ts ]]; then
        encode "hevc.$ext" "${video[@]}" "${audio[@]}" -c:v libx265 \
            -x265-params pools=none:frame-threads=1:log-level=error:bframes=0 -c:a eac3 "${opts[@]}"
    fi
done
for ext in mkv ts; do
    encode "truehd.$ext" "${audio[@]}" -af 'pan=5.1|FL=c0|FR=c0|FC=c0|LFE=c0|BL=c0|BR=c0' -c:a truehd -strict -2
    encode "dts.$ext" "${audio[@]}" -ac 2 -c:a dca -strict -2 -b:a 768k
    fields=(-f lavfi -i testsrc2=s=160x96:r=50 -vf tinterlace=interleave_top -field_order tt)
    flags=+ilme+ildct+bitexact encode "mpeg2-tff.$ext" "${fields[@]}" -c:v mpeg2video
    encode "avc-tff.$ext" "${fields[@]}" "${avc[@]}" -x264opts tff=1
done
encode styled.mkv "${video[@]}" -i styled.ass "${avc[@]}" -c:s ass -attach "$font" -metadata:s:t mimetype=font/ttf
encode lines.mkv "${video[@]}" -i lines.srt "${avc[@]}" -c:s srt
# A white sign with a black frame from 0.1 to 0.9 s, a yellow one from 0.95 s that goes at 2.1 s.
python3 - <<'PY'
from pathlib import Path
from struct import pack
def segment(ms, kind, body):
    return b'PG' + pack('>IIBH', ms * 90, 0, kind, len(body)) + body
def show(ms, number, y, colour):
    width, height = 64, 16
    edge, inside = b'\x02' * width, b'\x02' + bytes([0, 0x80 | width - 2, 1]) + b'\x02'
    rows = b''.join((inside if 0 < row < height - 1 else edge) + b'\0\0' for row in range(height))
    size = pack('>HH', width, height)
    return b''.join([
        segment(ms, 0x16, pack('>HHBHBBBB', 160, 96, 16, number, 0x80, 0, 0, 1) + pack('>HBBHH', 0, 0, 0, 48, y)),
        segment(ms, 0x17, pack('>BBHHHH', 1, 0, 0, 0, 160, 96)),
        segment(ms, 0x14, bytes([0, 0, 1, *colour, 255, 2, 16, 128, 128, 255])),
        segment(ms, 0x15, pack('>HBB', 0, 0, 0xc0) + len(size + rows).to_bytes(3, 'big') + size + rows),
        segment(ms, 0x80, b'')])
def clear(ms, number):
    return b''.join([
        segment(ms, 0x16, pack('>HHBHBBBB', 160, 96, 16, number, 0, 0, 0, 0)),
        segment(ms, 0x17, pack('>BBHHHH', 1, 0, 0, 0, 160, 96)),
        segment(ms, 0x80, b'')])
Path('signs.sup').write_bytes(show(100, 0, 8, (235, 128, 128)) + clear(900, 1)
                              + show(950, 2, 72, (210, 146, 16)) + clear(2100, 3))
PY
encode signs.mkv "${video[@]}" -copyts -i signs.sup "${avc[@]}" -c:s copy
encode languages.mkv "${audio[@]}" -map 0:a -map 0:a -map 0:a \
    -c:a:0 aac -c:a:1 ac3 -c:a:2 libopus \
    -metadata:s:a:0 language=eng -metadata:s:a:1 language=fra -metadata:s:a:2 language=spa \
    -disposition:a:0 default -disposition:a:1 forced -disposition:a:2 0
tone() {
    local name=$1
    shift
    ffmpeg -v error -y -f lavfi -i sine=sample_rate=48000:duration=0.32 -bitexact "$@" "$name"
}
tone tone.flac -c:a flac
python3 - <<'PY'
import pathlib, subprocess, json, struct
p = pathlib.Path('tone.flac').read_bytes()
frames = json.loads(subprocess.check_output(['ffprobe','-v','error','-show_packets','-of','json','tone.flac']))['packets']
table = b''.join(struct.pack('>QQH', f['pts'], int(f['pos'])-int(frames[0]['pos']), f['duration']) for f in frames)
pathlib.Path('table.flac').write_bytes(p[:42]+b'\x03'+len(table).to_bytes(3,'big')+table+p[42:])
PY
tone tone.opus -c:a libopus
tone vorbis.ogg -c:a libvorbis
tone flac.oga -c:a flac
tone pcm.wav -c:a pcm_s16le -write_bext 1
tone pcm24.wav -c:a pcm_s24le
tone float.wav -c:a pcm_f32le
tone surround.wav -ac 6 -c:a pcm_s16le
tone rf64.wav -rf64 always
tone dts.wav -ac 2 -c:a dca -strict -2 -b:a 768k

# AVI fixtures
avi_clip() {
    local name=$1
    shift
    ffmpeg -v error -y -f lavfi -i testsrc2=size=96x64:rate=10:duration=2 \
        -f lavfi -i sine=sample_rate=32000:duration=2 -threads:v 1 -g 5 \
        -fflags +bitexact -flags:v +bitexact -flags:a +bitexact "$@" "$name"
}
avi_clip visual.avi -c:v mpeg4 -vtag XVID -c:a libmp3lame -b:a 64k
avi_clip bframes.avi -c:v libx264 -bf 2 -c:a ac3 -b:a 96k
avi_clip odml.avi -c:v mjpeg -c:a pcm_s16le
# Reuse the two reserved strl slots for super indexes and replace idx1.
python3 - <<'PY'
from pathlib import Path
from struct import pack, iter_unpack, unpack_from
path = Path('odml.avi')
data = bytearray(path.read_bytes())
base = data.index(b'movi')
end = data.index(b'idx1', base)
rows = list(iter_unpack('<4sIII', data[end+8:]))
del data[end:]
slot = 0
for number, tag in enumerate((b'00dc', b'01wb')):
    slot = data.index(b'JUNK', slot)
    entries = [(offset+8, size) for kind, _, offset, size in rows if kind == tag]
    body = pack('<HBBI4sQI', 2, 0, 1, len(entries), tag, base, 0)
    body += b''.join(pack('<II', *entry) for entry in entries)
    duration = sum(n for _, n in entries)//2 if number else len(entries)
    data[slot:slot+4] = b'indx'
    data[slot+8:slot+48] = pack('<HBBI4s12xQII', 4, 0, 0, 1, tag, len(data), len(body)+8, duration)
    data += b'ix'+tag[:2]+pack('<I', len(body))+body
data[4:8] = pack('<I', len(data)-8)
path.write_bytes(data)
PY

# CEA-608. Insert line 21 pairs before the first slice of each picture in display order.
ffmpeg -nostdin -v error -y -f lavfi -i color=s=160x96:r=25:d=4 -threads 1 \
    -c:v mpeg2video -bf 0 -f mpeg2video blank.m2v
python3 - <<'PY'
from pathlib import Path

def parity(b):
    return b if b.bit_count() % 2 else b | 128

def service(field, start, codes, step=1):
    for frame, pair in enumerate(codes, start):
        frames.setdefault(start + (frame - start) * step, []).append(bytes([0xfc | field, *map(parity, pair)]))

frames = {}
# Two rows of eight cells starting in column 12. The backslash code is e acute.
service(0, 1, [(20,32), (20,46), (20,86), b'Bl', b'ue', b' s', b'ky',
               (20,118), b'Ca', b'f\\', b' s', b'un', (20,47)])
service(1, 5, [(21,32), (21,46), (20,118), b'Go', b'ld', (21,47)])
service(1, 31, [(21,44)])
service(0, 37, [(20,44), (20,37), (20,104), (17,46), b'Up'], step=0)
service(0, 63, [(20,45), (20,96), b'Go'], step=0)
service(0, 88, [(20,44)])
marker = b'\x00\x00\x01\x01'
pieces = Path('blank.m2v').read_bytes().split(marker)
assert len(pieces) == 101
with open('line21.m2v', 'wb') as out:
    out.write(pieces[0])
    for frame, piece in enumerate(pieces[1:]):
        if frame in frames:
            pairs = frames[frame]
            out.write(b'\x00\x00\x01\xb2GA94\x03' + bytes([0xc0 | len(pairs), 255]))
            out.write(b''.join(pairs) + b'\xff')
        out.write(marker + piece)
PY
for file in captions.mkv captions.mp4 captions.ts captions-hevc.mkv captions-mpeg2.ts; do
    opts=(-c:v libx264 -x264-params b-adapt=0)
    case $file in
        captions-hevc.mkv) opts=(-c:v libx265 -x265-params pools=none:frame-threads=1:log-level=error:b-adapt=0) ;;
        captions-mpeg2.ts) opts=(-c:v mpeg2video) ;;
    esac
    ffmpeg -nostdin -v error -y -fflags +bitexact -i line21.m2v -threads 1 -map_metadata -1 \
        -fflags +bitexact -flags +bitexact "${opts[@]}" -bf 2 -a53cc 1 "$file"
done
rm blank.m2v line21.m2v
# CC1 again as a track of its own, the only way FFmpeg writes one.
ffmpeg -nostdin -v error -y -fflags +bitexact -f lavfi -i 'movie=captions.ts[out+subcc]' -fflags +bitexact -i captions.mp4 \
    -map 1:v -map 0:s -c copy -map_metadata -1 -fflags +bitexact captions.mov

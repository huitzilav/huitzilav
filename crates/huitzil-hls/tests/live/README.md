Run this command for each format, with fmt=mpegts bf=0 g=4 and fmt=fmp4 bf=2 g=2.
Each file holds forty one-second byte ranges. The fMP4 has two keyframes per segment.

```
ffmpeg -f lavfi -i testsrc2=size=32x24:rate=4 -f lavfi -i anullsrc=r=16000:cl=mono -t 40 \
  -c:v libx264 -crf 36 -bf "$bf" -g "$g" -sc_threshold 0 -c:a aac -f hls -hls_time 1 \
  -hls_list_size 0 -hls_segment_type "$fmt" -hls_flags single_file "$fmt.m3u8"
```

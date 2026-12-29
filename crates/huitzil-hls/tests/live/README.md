Run this command for each format, with fmt=mpegts bf=0 g=4 and fmt=fmp4 bf=2 g=2.
Each file holds forty one-second byte ranges. The fMP4 has two keyframes per segment.

```
ffmpeg -f lavfi -i testsrc2=size=32x24:rate=4 -f lavfi -i anullsrc=r=16000:cl=mono -t 40 \
  -c:v libx264 -crf 36 -bf "$bf" -g "$g" -sc_threshold 0 -c:a aac -f hls -hls_time 1 \
  -hls_list_size 0 -hls_segment_type "$fmt" -hls_flags single_file "$fmt.m3u8"
```

For TS replace the audio input with `-f lavfi -i sine=r=16000 -af "aselect='gt(mod(t,1),0.45)'"` and add `-b:a 16k`.
The tone starts after the picture each second so the first primary timestamp precedes audio even during the longer complete-list probe.

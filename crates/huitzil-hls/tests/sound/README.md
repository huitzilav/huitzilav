One forty-second encode, remuxed three ways in each format. Sound starts 64 ms before the picture.
Run in an empty directory and keep the lists and their byte ranges. Discard source.mp4.

```sh
set -e
ffmpeg -loglevel error -y -f lavfi -i testsrc2=size=32x24:rate=4 -f lavfi -i anullsrc=r=16000:cl=mono \
  -t 40 -c:v libx264 -crf 36 -bf 2 -g 4 -sc_threshold 0 -c:a aac source.mp4
for fmt in mpegts fmp4; do
  for track in both video audio; do
    case "$track" in
      both) map=0; duration=1 ;;
      video) map=0:v; duration=1 ;;
      audio) map=0:a; duration=1.5 ;;
    esac
    ffmpeg -loglevel error -y -copyts -itsoffset 0.5 -i source.mp4 -map "$map" -c copy -f hls -hls_time "$duration" \
      -hls_list_size 0 -hls_segment_type "$fmt" -hls_flags single_file "$fmt-$track.m3u8"
  done
done
```

`fmp4-master.m3u8` is written by hand.

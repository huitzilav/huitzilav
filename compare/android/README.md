# Engine against Media3 on an Android device

A small app that hands the same films to three readers and times them: the engine, Media3's `MediaExtractorCompat` and Android's own
`MediaExtractor`. Nothing is decoded; every reader fills the same buffer in the same loop. Media3 is used as a finished library
(Maven, Apache-2.0) through its public interface; its source is not read (see [clean-room.md](../../docs/clean-room.md)).

| Arm (`arm=`) | Reader | Network client |
|---|---|---|
| `engine-hints` | engine | `HttpSource`: takes the demuxer's announcements |
| `engine-own` | engine | own connections (HTTP-D62): shared reader, no announcements |
| `media3-engine` | Media3 | `HttpEngine`: Media3's fastest here, needs Android 14 |
| `media3-okhttp`, `media3` | Media3 | OkHttp, `HttpURLConnection`: about 100 ms more for each skip |
| `platform` | Android's `MediaExtractor` | its own |

`engine`, `media3` and `platform` also read files on the device.

## Run

1. `build.sh` (its head lists what it needs), then `adb install -r app/build/outputs/apk/release/app-release.apk` and
   `adb shell cmd package compile -m speed -f dev.mediabench`. Without that step the Java readers run partly interpreted.
2. Copy the films to `/data/local/tmp/mb/` on the device: `film_4a.mkv`, `film_4a_front.mp4` and a short `warm.mp4`. Copy the server too, as `srv`
   (`$CARGO_TARGET_DIR/aarch64-linux-android/release/srv`). It runs on the device, so the USB link plays no part.
3. `python3 local.py open|cold|fresh|seek|coldseek|read|mem <rounds>` for files, `python3 net.py <name> <ms per request> <Mbit/s> <rounds> <film>` over HTTP.
4. `python3 sum.py local.jsonl` prints medians.
5. Same packets? Run the `list` job for `media3` and `engine`, save each `list.txt` as `list-<arm>.txt`, then `python3 cmp.py`.
6. Clean up: `adb uninstall dev.mediabench`, `adb shell rm -r /data/local/tmp/mb`.

Results: [benchmarks.md](../../docs/benchmarks.md#android-media3).

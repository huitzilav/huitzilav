# HuitzilAV against FFmpeg

A small program that opens the same film with HuitzilAV or with FFmpeg's `libavformat` and times it. Both are built into the one program, and
each side uses its own network code. Nothing is decoded. FFmpeg is used as a finished library through its public interface. Its source is not
read (see [clean-room.md](../../docs/clean-room.md)).

| Side | |
|---|---|
| `huitzil` | HuitzilAV with its fast reader, as in the [host guide](../../docs/host-guide.md#the-shortest-way) |
| `ffmpeg` | FFmpeg as it comes |
| `ffmpeg-keep` | FFmpeg with `multiple_requests=1`: it keeps connections open between requests |

For questions about HuitzilAV alone, four more sides are only used if `--sides` names them:

| Side | |
|---|---|
| `huitzil-c` | The same reader through the C interface (`huitzil_open_http`) |
| `huitzil-kept` | Another film from the same server ended 1.5 s before, and its connections are still open. Its memory counts too. |
| `huitzil-known` | The same, but the connections are gone. HuitzilAV still remembers how fast the server is. |
| `huitzil-late` | The app opens the film 250 ms after the file, for example because it sets up its screen first |

A network run does what a player does:

1. It opens the film and goes to the start. The clock stops when the first keyframe of the video arrives, the first packet that a decoder
   can turn into a picture.
2. It plays for a few seconds. Packets are read in real time, half a second ahead of the picture on the screen.
3. It skips to another place, waits for the keyframe there, and plays again. This repeats for every skip.

Both sides must land on the same keyframes. The summary lists every place where they did not.

Each run is a new program with a web server and a network of its own. The line has a set delay, speed and queue. The kernel's own TCP runs
over it. This part is [testing/servers/run.sh](../../testing/servers/README.md).

## What you need

- Linux with user namespaces that need no root (`unshare -Urn true` must work), and the kernel's `netem` queue
- Rust, and a C++20 compiler
- FFmpeg's development files, version 9.x. For HTTPS runs, FFmpeg must be built with TLS.
- nginx 1.25.1 or newer with its HTTP/2 and HTTP/3 modules, which most packages have
- `ip` and `tc` (iproute2), `ethtool`, `awk`, `openssl` and Python 3.9 or newer
- The `ffmpeg` program with `libx264`, to make the test film

## Build

```sh
export CARGO_TARGET_DIR=/path/for/build/output
./build.sh
```

This finds FFmpeg through `pkg-config`. To use an FFmpeg in a folder of its own, name the folder that has `include` and `lib` in it:
`FFMPEG=/path/to/ffmpeg ./build.sh`. The program is then `$CARGO_TARGET_DIR/compare-ffmpeg`. `CXX` chooses the compiler.

## Make a test film

The length matters. A long MP4 has a large index, and FFmpeg and HuitzilAV read it differently. These commands make a film of two hours with
four audio tracks and about 7 Mbit/s of H.264, once as MKV and once as MP4 with the index at the front. They encode two minutes and repeat
them. The two films need about 16 GB of space.

```sh
export WWW=/path/to/films
MINUTES=120   # an even number
ffmpeg -f lavfi -i "testsrc2=size=1920x1080:rate=24,noise=alls=12:allf=t" -f lavfi -i "sine=frequency=440:sample_rate=48000" -t 120 \
  -map 0:v -map 1:a -map 1:a -map 1:a -map 1:a -c:v libx264 -preset veryfast -pix_fmt yuv420p -b:v 7M -maxrate 10M -bufsize 20M -g 48 \
  -c:a ac3 -b:a 448k -ac 6 "$WWW/part.mkv"
ffmpeg -stream_loop $((MINUTES / 2 - 1)) -i "$WWW/part.mkv" -map 0 -c copy "$WWW/film.mkv"
ffmpeg -i "$WWW/film.mkv" -map 0 -c copy -movflags +faststart "$WWW/film.mp4"
```

Other films work too. The name has to end in `.mkv`, `.mp4` or `.ts`.

## Run over the network

nginx needs a certificate for `localhost`, even if only plain HTTP is measured. `WORK` is a folder for logs.

```sh
export WORK=/path/for/logs CERT=/path/for/certificate CA=$CERT/ca.der
cd "$CERT"
openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -days 90 -subj "/CN=test root" -keyout ca.key -out ca.pem
openssl req -newkey ec -pkeyopt ec_paramgen_curve:P-256 -nodes -subj "/CN=localhost" -keyout leaf.key -out leaf.csr
openssl x509 -req -in leaf.csr -CA ca.pem -CAkey ca.key -CAcreateserial -days 90 \
  -extfile <(printf 'subjectAltName=DNS:localhost\nbasicConstraints=CA:FALSE\n') -out leaf.pem
cat leaf.pem ca.pem > chain.pem
openssl x509 -in ca.pem -outform DER -out ca.der
```

Then, from this folder:

```sh
./run.py net film.mkv film.mp4
./sum.py results.jsonl
```

Without options, a run has a round trip of 50 ms, 100 Mbit/s and a queue of 1700 packets. It starts at 0 and at 600 s, watches 4 s, skips to
3300, 1500 and 5000 s, and does everything three times with each side. The films are named by their path in `WWW`. All of this can be set:

```sh
./run.py net film.mkv --protocol https --sides huitzil ffmpeg --delay 10 --rate 50 --queue 400 \
  --starts 0 1200 --watch 4 --skips 3000 60 4500 --repeat 5 --out https.jsonl
```

- `--delay` is the one-way time in ms, so half the round trip.
- All places have to be inside the film. Every repeat moves them on by 97 s (`--move`), so that one lucky place does not decide the result.
  A start at 0 stays at 0.
- `--versions old=/path/to/one/compare-ffmpeg new=/path/to/another` compares two builds of the program, to see what a change in HuitzilAV
  brings. Write down before the first run which result would be good enough, and repeat a gain at other places (`--starts`).
- `NGINX` and `TC` name the programs if they are not on the path.
- Results are added to the end of the file. Use a new file for a new comparison.
- Don't use the computer for anything heavy meanwhile. The runs go one after the other.

## Run with a local file

This reads every packet of a file as fast as possible. The file is read once beforehand, so that it is in memory. It has to fit in free memory.
Set `MINUTES` to 10 for such a film.

```sh
./run.py local /path/to/film.mkv --repeat 7 --out local.jsonl
./sum.py local.jsonl
```

## Read the output

`sum.py` prints one table for each film and line, with a column for each side. A cell has the median, the range and the number of values.

| Row | |
|---|---|
| `start`, `resume` | Time from opening the film to the first keyframe, from the beginning or from a later place |
| `skip` | Time from a skip to the keyframe there |
| `one second more` | Time from opening the film until one second of video has been read. Playback is in real time, so this is never less than about 0.4 s after the first keyframe. |
| `latest picture` | The furthest that a packet came after its picture was due. A few tens of ms are normal right after a start or skip, when nothing has been read ahead yet. Hundreds mean that the picture would have stopped. |
| `playback CPU` | Processor time of the whole program during playback, without the start and the skips |
| `peak memory` | Highest memory use, less what the program had before it opened the film |
| `time`, `CPU` | Local files: time and processor time for the whole file |

Below the tables are the places where the sides landed on different keyframes, or read a different number of packets or bytes, and all runs
that failed.

The results file has one line of JSON for each run. It also has the FFmpeg version (`ffmpeg_version`), the time without the first keyframe
(`open_ms`), where each skip landed, and the server's count of connections and requests (`server`). Check the version: the system may load
another FFmpeg than the one you built with.

If every FFmpeg run over HTTPS fails to open the film, that FFmpeg was built without TLS.

## Limits

- The line is simulated, and server and program share one computer. A real line has other traffic, loss and changing delay.
- Times end at a packet. A player also has to decode it, which takes the same time on both sides.
- FFmpeg runs with its default settings. By default it reads some packets of each track to learn about them (`avformat_find_stream_info`), as most
  players do. HuitzilAV takes this from the headers. A player that sets smaller limits for FFmpeg starts faster.
- HuitzilAV is told the place of a resume when it opens the film. FFmpeg's interface has no such setting, so it opens the film and then skips.
- HuitzilAV is told the format by the file name's ending. FFmpeg finds it out from the data.
- HuitzilAV reads further ahead than FFmpeg and makes many more, smaller requests. This costs processor time during playback, and memory
  with MKV. Both are in the table.
- Over HTTPS, HuitzilAV uses HTTP/2 and checks the certificate against `CA`. FFmpeg uses HTTP/1.1 and does not check the certificate,
  which saves it a little work.
- Memory counts the whole program, including parts of FFmpeg that both sides load.
- A generated film is more regular than a real one. Compare several films before you draw conclusions.

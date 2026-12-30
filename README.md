<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo-dark.svg">
    <img src="assets/logo-light.svg" alt="HuitzilAV" width="420">
  </picture>
</p>

HuitzilAV opens, streams and seeks video files. It is written in Rust and made for apps that play films from a media server over the internet, where every
extra request is a wait. It hands out compressed packets with exact times, and your app passes them to the device's own decoder. For sound it has decoders of its own.

*Huitzilin* is Nahuatl for hummingbird.

> [!WARNING]
> **Early version.** Anything may change at any time, names and interfaces included. The crates are not on crates.io.

## What it does

- **Reads** MP4 (also fragmented), Matroska and WebM, MPEG-TS, HLS, AVI, WAV, Ogg, FLAC and raw audio streams.
- **Subtitles:** SRT, WebVTT, ASS and SSA, and PGS (`.sup`), as separate files or inside a film. It also draws them: the image formats PGS, DVD and DVB on its own, and
  SRT, WebVTT and the bare words of ASS together with a text renderer that your app brings, also CEA-608 closed captions from inside H.264, HEVC and MPEG-2 video.
- **Sound:** turns PCM, FLAC, ALAC, MP1, MP2, MP3, Vorbis and Opus into samples. The lossless formats come out exactly as from FFmpeg, the others with differences far below what can be heard. You
  can plug in a decoder of your own for the rest. Ready adapters connect other Rust libraries for AAC and Dolby TrueHD. A converter turns the samples of any decoder into the speakers and the rate of your output.
- **Network:** HTTP/1.1, with reading ahead, retries and logins that expire. The fast reader adapts to the line and the server and can also use HTTP/2 and, as a build option, HTTP/3. All three
  are off by default.
- **Damaged files:** it leaves out what is broken, reports it and goes on.
- **For Rust,** and for every language that can call C.

**What it doesn't do:** decode video, convert files, edit, play sound or display anything. It has no DRM and no switching between HLS qualities
or audio renditions during playback. If you need any of these,
FFmpeg or your platform's player is the better choice.

## How fast is it?

<img src="assets/ffmpeg-comparison.png" alt="Bar charts comparing HuitzilAV and FFmpeg 9.1 when starting, resuming and skipping in a two-hour film. HuitzilAV is quicker in all three. It needs more memory and processor time for MKV, and less of both for MP4." width="800">

Starting, resuming and skipping are quicker than with FFmpeg's own network code. FFmpeg mostly needs less processor time, and less memory for MKV files. The
[benchmarks](docs/benchmarks.md) have more lines and films, a comparison with Android's players, and how to repeat the measurements. They use the fast reader with
its own connections, which is off by default (see the Rust example below).

## Try it

You need [Rust](https://rustup.rs) 1.85 or newer. Only the current stable version is tested.

```sh
git clone https://github.com/huitzilav/huitzilav
cd huitzilav
# Tracks and length
cargo run --release -p huitzil-probe -- film.mkv
# 20 packets, starting at ten minutes
cargo run --release -p huitzil-probe -- --seek 600 --packets 20 film.mkv
# The first minute of a sound track as a WAV file
cargo run --release -p huitzil-probe -- --duration 60 --decode sound.wav film.mkv
# From a server, with the number of requests
cargo run --release -p huitzil-probe -- --stats https://example.org/index.m3u8
```

[huitzil-probe](crates/huitzil-probe/README.md) has more options. It uses the default reader. For the fast one, take the example below.

### In Rust

```rust
let client = HttpClient::new(&HttpClientConfig::default())?;
let mut config = HttpConfig::new("https://example.org/film.mkv");
config.own_connections = true; // the fast reader, off by default
config.http2 = true; // used if the server offers it
let reader = Arc::new(SharedReader::new(&client, config));
reader.open()?;

let mut film = AnyDemuxer::open("mkv", reader.view(0), HeapAllocator, Limits::default())?;
film.seek(600_000_000)?; // microseconds
while let Some(packet) = film.read_packet()? {
    // Hand packet.data to the decoder.
}
```

The whole program is in [packets.rs](crates/huitzil-transport-http/examples/packets.rs):

```sh
cargo run --release -p huitzil-transport-http --example packets -- https://example.org/film.mkv 600
```

### In C

Build the library with `cargo build --release -p huitzil-capi`, include [huitzil.h](crates/huitzil-capi/include/huitzil.h) and link with `-lhuitzil`. The app
can supply bytes through a callback or use the built-in [HTTP reader](crates/huitzil-capi/examples/network.c). [packets.c](crates/huitzil-capi/examples/packets.c) is a small complete program, [sound.c](crates/huitzil-capi/examples/sound.c) decodes
the sound of a film, [subtitles.c](crates/huitzil-capi/examples/subtitles.c) draws a subtitle, and [the C interface](docs/capi.md) explains the rules.

## What is where

| Folder | Contents |
|---|---|
| `crates/huitzil-core` | The types everything shares: byte sources, tracks, packets, limits |
| `crates/huitzil-container` | All file formats and subtitles |
| `crates/huitzil-audio` | Sound decoders |
| `crates/huitzil-audio-adapters` | Connects sound decoders from other libraries |
| `crates/huitzil-audio-convert` | Changes sample form, speakers and rate of decoded sound |
| `crates/huitzil-subtitles` | Draws subtitles and CEA-608 closed captions |
| `crates/huitzil-hls` | HLS playlists and segments |
| `crates/huitzil-transport-http` | The network readers |
| `crates/huitzil-capi` | The C library |
| `crates/huitzil-packet-source` | HLS, MKV and MP4 for apps whose player is built on FFmpeg |
| `crates/huitzil-probe`, `crates/huitzil-bench` | Tools |
| [`player`](player/README.md) | Linux player and scripted playback tests |
| `fuzz`, `testing`, `compare` | Fuzz targets, tests against real web servers, comparisons with other players |

Good places to start reading:

- [Host guide](docs/host-guide.md): how an app should use the engine, with notes on Silo, Jellyfin and Plex
- [Architecture](docs/architecture.md): how the parts fit together, and why
- [Known issues](docs/known-issues.md): what doesn't work yet
- `docs/rules/`: every decision about a format or the network, with its source and its test

## Where it runs

| System | State |
|---|---|
| Linux | Developed and tested here |
| Xbox | Real films, inside Bale |
| Android | Compared with other readers on one phone. The C library builds for 64-bit and 32-bit ARM after every push |
| Windows | The tests pass after every push. No app outside the Xbox has used it |
| macOS | The tests pass on a Mac with an Intel processor. No app has used it |
| iOS, tvOS | Not tested. The parsers use no system functions, the network code does |

The first app to use it is Bale, a client for the Silo media server on Xbox. The engine itself is not tied to a server or a platform.

## Tests

```sh
cargo test --workspace --all-features      # needs a C compiler
cargo clippy --workspace --all-targets --all-features -- -D warnings
cargo deny check                           # licences and known problems of the dependencies (cargo install cargo-deny)
```

[GitHub runs these](https://github.com/huitzilav/huitzilav/actions/workflows/checks.yml) after every push to `main` on Linux and Windows, and once a week on a Mac too. A few network tests work with real time limits and can fail on a very busy computer. [cargo-nextest](https://nexte.st) repeats those by itself. [Fuzzing](fuzz/README.md) and [tests with real web servers](testing/servers/README.md)
have their own pages.

## How it was written

AI agents wrote nearly all of the code, tests and documents here: GPT, Claude and Gemini. One person directs the project and makes the decisions. The
measurements come from real runs, and the documents also say where something is slower or didn't work.

Nobody read the source code of FFmpeg for this project. The parsers and the PCM, FLAC and Vorbis decoders follow public specifications and what other programs do from the outside. Three sound decoders are
translations of code whose licence allows it: ALAC comes from Apple's reference decoder, MP1, MP2 and MP3 come from [minimp3](https://github.com/lieff/minimp3), and Opus comes from [libopus](https://opus-codec.org). The only other media project whose code was read is Silo,
the server the engine was first made for, and nothing was copied from it. The MKV and MPEG-TS parsers had predecessors in another app whose author had looked into FFmpeg, so they were written again from scratch. [Clean-room rules](docs/clean-room.md)
and [provenance](docs/provenance.md) have the details.

## Contributing

Bug reports are very welcome, code isn't accepted yet. [CONTRIBUTING.md](CONTRIBUTING.md) says what helps, and [SECURITY.md](SECURITY.md) how to report a security problem.

## Licence

[Mozilla Public License 2.0](LICENSE). You may use the engine in apps with any licence. If you change its files and pass them on, those files stay under this licence.
The three translated sound decoders also keep the licence of their origin, Apache-2.0 for ALAC, CC0 for MP3 and BSD-3-Clause for Opus. The texts are in [LICENSES](LICENSES).
The MPL covers the code and the patents of its contributors. It gives no rights to patents that others may hold on formats such as Dolby, DTS or HEVC. The engine
reads such streams and doesn't decode them.

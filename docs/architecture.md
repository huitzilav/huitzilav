# Architecture

HuitzilAV is a media engine for streaming players, written in Rust. It reads media files and streams and hands out packets. It can also decode PCM, FLAC, ALAC, MP1, MP2, MP3, Vorbis and Opus sound.
This page describes what is in the repository today and why it is built that way.

## Scope

| Part | What the engine does | What matters for streaming |
|---|---|---|
| Format detection | Recognises a format from its first bytes and reads track details from the headers. Never decodes to learn them | Opening costs few requests |
| Demuxers | MP4 (fragmented and regular), Matroska and WebM, MPEG-TS and M2TS, FLAC, Ogg, WAV, AVI, raw audio | Forward-only sources work, damaged data is skipped |
| Audio | Decodes PCM, FLAC, ALAC, MP1, MP2, MP3, Vorbis and Opus packets into interleaved floating-point samples | Reuses buffers and applies cuts at the output rate |
| HLS | Reads playlists, chains TS and fMP4 segments, seeks | One stream across segments, growing and rolling lists |
| HTTP | Ranged reads with a cache, read-ahead, retries, progressive streams | Few requests and short waits |
| Subtitle files | SRT, WebVTT, ASS and SSA files. Also splits PGS (`.sup`) files into display sets | One subtitle path for files and embedded tracks |
| Drawing subtitles | Turns PGS, DVD and DVB subtitles into images, and the lines of SRT, WebVTT, ASS and CEA-608 into a script for a text renderer that the host brings | The server never has to burn subtitles into the picture |
| C interface | One header for hosts that are not written in Rust | |

Hosts can pass sound packets to [huitzil-audio](rules/audio.md), [from C too](capi.md#sound-decoders). It handles cuts and settings changes for built-in and host-supplied decoders.
The host handles video decoding and display. `huitzil-subtitles` hands it finished images with their places, which it lays over the film.
A track says whether its H.264 or HEVC packets are Annex B or length-prefixed, and carries the decoder configuration the file has.

No crate in the workspace links FFmpeg. Its programs are run separately, to produce reference output and for the benchmarks.

## Layers

1. **Host:** server interface, login, addresses, playback decisions, video decoding and display.
2. **Transport:** fetching, cache, read-ahead and retries. It gets hints about what the demuxer will read.
3. **Demuxers:** parsing only. They see bytes at positions and never open a socket.

HTTP is part of the project but not of the demuxers. A host can use `huitzil-transport-http`, or put its platform's own HTTP client
behind the same interface.

## Crates

| Crate | Contents | Uses |
|---|---|---|
| `huitzil-core` | `ByteSource`, `Allocator`, `TransportHint`, `Track`, `CodecConfig`, `Packet`, `Limits`, `Diagnostic`, and `SeekSlot` for seeks from another thread | nothing |
| `huitzil-container` | All container and subtitle demuxers, one cargo feature per format. `detect_format` names a format, `AnyDemuxer` opens it | `huitzil-core` |
| `huitzil-hls` | Playlist parser and `HlsDemuxer`. The host fetches through `SegmentFetcher` | core, container |
| `huitzil-transport-http` | `HttpSource` and `SharedReader` over HTTP/1.1, optionally HTTP/2 and HTTP/3 | core |
| `huitzil-capi` | The C interface with its header `huitzil.h`. See [capi.md](capi.md) | core, audio, container, HLS, subtitles |
| `huitzil-packet-source` | An HLS worker thread with a packet queue behind a small C table. See [its rules](rules/packet-source.md) | `huitzil-capi`, optionally `huitzil-transport-http` |
| `huitzil-audio` | `AudioDecoder`, the `Codec` and `Decoder` traits and the default features `pcm`, `flac`, `alac`, `mp3`, `vorbis` and `opus` | core |
| `huitzil-audio-adapters` | `Ruaac` and `FdkAac` for AAC, `OpusPure` for Opus and `TrueHd` for Dolby TrueHD and MLP, each behind a feature that is off by default. See [its rules](rules/audio-adapters.md) | core, audio |
| `huitzil-audio-convert` | `Converter`, which turns decoded sound into 32-bit floats for the speakers and the rate of the output. See [its rules](rules/audio-convert.md) | audio, only for the format |
| `huitzil-subtitles` | `Subtitles`, which draws one track, and the `TextRenderer` trait for letters. See the rules for [images](rules/subtitle-images.md), [DVB](rules/subtitle-images-dvb.md), [text](rules/subtitle-text.md) and [closed captions](rules/closed-captions.md) | core |
| `huitzil-probe` | Command line tool that shows tracks and packets and exports sound to WAV | core, audio, container, HLS, HTTP |
| `huitzil-bench` | Benchmarks against FFmpeg's programs over a local test server | core, container, HLS, HTTP, C interface as an option |

HTTP/2 is compiled in by default but has to be switched on in `HttpConfig`. HTTP/3 also needs the cargo feature `http3`.
See [http2.md](http2.md) and [http3.md](http3.md).

The fuzz targets live in `fuzz/`, outside the workspace.

## The byte source

Everything the engine reads comes through `ByteSource`:

- `read_at(offset, buf)` reads at a position. Short reads are fine and zero means the end.
- `size()` is the length if it is known.
- `seekable()` says whether earlier positions can be read again. On a forward-only source the engine never asks for bytes before those it has already consumed.
- `aborted()` lets the host stop a long operation.
- `resident(offset, len)` says whether a range can be read without waiting.
- `hint(TransportHint)` tells the transport what comes next.

The hints are:

| Hint | Meaning |
|---|---|
| `WillRead` | These bytes are read next, now or soon |
| `IndexAt` | The seek index is here |
| `SeekTarget` | A seek chose this place |
| `Landing` | Reading resumes here once the announced index has arrived |
| `Sequential` | No more jumps are expected, so read ahead |
| `Keep` | Needed repeatedly. Load it behind other work and keep it |

A transport may ignore them. They only save time.

Payload memory comes from the host's `Allocator`, so it can be the decoder's own buffer. MP4 and Matroska can read a payload straight
into it. MPEG-TS has to assemble payloads from small packets first and then copies them. Copies are kept low because they can be expensive on a
device: on an Xbox Series X, memory copies were measured 3.6 to 4 times slower about 10 seconds after the last controller input, which is the
normal state during playback.

### Seeking a forward-only source

Some servers generate a stream while they send it, so earlier or later bytes can't be requested. There `seek` returns `NeedsReopen` with a time.
The host asks the server for a new response from that time and calls `resume`. `Timeline` says whether the new stream keeps the original clock
or starts at a given time. The tracks have to match. HLS handles its own seeks, and text subtitles are held in memory, so neither needs this.

## Principles

1. **The demuxers are synchronous and pull-based.** They run on the caller's thread, start no threads and keep no global mutable state.
2. **Input goes through a positional callback.** A source says itself whether it can seek.
3. **The demuxers say what they will read.** The transport decides how to fetch it.
4. **Copies are bounded.** Payloads go into memory the host supplies.
5. **Buffers sized by input have a configured limit.** `Limits` covers packets, headers, indexes, playlists, scans and tracks.
6. **Damaged data costs as little as possible.** The demuxer reports it and goes on at the next cluster, fragment or sync point.
7. **No `unsafe` in the parsers.** Only `huitzil-capi` and `huitzil-packet-source` contain it. All other library crates have `#![forbid(unsafe_code)]`.
8. **A size read from a file is never trusted.** It is checked against the limit first, and large buffers are allocated in a way that can fail.
   A damaged size gives an error, not an abort for lack of memory.

## Behaviour rules

The goal is that real files play. The engine does not claim conformance to a specification. The free specifications cover only part of
each format, and some real files break them. So the rule is: **every behaviour has a source and a test.**

- Each format has a table in `docs/rules/`. An entry has an ID such as `MKV-D36`, says what the engine does and why, and names its source and its test.
- A source is a public specification, output from running a program such as `ffprobe`, a real file, a behaviour description, or a choice of our own.
- The code cites the ID where it applies the rule.
- There is no strict mode. The parsers always tolerate what they can, so there is one path to test.
- Recovery and tolerance rules can report a `Diagnostic` with rule ID, position and track. A host can log it, show it or ignore it.

This also keeps workarounds visible. One with its own ID and test can be changed without breaking files that already played.

The Matroska and MPEG-TS demuxers were written from behaviour descriptions, [matroska.md](behaviour/matroska.md) and
[mpeg-ts.md](behaviour/mpeg-ts.md), by an author who had not seen the code behind them. [clean-room.md](clean-room.md) explains the procedure
and [provenance.md](provenance.md) lists the sources.

## Limits and robustness

`Limits::default()` allows for example 32 MiB per packet, 16 MiB for a fully read MP4 box, 64 tracks, 16 MiB for a playlist and 32 MiB of packets
held during an HLS seek. The [host guide](host-guide.md) says which ones a small device may want to lower. These are upper bounds against damaged input.
The HTTP cache and stream buffer have their own settings in `HttpConfig`.

The parsers have fuzz targets, which also try short reads, interruptions and forward-only sources. Some small functions are checked with the model checker [Kani](kani.md).

## Threads

- The demuxers, HLS and the C interface start no threads. One thread at a time uses a demuxer or a handle.
- `huitzil-transport-http` starts threads for fetching and read-ahead.
- `huitzil-packet-source` starts one worker thread per stream.
- For scrubbing, `SeekSlot` keeps only the newest seek target, and the transport's `Interrupter` ends a read that is no longer needed.

## Out of scope

| Feature | Why | What happens |
|---|---|---|
| Switching between HLS qualities | Which quality to play is the player's decision. Media servers such as Silo, Jellyfin and Plex usually serve one per stream | A master playlist with one variant is followed. Several variants or separate audio are "unsupported" |
| Encrypted streams and DRM | Not needed for the servers the engine was built for | HLS returns "unsupported". Matroska leaves out encrypted tracks. In MP4 there is no check yet: an encrypted track appears with an unknown codec |

## Not there yet

These are possible later additions. No code for them exists:

- packaging streams as fMP4, for system players that only accept a container
- packing audio for passthrough to a receiver (IEC 61937)
- styles, positions and effects of ASS subtitles, of which only the bare words are shown
- software video decoders

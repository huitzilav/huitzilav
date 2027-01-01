# Fuzzing

Coverage-guided fuzz targets for everything that parses untrusted input, run with
[cargo-fuzz](https://github.com/rust-fuzz/cargo-fuzz) (libFuzzer). This crate is outside the
workspace: normal builds never see it.

| Target | What it runs |
|---|---|
| `capi` | C exports, automatic detection, short reads, interrupt, seek, resume and sound decoding |
| `client_saved` | Read saved HTTP/3 servers and check that writing and reading again gives the same list |
| `file_source` | Open at the beginning or half a second in, read, skip and release MKV and MP4 through the packet table |
| `mp4` | `Mp4Demuxer`, progressive and fragmented, also with the sound of a fragment from elsewhere |
| `ts` | `TsDemuxer`, 188 and 192 byte packets |
| `mkv` | `MkvDemuxer`, Matroska and WebM |
| `hls_playlist` | the playlist parser, media and multivariant, with `EXT-X-DEFINE` |
| `hls_live` | Advance, skip, damage and end rolling TS and fMP4 lists during playback and seek, also with the sound in a list of its own |
| `hls_demux` | `HlsDemuxer` over in-memory segments |
| `http_parse` | the HTTP transport's header parsing and range validators |
| `http_alt_svc` | arbitrary Alt-Svc fields and the HTTP/3 port chosen from generated lists |
| `http3_answer` | what a server sends over HTTP/3: frames, resets, closing and arbitrary bytes on every stream, with the real session but without a socket. Answers that keep to the protocol have to arrive whole |
| `http_answer` | HTTP-D62 replies read whole and in pieces, including generated fixed and chunked bodies |
| `http_plan` | HTTP-D62 and HTTP-D64 range planning, delivered bytes and cell storage on up to eight simulated connections |
| `http_pieces` | HTTP/2 frames passed on in the parts in which they arrive |
| `subtitle_images` | PGS, DVD and DVB subtitles turned into images, at the times where they change |
| `subtitle_text` | SRT, WebVTT and ASS lines turned into scripts, and whether each script has only the commands it should have |
| `captions` | CEA-608 commands in video packets, picture order, redraws and script structure |
| `rawaudio` | `RawAudioDemuxer`: AC-3, E-AC-3, TrueHD, DTS, ADTS AAC, MPEG audio elementary streams |
| `flac` | `FlacDemuxer`: native FLAC |
| `ogg` | `OggDemuxer`: Ogg Opus, Vorbis and FLAC |
| `wav` | `WavDemuxer`: WAVE, RF64 and BWF with PCM, float, DTS and AC-3 carriers |
| `avi` | `AviDemuxer`: AVI with idx1 or OpenDML indexes, AVIX parts |
| `subtitles` | SRT, WebVTT and ASS files, their fonts and font names |
| `sup` | PGS subtitle files |
| `audio` | PCM and FLAC packets, settings changes, cuts and resets |
| `audio_alac` | ALAC settings, packets, settings changes, cuts and resets |
| `audio_convert` | Changes of speakers and rate between any formats, in any cuts, with resets and the app's own table. Every sample is finite, and as many come out as there should be |
| `audio_mp3` | MPEG audio packets for all three layers with resets |
| `audio_profile` | `dts_profile`, `truehd_profile`, `eac3_profile` on the input, and `audio_profile` with the codec chosen by the first byte |
| `audio_opus` | The Opus decoder of `huitzil-audio`, with the same steps as `audio_vorbis` |
| `audio_vorbis` | The Vorbis decoder of `huitzil-audio`: settings from the input or from a fixture, changed byte by byte, then packets, damaged packets and resets |

A demuxer target opens the input, reads packets, seeks up to four times and reads on, with the
default `Limits`. It fails on a panic (debug assertions and overflow checks are on), a run over
10 s, an allocation over 1 GiB, or a backward read on a forward-only source.

`http_answer` uses four split controls followed by the wire bytes. `http_plan` takes three bytes for
file size and buffer size, then up to 64 pairs of operation and argument. It delivers at most 1 MiB. After that
every answer comes, and each announced page has to arrive.

The first 8 bytes of a demuxer input choose the host's behaviour: forward-only, unknown or wrong
size, short reads, interrupted reads, seek targets. See `Control` in [src/lib.rs](src/lib.rs).
`hls_demux` inputs continue with the playlist and the segments, separated by `FF "SEG" FF`.

For `hls_live` the low bit of byte zero selects TS or fMP4, the next one a separate sound list. Command 7 goes to the other list. Up to 64 command bytes follow.
The low three bits choose advance, jump, stale, refresh, seek, interrupt, read or drain diagnostics.
List commands use bits 3–5 for a discontinuity, ENDLIST and damaged text, and bits 6–7 for the width.
Each update changes address tokens. The target checks window order, retained segment count and recovery after falling behind.

## Setup

The nightly toolchain, `cargo install cargo-fuzz --locked` (0.13.2 was used), and ffmpeg for some
of the seeds (the `audio_profile` seeds are the starts of the DTS, TrueHD and E-AC-3 streams in
`test-media/open/`; the `rawaudio` seeds are up to 64 KiB of the raw streams in those clips and
in the MPEG-TS fixtures). Keep corpora and build output out of the repository. `$FUZZ_DIR` below is any
directory on a disk with a few GB free; `$FUZZ_TARGET` is the build directory.

```sh
export FUZZ_DIR=... FUZZ_TARGET=...
fuzz/make-seeds.sh      # writes $FUZZ_DIR/<target>/{seeds,corpus,artifacts}
```

## Run

One target at a time:

```sh
t=mp4
cargo +nightly fuzz run $t --target-dir "$FUZZ_TARGET" \
    "$FUZZ_DIR/$t/corpus" "$FUZZ_DIR/$t/seeds" -- \
    -max_total_time=1200 -rss_limit_mb=2048 -malloc_limit_mb=1024 -timeout=10 \
    -report_slow_units=1 -print_final_stats=1 -artifact_prefix="$FUZZ_DIR/$t/artifacts/"
```

New inputs go to the first directory, so later runs continue from there. For `mkv`, pass
`-max_len=16384 -dict=fuzz/dicts/mkv.dict` to keep mutations small and guide EBML/codec discovery:

```sh
t=mkv
cargo +nightly fuzz run $t --target-dir "$FUZZ_TARGET" \
    "$FUZZ_DIR/$t/corpus" "$FUZZ_DIR/$t/seeds" -- \
    -max_len=16384 -dict=fuzz/dicts/mkv.dict \
    -max_total_time=1200 -rss_limit_mb=2048 -malloc_limit_mb=1024 -timeout=10 \
    -report_slow_units=1 -print_final_stats=1 -artifact_prefix="$FUZZ_DIR/$t/artifacts/"
```

Run occasionally without `-max_len` so large inputs are still tried. Control bit 7 (repeat mode,
which repeats the payload 16 times) now wraps reads across copies so long-file seek paths are
exercised. `slow-unit-*` files only say that an input took over a second under AddressSanitizer,
where allocating a 32 MiB packet already takes a good part of that.

## Checking a run

```sh
fuzz/status.sh "$FUZZ_DIR"                        # health of every target with a logs/<target>.log
cargo +nightly build --release --bin $t           # in fuzz/: no instrumentation, normal speed
fuzz/slowest.sh <build dir>/release/$t "$FUZZ_DIR/$t/corpus"
```

`status.sh` warns when a fuzzer keeps stopping before it has loaded its corpus: it looks alive but tests nothing new.
`slowest.sh` times each input once. libFuzzer itself only reports inputs over `-report_slow_units` (10 s by default),
so this is how moderately slow code shows up.

## After a finding

```sh
cargo +nightly fuzz run  $t --target-dir "$FUZZ_TARGET" "$FUZZ_DIR/$t/artifacts/crash-..."
cargo +nightly fuzz tmin $t --target-dir "$FUZZ_TARGET" "$FUZZ_DIR/$t/artifacts/crash-..."
```

Fix the cause, then add the input (a few KB, without the control header) under
`tests/fixtures/fuzz/<target>/` of the crate that had the bug, and a test in its
`tests/fuzz_regressions.rs` that fails without the fix.

For a slow input, test the work done, not the time: count parser calls, reads or bytes and compare them with the input's
size (`slow_fuzz_inputs_stay_cheap` in `rawaudio/tests.rs`).

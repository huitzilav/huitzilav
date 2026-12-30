# Provenance

What HuitzilAV is built from: the libraries it uses, the texts it follows, and what was left out on purpose. The rules behind this are in [clean-room.md](clean-room.md).

## Dependencies

No library here is only available under the GPL, LGPL or AGPL. `r-efi`, which `Cargo.lock` lists for UEFI systems, offers the LGPL as one of three choices, and MIT is another. `cargo deny check` enforces that, with the list of allowed licences in [deny.toml](../deny.toml). Exact versions are in `Cargo.lock`. As of
December 2026:

| Library | Licence | For | Built with |
|---|---|---|---|
| encoding_rs | (Apache-2.0 or MIT) and BSD-3-Clause | Older text encodings in subtitles | `srt`, `ass`, and `huitzil-subtitles` |
| memchr | Unlicense or MIT | Fast search in MPEG-TS | `mpegts` |
| ruaac | MIT | Decoding AAC | `aac` (adapter crate) |
| fdk-aac-rs and its parts `fdk-aac-rs-…` | FDK-AAC, see [below](#the-licence-of-fdk-aac-rs) | Decoding more kinds of AAC | `fdk-aac` (adapter crate) |
| opus-pure | BSD-3-Clause | Decoding Opus | `opus` (adapter crate) |
| rubato, rustfft, realfft and their helpers | MIT or Apache-2.0, realfft and windowfunctions: MIT only. Helpers for building also Unicode-3.0 | Changing the rate of sound | `convert` (C library, on by default) |
| truehd, oamd | Apache-2.0. `truehd` has a NOTICE file, which an app with this adapter has to pass on | Decoding TrueHD and MLP | `truehd` (adapter crate) |
| anyhow, bitstream-io, no_std_io2, thiserror | MIT or Apache-2.0 | Helpers of truehd | `truehd` (adapter crate) |
| miniz_oxide, adler2 | MIT, Zlib or Apache-2.0. adler2 also 0BSD | Compressed Matroska tracks | `matroska` |
| ureq, ureq-proto, http, httparse, base64, bytes, itoa, log, once_cell, percent-encoding, utf8-zero | MIT or Apache-2.0. bytes: MIT | HTTP/1.1 | always (network crate) |
| rustls, rustls-pki-types, zeroize | Apache-2.0 or MIT. rustls also ISC | TLS | `tls` |
| rustls-webpki, untrusted | ISC | Checking certificates | `tls` |
| ring | Apache-2.0 and ISC | Cryptography | `tls` |
| subtle | BSD-3-Clause | Cryptography | `tls` |
| webpki-roots | CDLA-Permissive-2.0 | Mozilla's list of root certificates | `tls` |
| h2, tokio, tokio-util, slab, tracing | MIT | HTTP/2 | `http2` |
| atomic-waker, equivalent, fnv, futures, hashbrown, indexmap, pin-project-lite | MIT or Apache-2.0 | HTTP/2 | `http2` |
| h3 | MIT | HTTP/3 | `http3` |
| quinn-proto, quinn-udp | MIT or Apache-2.0 | QUIC | `http3` |
| socket2 and smaller helpers of these libraries | MIT or Apache-2.0, some also Zlib. One build helper also Unicode-3.0 | | `http3` |

For tests and tools only: `rcgen` and its helpers (MIT or Apache-2.0) for test certificates, and `libfuzzer-sys` (MIT or Apache-2.0, and NCSA) for the fuzz targets. The
[comparison on Android](../compare/android/README.md) uses Media3 and OkHttp (Apache-2.0), and the [comparison on a PC](../compare/ffmpeg/README.md) FFmpeg (LGPL-2.1 or later) as finished libraries.
The [Linux player](../player/README.md) for tests uses SDL (Zlib, through `sdl3`, MIT), `cros-codecs` ([a copy with one fix](https://github.com/huitzilav/cros-codecs)) and `cros-libva` (BSD-3-Clause) with the system's VA-API driver, `glow` (MIT, Apache-2.0 or Zlib) and [a fork of `ass-rs`](https://github.com/Zorro92/ass-rs) (MIT or Apache-2.0) for the letters of subtitles, with its libraries (MIT, Apache-2.0, BSD, Zlib or Unicode-3.0). Its HDR conversion follows Report ITU-R BT.2390 and Recommendation ITU-R BT.2100.
None of them is part of the engine.

### The licence of fdk-aac-rs

This library is a translation of Fraunhofer's decoder for Android and has the same licence, which is not one of the usual open ones. So the feature `fdk-aac` is off by default, and only a build with it has these duties. If you ship a program with
it, you have to include the full text of the licence, offer the source code of the library free of charge, not charge licence fees for the library, and not advertise with the name of Fraunhofer. The licence grants no patents and
allows the use only for purposes that the necessary patent licences cover. Read [the text](https://crates.io/crates/fdk-aac-rs) itself before you decide. This is only a summary.

## Ported code

The [rules](clean-room.md#ported-decoders) name the decoders that may be translated from other projects.

| Files | From | Version | Authors | Licence |
|---|---|---|---|---|
| `crates/huitzil-audio/src/alac/{mod,settings,entropy,prediction,mix}.rs` | `github.com/macosforge/alac` (`codec/ALACDecoder.cpp`, `ALACAudioTypes.h`, `ag_dec.c`, `dp_dec.c`, `matrix_dec.c`) | `c38887c` | Apple Inc. | Apache-2.0 ([LICENSES/Apache-2.0.txt](../LICENSES/Apache-2.0.txt)) |
| `crates/huitzil-audio/src/mpa/`, plus the crc, intensity, both and mixed streams under `tests/fixtures/mpa/` | [minimp3.h](https://github.com/lieff/minimp3/blob/43ca0d8/minimp3.h) | 43ca0d8 | minimp3 contributors | [CC0-1.0](../LICENSES/CC0-1.0.txt) |
| `crates/huitzil-audio/src/opus/` except `settings.rs`, `celt/lanes.rs` and the tests. The files name the sources of each part | [libopus](https://opus-codec.org/downloads/) (`src`, `celt`, `silk`) | 1.6.1 | Xiph.Org, Skype Limited, Octasic, Jean-Marc Valin, Timothy B. Terriberry, CSIRO, Gregory Maxwell, Mark Borgerding, Erik de Castro Lopo, Mozilla, Amazon, Koen Vos, Arm Limited | BSD-3-Clause ([LICENSES/BSD-3-Clause-Opus.txt](../LICENSES/BSD-3-Clause-Opus.txt)) |

## Specifications

The code and the [rule tables](rules/) cite them by section. Their text isn't copied.

| For | Texts |
|---|---|
| Matroska, WebM | RFC 8794 (EBML), RFC 9559, the IETF drafts on codecs and tags |
| MPEG-TS | ITU-T H.222.0 (the free edition of August 2023), ETSI EN 300 468, EN 300 743, TS 101 154 |
| MP4 | Apple's QuickTime File Format and its page on version 2 of the sound description, Microsoft's MS-SSTR, the W3C byte stream formats for Media Source Extensions, the MP4RA registry, the box syntax in MPEG's file format conformance repository (BSD-3-Clause-Clear) |
| HLS | RFC 8216 and its successor draft |
| AVI, WAV, Ogg, FLAC | Microsoft's RIFF pages, OpenDML, EBU documents on RF64 and BWF, RFC 2361, RFC 3533, RFC 9639, Vorbis I |
| Video headers | ITU-T H.262, H.264, H.265 and H.273, SMPTE ST 2084, 2086 and 2094-40, ITU-T T.35 |
| Audio headers | ETSI TS 102 366 and ATSC A/52 (AC-3), TS 103 420 (Atmos in E-AC-3), TS 102 114 and TS 103 491 (DTS), Dolby's TrueHD bitstream description, RFC 6716 and 7845 (Opus), for the settings of AAC the [media notes of ntrrgc](https://github.com/ntrrgc/media-notes/wiki/AAC-and-MPEG-4-Audio-introduction) |
| Sound decoders | RFC 9639 (FLAC), Vorbis I in the edition of 4 July 2020, RFC 6716 and 7845 (Opus) |
| Changing speakers | ITU-R BS.775-4, ETSI TS 103 190-1 (6.2.17), ATSC A/52 (7.8) |
| Closed captions | 47 CFR §15.119 (2007), W3C community draft on 608/708 to WebVTT, ATSC A/53 Part 4 (2009), A/72 Part 1 (2023), ETSI TS 101 154 V2.10.1 Annex B. For CEA-708 (`cea708.rs`) 47 CFR §15.122 (2011), the same W3C draft and the Wikipedia article on CTA-708 in its [version of 2 March 2025](https://en.wikipedia.org/w/index.php?title=CTA-708&oldid=1278485244), which still has the tables. Generated SCC and video samples read by the FFmpeg executable checked extended characters, colours and timing. See the [rules](rules/closed-captions.md). |
| Subtitles | W3C WebVTT, the Matroska pages on subtitles, ETSI EN 300 743 (DVB), for PGS and DVD see [below](#image-subtitles). SRT has no specification |
| Old code pages of text subtitles | The tables of `encoding_rs`, compared with those of Python's `codecs`: all 256 values of the ten pages agree, except that 0xCA in windows-1255 is U+05BA instead of nothing. Which language uses which page is common knowledge, and how a page is chosen is our own ([TXT-D17](rules/subtitle-text.md)). |
| Network | RFC 9110 to 9114 and the RFCs on TLS, TCP, QUIC and congestion control that the rules name |

Where no free text exists, the source is the output of a program (mostly `ffprobe`) for a test file, or a decision of this project. The rule tables say which.

## Not used

**ISO and IEC standards.** Their terms forbid using the texts with AI tools, even those that cost nothing. So nobody opened them for this project, and that has consequences: for the parts of MP4, AAC and
MPEG audio that only ISO describes, the engine relies on the free texts above and on comparisons with other programs. Please don't quote ISO texts in issues.

**Texts under ordinary copyright,** such as those of ITU, ETSI, Dolby or Apple, were read as any implementer reads them. None is redistributed here.

## Test media

The clips in `test-media/open` and in the tests were generated for this project with FFmpeg's programs from test pictures and tones. Their licence is that of the project. One font is embedded in
some of them, see the [manifest](../test-media/open/MANIFEST.md). No clip comes from a real film.

## Patents

Some formats the engine reads are covered by patents of others, for example HEVC, AC-3 and E-AC-3, TrueHD, Dolby Vision and DTS. The engine reads the containers and the headers of these streams
and never decodes them. Whether your product needs a licence, for its decoder for example, is for you to find out. The licence of this project gives no rights to such patents.

## SUP files

PGS subtitles (`.sup`) have no free specification. This is every fact the demuxer uses, and where it comes from. The demuxer splits display sets. What is in them is the next section's subject.

| Fact | Origin |
|---|---|
| Each segment starts with `PG`, a 32-bit time, a second 32-bit time, a type byte and a 16-bit size, all big-endian (13 bytes), then the data | Public format description [1]; confirmed with a `.sup` written by hand and read by the `ffprobe` binary (positions, sizes) |
| Times count at 90 kHz. The second one (decode time) is usually zero, so it is ignored | [1]; `ffprobe` on the same file |
| Types: `0x14` palette, `0x15` object, `0x16` composition, `0x17` window, `0x80` end | [1] |
| A display set starts with a composition segment and ends with an end segment of size zero | [1]; patent application US 2009/0185789 A1 [2] |
| Composition segment: width (2), height (2), one byte, number (2), state (1), then fields that are not needed here | [1] |
| State `0x80` epoch start, `0x40` acquisition point, `0x00` normal | Values from [1]; meaning from [2] |
| A normal set only holds changes and cannot be shown alone. The other two can | [2] |
| In Matroska one block holds a display set without the 10 bytes of `PG` and times, but with type and size | The `ffmpeg` binary copying the hand-written file to MKV (72 = 22 + 13 + 10 + 24 + 3 bytes) |
| A set stays on screen until the next one | Matroska subtitle page [3] |

[1] blog.thescorpius.com, "Presentation Graphic Stream (SUP files) BluRay Subtitle Format" (2017).
[2] patents.google.com/patent/US20090185789A1 (read in part; gives no numeric values).
[3] matroska.org/technical/subtitles.html, "HDMV presentation graphics subtitles".

No decoder, player or subtitle tool source was read.

## Image subtitles

The decoders in `huitzil-subtitles` were written from these public descriptions. Neither Blu-ray nor DVD subtitles have a free specification.

- [1] blog.thescorpius.com, "Presentation Graphic Stream (SUP files) BluRay Subtitle Format" (2017): all segments of PGS with their fields, the run-length code and
  a complete example. It is wrong about one flag, see PGS-D03 in the [rules](rules/subtitle-images.md#pgs).
- [2] patents.google.com/patent/US20090185789A1: what epochs, normal sets, cropping, scrolling and wiping mean.
- [3] matroska.org/technical/subtitles.html: how PGS and DVD subtitles are stored.
- [4] dvd.sourceforge.net/dvdinfo/spu.html: header, control sequences, commands and run-length code of DVD subtitles.
- [5] sam.zoy.org/writings/dvd/subtitles: the same with a decoded example.

VobSub pairs (`vobsub.rs`), checked against these texts on 30 December 2026:

| Fact | Origin |
|---|---|
| The lines `size`, `palette`, `langidx`, `id`, `delay` and `timestamp` with `filepos` of the `.idx` file | The example in [3] |
| Start codes, the pack header with its stuffing, the end code, private stream 1 and the length of the packet header | ITU-T H.222.0, §2.4.3.6, §2.5.3 |
| The first byte of the data is the number of the stream, 0x20 to 0x3F for subtitles. A pack has 2048 bytes | dvd.sourceforge.net/dvdinfo, pages on packet headers and on MPEG in DVDs |
| The older pack and packet headers of MPEG-1 | No free text was at hand for them, and no test covers them |

What they leave open was found by giving small files, written by hand, to the finished `ffmpeg` program and looking at the picture. No decoder, player or
subtitle tool source was read.

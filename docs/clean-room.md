# Clean-room rules

FFmpeg, VLC and most other players are under licences such as the LGPL and GPL. Code that is copied or translated from them would bring that licence along. HuitzilAV is
meant to stay free of that, so nobody who writes for it reads the source code of a media library, apart from the two exceptions below. The rules apply to people and to AI agents alike.

## Never read

- the source code of FFmpeg and its forks, VLC, Media3, mkvtoolnix, or any other media player, demuxer, decoder or subtitle library, with
  two exceptions: Silo, and the decoders under [Ported decoders](#ported-decoders)
- the source code of Jellyfin and Plex
- texts whose terms forbid it, such as the [ISO and IEC standards](provenance.md#not-used)

## Allowed

- public specifications, cited by section and never copied ([list](provenance.md#specifications))
- user documentation, release notes and bug discussions of other programs
- **running** other programs and comparing what comes out. The tests compare with `ffprobe`, for example, and the [benchmarks](benchmarks.md) run FFmpeg and Media3 as
  finished libraries
- the source code of the libraries the engine uses ([dependencies](provenance.md#dependencies))
- **the first exception:** the source code of the Silo server and its apps, which are under the AGPL. Silo is the server the engine was first made for. The code was read to learn how the server behaves and what it expects from an app. Nothing was copied. A comparison of all
  files in December 2026, looking for the same 12 words in a row, found only standard value tables, playlist tags, subtitle headers, import lines and licence texts

## Ported decoders

Since 27 December 2026 there is a second exception, for sound decoders that HuitzilAV is going to bring. Some formats have no complete free description, and for others the reference program itself is the standard. Such a decoder
may be translated to Rust from code whose licence allows it: BSD, Apache-2.0 or CC0. Code under the GPL or LGPL stays off limits, whatever the format.

| Format | How it is written |
|---|---|
| PCM, FLAC, Vorbis | From the specification alone. Their authors read no decoder for the format, although the reference programs are under a BSD licence |
| ALAC | To be ported from Apple's reference code (Apache-2.0) |
| MP2, MP3 | To be ported from minimp3 (CC0) |
| Opus | To be ported from the reference code, which is the binding part of RFC 6716 (BSD-3-Clause) |

- Only the sources in this table may be opened, and only by those who write or review that port.
- Every ported file says so at the top, with the project, the version, its authors and their licence. The full licence texts are in the repository as soon as the first port is.
- [Provenance](provenance.md#ported-code) lists what has been ported.

## Two parts with a history

The first demuxers for Matroska and MPEG-TS were written for Bale, a client app for the Silo media server on Xbox. Their author had looked into FFmpeg's libavformat 9.1 to learn how it treats some
cases: how long packets last, where a seek lands, how a time is found in a file without an index, and where MPEG-TS data is cut into pictures. No code was copied. Even so, those two demuxers were
not taken over. Both were written again for HuitzilAV in December 2026, with two separate roles:

1. **The behaviour writer** read Bale's code and tests, but no source of FFmpeg or VLC. The result is a description of what goes in and what comes out, without code, structure or
   names from the inside: [matroska.md](behaviour/matroska.md) (MKV-B01 to B38) and [mpeg-ts.md](behaviour/mpeg-ts.md) (TS-B01 to B36). Every rule names a public
   specification, or a test file together with what the programs `ffprobe` and `mkvmerge` say about it.
2. **A check in between** by someone who hadn't read Bale's demuxers either. Details that neither a specification nor a test file shows were taken out again and left open.
3. **The implementer** never saw Bale's code or the work of the first role. It wrote the demuxers from the specifications, the description and the test files. Where they left
   something open, it made its own choice. Those choices are in the rule tables, [matroska.md](rules/matroska.md) and [mpegts.md](rules/mpegts.md).
4. **The final check** ran the tests and compared the packets with those of `ffprobe`.

AI agents took all these roles, the first and the third in separate sessions that couldn't see each other. Later work on both demuxers followed the rules above.

## What the rules can't cover

They cover what the authors read while they worked on this project. What an AI model saw in its training is not known. If you find a passage that looks as if it came from another project, please
[open an issue](../CONTRIBUTING.md).

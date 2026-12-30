# Known issues

What doesn't work, is slower than it should be, or was never tested. The design pages have more detail on single topics. Reports about anything that isn't listed here are
[very welcome](../CONTRIBUTING.md).

There are two network readers: the default one (`HttpSource`) and the fast one (`SharedReader` with `own_connections`). See the [host guide](host-guide.md#the-shortest-way).

## Packet source for files

- The first Matroska timestamps come from up to 1 MiB of clusters. Later tracks can have an unknown start. A forward-only source can only supply buffered timestamps at open and cannot seek.
- Video needs its dimensions and, for H.264 and HEVC in MKV and MP4, the decoder configuration. In AVI, H.264 and HEVC are refused. The packet interface refuses multiple video tracks and encrypted video. It leaves out sound it can't describe and refuses films with no other sound. That includes AAC at up to 24 kHz whose settings don't say whether the sound has twice that rate (HE-AAC). Attachments and cover art outside the track list are omitted.
- A forward-only Matroska reader stages BlockGroups, encoded blocks and laces so an interruption can resume without reading backwards. Ordinary SimpleBlocks go directly into the packet allocation.
- A forward-only MP4 can still load bytes of tracks the caller ignores because the demuxer may need to reorder samples.

## Audio decoding

- Rust has built-in PCM, FLAC, ALAC, MP1, MP2, MP3, Vorbis and Opus decoders. Other codecs need a host decoder. The C interface offers both. Host decoders have to return the samples of a packet right away, which many platform decoders don't.
- MPEG audio uses the layer in each packet. The decoder ignores the optional checksum. After a seek it returns silence for Layer III frames that need earlier bytes. How many frames that is depends on the bit rate and on how many bytes they borrow. If bytes go missing during playback, the previous sound fades out.
- MPEG-2 intensity stereo follows minimp3. FFmpeg produces different samples on some streams.
- MP2 in MP4 can be labelled MP3.
- The MP4 reader reports how much sound to cut before the start of a film, but not yet the padding at its end. For HE-AAC whose settings only mention the lower rate, it counts at that rate and cuts half as much as it should.
- Opus is refused if the channels aren't meant for speakers in their usual places (mapping families other than 0 and 1). The redundant copies that some packets carry for lost ones aren't used.
- There are two AAC adapters, both off by default. `Ruaac` (feature `aac`) plays AAC-LC and HE-AAC (versions 1 and 2) and is the faster one. `FdkAac` (feature `fdk-aac`) also plays AAC in LATM, the low-delay kinds and xHE-AAC, but computes with 16 bits, and its library has [a licence of its own](provenance.md#the-licence-of-fdk-aac-rs). Its loudness and dynamics metadata aren't used. AAC in LATM can't be decoded before the first packet that brings the settings. According to the README of `ruaac`, some US patents on HE-AAC may run until late 2027, and those on xHE-AAC are newer.
- `TrueHd` (feature `truehd`, off by default) plays the 7.1 or smaller presentation of Dolby Atmos, never the objects. If a whole packet is missing, repeated or out of order and nobody resets the decoder, the sound is wrong until the next major sync, which comes after at most 128 packets (0.11 s), because packets have no number to notice it by. MLP with more than two channels at 176.4 or 192 kHz, as FFmpeg can write it but no disc has it, opens, but then every packet is refused as damaged.
- Blu-ray PCM packing and non-interleaved QuickTime sound are unsupported. Built-in decoders use the usual speaker masks of their format, ignoring custom channel assignments.
- The native FLAC reader requires the file signature and STREAMINFO first. The decoder itself can take a complete frame without settings.
- The probe writes a single WAV format. A change of rate or layout or a file too large for RIFF stops export and leaves the part already decoded.

## Missing

- **Encrypted streams.** The Rust HLS reader decrypts AES-128 with whole segments and refuses every other kind, such as SAMPLE-AES. The C interface still refuses all encrypted lists with "unsupported". Matroska leaves out encrypted tracks. In MP4 there is no check yet: an encrypted track appears with an unknown codec.
- **HLS:** one quality and one selected audio rendition. No packed audio or switching between renditions.
- **DASH:** only a parser for the list of a film in one file per track. Nothing plays it yet.
- **HDR10+ in HEVC streams** isn't attached to the packets. A Rust host can read it, HDR Vivid and the Dolby Vision data from each packet with `extract_dynamic_hdr`. For AV1 only what the container carries is passed on.
- **A second sound track in Blu-ray streams for mixing (DTS Express)** isn't read. The main sound is.
- **DTS:X is reported as DTS-HD MA.** No public document says how to tell them apart. It plays as DTS-HD MA.

## Not tested

- iOS and tvOS. A real app on macOS, or on Windows other than on the Xbox. Only the [tests](../README.md#tests) run there.
- A real app on Android. Only the [comparison](benchmarks.md#android-media3) ran there.
- The fast reader with Plex or Jellyfin. Only the default reader was tried with them. Of the web servers in front of them, [seven were tested](servers.md#seven-servers-tested).
- HTTP/3 on lines at home whose router slows down or drops long UDP streams.
- A login that expires in the middle of a film was only tested with a test server.
- Cloud storage, where the first access to a part of a file can take seconds, was only simulated.

## Network

- **The fast reader needs more processor time than FFmpeg's network code:** 0.53 against 0.26 s for opening an MKV and watching a minute of it, 0.95 against 0.40 s over HTTPS
  ([benchmarks](benchmarks.md#ffmpeg)). Part of it is the film that it loads ahead. This has been cut twice on Linux ([HTTP-D65 and HTTP-D90](line-speed.md#results)). On the Xbox the second change
  saved nothing, but playing a film needs only about 0.02 cores there. At full speed over HTTP/1.1 it needs two
  to three times as much as FFmpeg. On a phone, a film with 1080p and 7.4 Mbit/s over HTTPS takes 3 % of one of its small cores (Cortex-A55, 1.8 GHz) once the buffer is full, FFmpeg 1 %.
- **A skip in the first second or two of a long MP4** took 0.4 to 0.9 s on a line with 130 ms round trip and 100 Mbit/s (two-hour film, 12 runs), because the index is still loading. Four seconds after the
  start it was 0.14 s over HTTP/2 (one of eight runs 0.34 s) and 0.2 to 0.6 s over HTTP/1.1.
- **A long wait now and then.** While a film loads at full speed, a request can get lost on the line and is only repeated after some time. On a real line 130 ms away a few skips in a hundred took
  1 to 2.5 s because of it. Asking again on a second connection helped in one test and not in the next, so it isn't built in.
- **Opening a long MP4** reads the index in steps, each of which waits for the one before. With many tracks, that takes several round trips.
- **Matroska files with many large fonts** open slowly on distant lines: one round trip for each font.
- **Films without an index** take about 11 round trips to resume.
- **Skips over HTTP/2 with lost packets behind a CDN** get their first byte later than over one plain connection (0.44 instead of 0.23 s), but the following data sooner.
- **Servers that limit the speed of each request:** the reader finds that out by trying more connections, but has forgotten it by the next film.
- **Idle threads** of the default reader stay alive after a burst and wake up every 50 ms until the file is closed.

## HTTP/3

Off by default. [http3.md](http3.md#open) has its own list. The most important points:

- The first film on a server runs over HTTP/2, and so do those that start less than 45 s after it, because they take over its connections. Their skips are slower than over HTTP/3. After a longer break
  HTTP/3 is used, also for films that follow one another. An app that stores what `HttpClient::http3_servers` returns and hands it back at the next start has this only once per server, for as long as the
  server's offer lasts (30 days at most).
- One film on the Xbox went back to HTTP/2 after 102 KB for an unknown reason. It didn't happen again in 26 films.
- With lost packets it needs two to five times the processor time of HTTP/2.
- `h3`, the library for the protocol, calls itself experimental. Five faults in it are worked around (HTTP-D88).

## Formats

- **MKV:** when a film without an index is skipped, audio that is stored before the picture it belongs to can be missing for some milliseconds.
- **HLS:** times after the join of two encodings can differ by some milliseconds, depending on whether the part before was played or skipped. Picture and sound move together.
- **HLS with fMP4:** `start_us` of a stream opened in the middle can be off by a few pictures. The times of the packets are right.
- **Damaged MPEG-TS:** a false size in an Opus stream can make the reader hold up to 8 MB for a frame that never comes, and one call can read through up to 200 MB
  before it finds the next packet. An abort ends it.

## Drawing subtitles

- **Closed captions** are drawn from CEA-608 and CEA-708 inside H.264, HEVC and MPEG-2 video, and CEA-608 from MP4 tracks too.
  Of CEA-708, the colours, borders and effects of windows are missing. Captions on DVDs, in AV1 and in VC-1, and the older form SCTE 20 are missing. After a skip, a caption that began before the new place is missing until the next one. Roll-up captions jump by a row instead of sliding.
- **After a skip,** a subtitle that began before the place where reading resumes appears only in MKV files whose index lists the subtitles, as mkvmerge and FFmpeg write it. In
  other files it is missing until the next one. On a distant server the first skip may read only a part of a long index, which can miss a text that has been there for minutes.
- **SRT and WebVTT:** when two lines overlap in time and the first one ends, the second moves into its place.
- **WebVTT:** of the styles in the file's header, those for classes count. Regions and vertical writing are ignored. The words that belong above others (ruby) follow in brackets.
- **ASS:** only the words are shown, at the bottom of the picture.
- **`ass-rs`** needs up to a quarter of a second to find the fonts of the system, and once more when a line needs letters of another script. Boxes behind the text have small gaps
  between the words. On a system without fontconfig's settings (`/etc/fonts`) it finds no font for `sans-serif`, draws nothing and reports no error.

## Tests

Some network tests have time limits and can fail on a very busy computer. They pass alone.

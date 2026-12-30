# Benchmarks

What HuitzilAV does quicker than other readers, what it does slower, and how it was measured. Three comparisons are here:
[FFmpeg on a PC](#ffmpeg), [FFmpeg on a small processor](#files-on-a-small-processor) (also [for sound](#decoding-sound-on-a-small-processor)) and [Android's players](#android-media3) on a phone. Results for single parts of the network code are in
[line-speed.md](line-speed.md), [http2.md](http2.md), [http3.md](http3.md), [long-mp4.md](long-mp4.md) and [own-connections.md](own-connections.md).

Keep in mind:

- **Only reading is measured.** The time ends when the data of the first picture has arrived. Decoding comes on top in every player.
- **Whole players were not compared.** A player adds its own loading ahead and its own waits.
- **All numbers come from this project.** Nobody else has repeated them yet. The programs are in the repository, so you can.

## FFmpeg

Measured on 2026-12-24 on a laptop with Linux, processor time while streaming on 2026-12-25. The program is in [compare/ffmpeg](../compare/ffmpeg/README.md).

![HuitzilAV and FFmpeg 9.1, streaming the same film](../assets/ffmpeg-comparison.png)

- **One test program holds both.** Each side uses its own network code: the shared reader with its own connections and HTTP/2 switched on
  (`own_connections` and `http2`, both off by default), and FFmpeg 9.1 as released.
- FFmpeg ran as it comes and with `multiple_requests=1`. The better of the two counts. They differ by 7 % at most. For HTTPS it is the 9.0.2 that comes with Fedora.
- **Film:** two hours, 1080p, 7.4 Mbit/s, four audio tracks. "Index" is the table in an MP4 that says where everything is. It can be at the front or at the end of the file.
- **Server:** nginx with its default settings, over the kernel's own TCP on a line with a set delay and speed.
- Every run is a program of its own. Before each skip, four seconds of the film are read at playing speed.
- On the first line 8 starts, 8 resumes and 48 skips for each number, on the others 3 or 4 starts and resumes and 8 to 24 skips. Medians.
- Both sides landed on the same picture every time.

Until the first picture, in ms, HuitzilAV / FFmpeg:

| Round trip and speed | Film | Start | Resume | Skip |
|---|---|---|---|---|
| 50 ms, 100 Mbit/s | MKV | **209** / 295 | **362** / 757 | **57** / 203 |
| | MP4, index at the front | **487** / 2,394 | **527** / 2,780 | **64** / 209 |
| | MP4, index at the end | **479** / 2,565 | **570** / 2,926 | **81** / 209 |
| | MP4, one audio track | **356** / 1,525 | **472** / 1,838 | **98** / 205 |
| The same with HTTPS | MKV | **265** / 406 | **373** / 1,289 | **58** / 312 |
| | MP4, index at the front | **598** / 2,054 | **596** / 2,399 | **62** / 344 |
| 20 ms, 50 Mbit/s | MKV | **94** / 147 | **228** / 446 | **49** / 84 |
| | MP4, index at the front | **338** / 3,445 | **366** / 3,806 | **76** / 93 |
| 130 ms, 100 Mbit/s | MKV | **529** / 692 | **812** / 2,011 | **137** / 523 |
| | MP4, index at the front | **1,210** / 3,100 | **1,215** / 3,848 | **273** / 527 |

Memory and processor time on the first line:

| HuitzilAV / FFmpeg | MKV | MP4, index at the front |
|---|---|---|
| Highest memory use, without the program itself | 36.9 / **14.4 MiB** | **64.7** / 83.0 MiB |
| Processor time for opening and one minute of watching | 0.53 / **0.26 s** | **0.64** / 0.82 s |
| The same over HTTPS | 0.95 / **0.40 s** | 1.17 / **0.99 s** |
| Processor time for 460 MB at full speed over the network | 9.8 / **5.4 s** | 16.7 / **5.8 s** |
| Processor time for the same 460 MB from memory, no network | **68** / 111 ms | **73** / 110 ms |

What to make of it:

- **FFmpeg mostly needs less processor time while streaming.** The last row shows that the file formats aren't the reason. HuitzilAV's network reader is: it loads about 32 MB ahead, which FFmpeg
  doesn't, and asks for the film in many parts. This is a [known issue](known-issues.md). With MP4 and plain HTTP it's the other way round, because FFmpeg reads the whole index first.
- **Compare processor time only within a row.** One program ran at a time, three times each, and the processor runs slower when it has little to do.
  FFmpeg ran only as it comes there, because its other setting took the same in a round with both. HuitzilAV's numbers were 0.94, 1.71, 1.14 and
  2.13 s until a [change on 2026-12-25](line-speed.md#results).
- **FFmpeg needs less memory with MKV,** because it doesn't read ahead. With MP4 it holds the whole index.
- **Outliers:** on the 130 ms line one of 18 skips in the MP4 took 1.9 s with HuitzilAV, the first one after a start. The others took 0.15 to 0.95 s.
- **Not compared:** FFmpeg with a player's loading ahead, other servers, and lines that lose packets.

## Files on a small processor

Measured on 2026-12-29 on one small core of a Pixel 7 Pro (Cortex-A55, 1.8 GHz), a kind that many TV boxes have. The same program, built for Android without its network part in use. The files were in memory, and the
memory allocator was set as in an Android app. Medians of 2 to 5 runs. The first row was measured again after some of the reading got faster,
except for fragmented MP4.

Processor time to read all packets, HuitzilAV / FFmpeg 9.1:

| Film | Size | MKV | MP4 | Fragmented MP4 | MPEG-TS |
|---|---|---|---|---|---|
| 10 minutes, 1080p, four audio tracks | 552 MB | **0.75** / 1.41 s | **0.73** / 1.37 s | **0.69** / 1.95 s | **1.79** / 2.27 s |
| 1 minute, 4K, 62 Mbit/s | 462 MB | **0.48** / 1.62 s | **0.46** / 0.89 s | | |

The first picture of a two-hour film (6.6 GB) took **0.9** / 42 ms in an MKV and **2.3** / 685 ms in an MP4 with the index at the front. Skips took at most 7 ms with both, and landed on the same pictures.

- Most of what is left is the system copying the file. Reading it without looking inside takes 0.5 s for the 552 MB.
- While a film plays, that is 0.1 to 0.3 % of one small core for 1080p, and 0.8 % for 4K.

## Decoding sound on a small processor

Measured on 2026-12-29 on the same small core. One minute of music in each format, all packets in memory, one thread. Medians of 3 runs in turn. Processor time, HuitzilAV / FFmpeg 9.1 with its own decoders:

| Format | Stereo | 5.1 |
|---|---|---|
| ALAC, 24 bits | **0.39** / 0.70 s | **1.19** / 1.96 s |
| FLAC, 24 bits | 0.21 / **0.20** s | **0.64** / 0.72 s |
| MP2, 256 kbit/s | **0.11** / 0.23 s | |
| MP3, 192 kbit/s | **0.22** / 0.28 s | |
| Vorbis, 116 and 320 kbit/s | 0.24 / **0.19** s | 0.87 / **0.65** s |
| Opus, 130 and 366 kbit/s | 0.52 / **0.45** s | 1.56 / **1.24** s |

- The most expensive one, Opus 5.1, takes 2.6 % of one small core while a film plays.
- FFmpeg has parts written by hand for ARM. HuitzilAV leaves the vector instructions to the compiler.
- HuitzilAV always hands out interleaved floating-point samples, FFmpeg what each decoder makes. For PCM that is most of the work: 0.11 / 0.04 s for 5.1.

## Android: Media3

Measured on 2026-12-22 on a Pixel 7 Pro with Android 17: the engine through its C library, Media3 1.11.2 (`MediaExtractorCompat`), and Android's own `MediaExtractor`.
The app is in [compare/android](../compare/android/README.md).

- **Films:** two hours, 1080p H.264, four audio tracks, 6.6 GB, as MKV and as MP4 with the index at the front (1.3 million packets).
- Every reader hands its packets to the same loop. Medians, the readers in turn.
- The test server runs on the phone. It adds the delay to every request and every new connection, but doesn't start slowly as real connections do.
- Media3 uses `HttpEngine`, its fastest network client here. With OkHttp or its default client each skip takes about 100 ms more.
- **Two readers of the engine:** "default" is `HttpSource`. "Own connections" is the fast reader (`SharedReader` with `own_connections`) as it was on that day. It didn't yet listen to what the
  demuxer announces, which made it slow with long MP4 files. That has been changed ([long-mp4.md](long-mp4.md)), but not measured on the phone again.

| From the phone's storage | HuitzilAV | Media3 | Android |
|---|---|---|---|
| Open, MKV / MP4 | **0.6 / 1.3 ms** | 59 / 96 ms | 109 / 207 ms |
| Open, file not in memory, MKV / MP4 | **2.8 / 7.4 ms** | 89 / 123 ms | 135 / 233 ms |
| Skip, MKV / MP4 | 2.6 / **3.1 ms** | 2.6 / 4.9 ms | 219 / 62 ms |
| Skip, file not in memory, MKV / MP4 | **2.8** / 8.3 ms | 6.7 / **3.7 ms** | 242 / 65 ms |
| Processor time for 512 MiB, MKV / MP4 | **214 / 267 ms** | 867 / 362 ms | not measured |
| Extra memory after 64 MiB, MKV / MP4 | **1.5** / 6.4 MiB | 2.4 / 43.2 MiB | 1.6 / **2.0 MiB** |

| First open over the network | HuitzilAV, default | Own connections | Media3 | Android |
|---|---|---|---|---|
| MKV, 2 ms, 300 Mbit/s | **9 ms** | 10 ms | 60 ms | 119 ms |
| MKV, 25 ms, 100 Mbit/s | **56 ms** | 59 ms | 186 ms | 178 ms |
| MKV, 100 ms, 100 Mbit/s | **208 ms** | 213 ms | 611 ms | 366 ms |
| MP4, 2 ms, 300 Mbit/s | **37 ms** | 92 ms | 592 ms | 479 ms |
| MP4, 25 ms, 100 Mbit/s | **282 ms** | 805 ms | 1,520 ms | 1,471 ms |
| MP4, 100 ms, 100 Mbit/s | **948 ms** | 1,375 ms | 1,686 ms | 1,628 ms |

| Skip over the network, 16 each | HuitzilAV, default | Own connections | Media3 | Android |
|---|---|---|---|---|
| MKV, 2 ms, 300 Mbit/s | 13 ms | **8 ms** | 21 ms | 114 ms |
| MKV, 25 ms, 100 Mbit/s | **32 ms** | 41 ms | 68 ms | 118 ms |
| MKV, 100 ms, 100 Mbit/s | **111 ms** | 118 ms | 221 ms | 118 ms |
| MP4, 2 ms, 300 Mbit/s | **17 ms** | 42 ms | 23 ms | 216 ms |
| MP4, 25 ms, 100 Mbit/s | 86 ms | 135 ms | **73 ms** | 544 ms |
| MP4, 100 ms, 100 Mbit/s | 264 ms | 249 ms | **221 ms** | 845 ms |

- **Same data:** the first 20,000 packets are identical. Audio times differ by a constant 5 to 21 ms, because the encoder's lead-in is counted differently. After a
  skip all three land on the same picture.
- **Where Media3 is quicker:** skips in a long MP4 once the network has some delay. It loads the whole index at the start, which takes 43 MiB of memory, and then needs
  one request. HuitzilAV reads the index in parts, so a skip first fetches the parts for the new place.
- Android's own reader left out the AC-3 and E-AC-3 tracks of the MKV.
- **Not compared:** decoding, and Media3's player as a whole.

## HTTP/2 against HTTP/3

A comparison of HuitzilAV with itself, on an Xbox with a real server 136 ms away, is in [http3-windows.md](http3-windows.md#measured-on-the-console). Films start 0.3 s
sooner over HTTP/3. It needs about a third more processor time while playing, and about half more while loading at full speed.

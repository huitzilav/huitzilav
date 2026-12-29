# Skipping in long MP4 films (MP4-D43, HTTP-D68)

Status: built and measured ([results](#results-with-all-parts)).

**Goal:** a skip in a two-hour MP4 takes one round trip, like in an MKV and like Media3. Playback never waits for a piece of the index.

## Why it was slow

An MP4 lists every picture and every piece of sound in one index. For two hours with four audio tracks that is about 16 MB. Reading all of it before the first picture takes
more than a second at 100 Mbit/s, so the engine reads it in parts (MP4-D37): 16 KiB pages at opening and at a skip, larger steps during playback. Three things cost time in the original reader:

1. **The pages of a skip.** A far skip needs eight to ten of them, in different parts of the index. The demuxer announces them all at once, but the original `SharedReader` ignored them.
   It fetched one after another, each rounded up to 64 KiB pieces and followed by read-ahead that nobody wants.
2. **The film data comes after the pages.** Even with announcements that makes two round trips, or three when the estimate missed.
3. **Growing the index during playback waits.** Each of the 23 steps in the test film stops reading for a round trip.

Measured on 2026-12-22: a film of 2 h 20 min with five tracks and an 18.4 MB index at the end, 100 Mbit/s, three delays per request. Time to the first video packet in ms, medians of eight skips.

| | 100 ms | 25 ms | 2 ms |
|---|---|---|---|
| **Far skip**, `HttpSource` (takes announcements) | 302 | 77 | 30 |
| Far skip, own connections (did not yet) | 539 | 350 | 113 |
| Far skip, whole index in memory, `HttpSource` / own connections | **102** / 118 | **27** / 43 | **10** / 24 |
| Far skip, Media3 on the phone | 221 | 73 | 23 |
| **Near skip** (+30 s, -10 s), `HttpSource` / own connections | 103 / 119 | 28 / 40 | 10 / 21 |
| **Opening**, `HttpSource` / own connections | 925 / 1416 | 250 / 741 | 66 / 172 |

- With the index in memory a far skip is as fast as it can be. Near skips already are.
- Knowing the place of the first picture in advance, without the rest of the index, helped little (304, 60 and 31 ms).

## The design

**1. The reader takes announcements (HTTP-D68).** Both HTTP/1.1 and HTTP/2 use `SharedReader::hint`.

- `WillRead` asks for the missing bytes of an index page. The reader skips ranges already covered or about to arrive
  with the film. It sends all `Now` pages together. A read that is waiting goes before them, a landing after them:
  playback goes on there only once they are read. It sends one `Soon` request at a time and skips it if read-ahead will cover it.
- While a `Now` page is open, and for 10 ms after it came or was read, nothing else is asked for. The demuxer then usually
  announces its next page, which would have to wait behind that data. So that the reader knows about every step,
  the demuxer also announces the reads it makes itself while it opens a file.
- On HTTP/2 a skip that first has to look into the index ends the long film answer. Its data would come before every page, and the skip
  is about to leave that place anyway. On HTTP/1.1 the pages go over another connection.
- Each request brings at most 1 MiB. The reader joins neighbours less than 4 KiB apart and drops the gap.
  Pages use up to 4 MiB apart from the 64 KiB cells. The least recently used complete page goes first.
- Reading a page leaves the film cursor and its read-ahead alone. A refused request falls back to an ordinary read.
- `Landing` starts reading the film where playback will resume. It leaves earlier announcements in place.
  `SeekTarget` drops pages that have yet to be requested and starts a new reading position if its length is positive.
  The reader ignores `IndexAt` and `Sequential`.

**2. The rest of the index comes in the background.** The demuxer sends `Keep` ranges in track order with video first (MP4-D43).
Movies whose index was read whole need none.

- With no waiting read or open page, each active cursor must have 4 MiB or half its share of read-ahead, whichever is less.
  When stock falls below that point the current request may finish.
- The reader loads one range at a time in order. Each request asks for about 100 ms of data in whole 64 KiB cells,
  from 64 KiB to 1 MiB, or the bytes left at the end. HTTP/1.1 leaves a connection free for skips.
  HTTP/2 uses a low priority stream on the active connection.
- **What the background is about to bring doesn't count.** Its request may go over a connection that is not warm yet. A page in the middle
  of it then came 0.8 to 1.9 s after playback needed it, although two quick connections had nothing to do. So such a page is asked for
  again as soon as it is announced or read. It is small, and whichever comes first is used.
- The reader keeps up to 32 MiB until close, also across skips. It cuts off any excess at the end.
  A failed request waits a second before trying again. Each further failure doubles the wait up to a minute.

**3. Growing the index never waits.** A new method `ByteSource::resident(offset, len) -> bool`: would this read return without waiting? Sources that cannot tell say yes, and
the demuxer then behaves as before. The demuxer takes a background step only when its bytes are there, and otherwise tries again 256 KiB later.

**4. Opening all tracks side by side (MP4-D44).** When the rest of a large index is missing after the probe, a scout follows box headers ahead of the walk.
Each track header tells it where the next track starts. It announces that place first, starting 1 KiB early to catch small boxes at the end of the track.
It then follows the tables inside the track. The walk still reads the tracks in order and makes every decision about the index.

- The scout keeps up to 64 windows and follows up to 4096 boxes. Each new window holds 16 KiB plus 64 bytes for headers.
  At a track boundary the announcement covers another 2 KiB so that the track headers and a first page can arrive together.
  The scout follows all leads whose bytes are ready before waiting for the oldest lead or the window the walk needs, whichever came first.
  The walk uses the bytes already there and reads the rest of a complete box into its own buffer.
- The walk splits tables from 32 KiB and skips gaps of that size. The scout announces whole tables or their first pages as needed.
  A positive start time leaves the initial size and offset pages for later.
- A complete time table with up to 1024 runs gives the sample count. After a large composition or chunk map table, the scout can guess where a size table
  with four bytes per sample would end. It announces a window there with 1 KiB of room before it. It never reads from a guess alone.
- When the top level ends, the scout announces up to 64 KiB after the index for the first picture if the film data has not started yet.
  It skips this for a positive start time or a movie with fragment defaults.

**5. The first picture before the long tables (MP4-D45).** The exact place of a landing needs every composition offset up to there, often more than half a megabyte.
Decode times and sync samples are already known, and the few pages with sizes and offsets are small and come first. From these the demuxer guesses the landing and
announces it while the long table is still arriving.

- It guesses only when `resident` says that the composition offsets are missing, and looks again after the pages. Local files and short tables never lead to a guess.
- Sync samples usually share one composition offset. The guess takes that of the first sample. If it is wrong, it is usually one group of pictures off. Then one picture was asked for in vain, and
  the exact landing follows as before.
- This holds for resumes and for far skips. Signed composition offsets are read whole at opening, so there the guess comes at the end of the walk through the index.
- There is no guess when the video track itself has a long chunk map that is not there yet.
- The first packet can still wait for the chunk map of a sound track, which decides where the sound goes on.

**6. The film right behind the index (HTTP-D75).** With the guess alone the picture came a little sooner, but the first MiB of the film up to 0.4 s later. The reader had three rules
that were made for landings after the index.

- *The film waits while the index is read.* So only the picture itself was asked for, and the rest a round trip after everything else. Now the film may follow at the landing as soon as no more of the
  index is missing than one round trip brings. Asked for earlier, it took half the line on HTTP/2 while 1.9 MB of index were still coming at 25 Mbit/s.
- *A new place ends the old answers.* The first request for the file also brings the beginning of the index. On HTTP/2 the landing cancelled it, and half a megabyte was asked for again,
  some of it twice. Now an answer goes on up to the last part of the index that somebody needs.
- *Nothing competes with the first answer of a skip.* If that was kept short because of the index, the rest now follows without waiting for it.

And the end of the index must not get stuck: until it is there, no more of the film is under way than the line holds. Otherwise the last 24 KB waited 100 ms behind film data.

Resumes at one hour, before the guess and with all of this, medians of five in ms, picture / first MiB (noise about 40):

| Index in front of the film | Line | HTTP/1.1 before | after | HTTP/2 before | after |
|---|---|---|---|---|---|
| 9 MB, more than half of it the chunk map of the sound | 130 ms, 100 Mbit/s | 1271 / 1422 | 1239 / 1337 | 1366 / 1582 | 1345 / 1503 |
| | 26 ms, 100 Mbit/s | 403 / 566 | 369 / 521 | 384 / 496 | 389 / 459 |
| | 60 ms, 25 Mbit/s | 1225 / 1617 | 1224 / 1598 | 1155 / 1558 | 1184 / 1470 |
| 4 MB, with a short chunk map | 130 ms, 100 Mbit/s | 1214 / 1386 | 1097 / 1250 | 1230 / 1402 | 1212 / 1377 |
| | 26 ms, 100 Mbit/s | 298 / 391 | 281 / 367 | 302 / 386 | 293 / 378 |
| | 60 ms, 25 Mbit/s | 850 / 1236 | 899 / 1299 | 812 / 1175 | 759 / 1138 |

### Short indexes

Up to 1 MiB an index is read whole, above that in parts. Going from part to part takes about three more round trips after the first answer, because one part says where the next one is.
On a connection that is already fast, the rest of an index of 2 or 3 MB comes in less time than that. An app that has just played another film, or shown the page of this one, has such a
connection. So the demuxer also announces the rest as a whole if it is at most 4 MiB (MP4-D52), and the reader asks for it at once if the line brings it in three round trips (HTTP-D99).
The parts still go out on their own, so nothing waits for the large answer.

Resumes at about one hour in a film of two hours with a 2.8 MB index in front, HTTP/1.1. This server keeps its speed after a pause. Measured on 2026-12-28, medians of six to eight, time to
the first picture in ms:

| Line | Connection used 1.5 s before | | New connection | |
|---|---|---|---|---|
| | before | after | before | after |
| 90 ms, 200 Mbit/s | 554 | 379 | 829 | 804 |
| 130 ms, 100 Mbit/s | 681 | 601 | 1115 | 1087 |
| 26 ms, 100 Mbit/s | 249 | 262 | 265 | 271 |
| 60 ms, 25 Mbit/s | 728 | 745 | 860 | 823 |

- The first two lines gained 50 to 197 ms in every round at other places, and 45 and 60 ms from the start of the film. The other differences are smaller than the spread.
- A server on Linux with its usual settings starts slowly again after a pause. There the gain after another film is smaller: 626 to 585 ms on the first line (18 openings each) and 900 to
  742 ms on the second (16 each).
- **On new connections it brings nothing that shows,** over HTTP/1.1 and HTTP/2 alike. What helps there is a larger first request, see [an MP4 from the middle](line-speed.md#an-mp4-from-the-middle).
- Always reading up to 5 MB whole would have been wrong: 164 ms slower on the near line and 300 to 370 ms slower on new connections.
- With a 4 MB index it gains 109 ms at 130 ms and 300 Mbit/s and nothing at 90 ms and 200 Mbit/s. A trial with 9 MB gained nothing on the faster of the two, hence the limit. Over HTTP/2 a trial made no difference.
- **Open the demuxer as soon as the reader is open, with the start time.** When it opened 250 ms later, the picture came 180 ms later on the first line and 110 ms later on the second.

**C interface (ABI 1.12).** Hosts can handle kind 5 for `Keep`, kind 6 for `Landing` and the optional `resident` callback in `huitzil_io`. Ignore unknown kinds.

## Marks

Announcements must leave packets, timestamps and landing places as they are, byte for byte.

Over lines with a real round trip and HTTPS:

- far skips never slower than with `HttpSource`, and with the index loaded no more than two round trips,
- no read during playback waits for the index,
- opening on own connections as fast as with `HttpSource`, and with tracks opened side by side (MP4-D44) faster than both were before,
- small and fragmented MP4s: no change.

A local server that only delays its answers says little here: with no round trip a new connection costs nothing, and `HttpSource`
opens up to eight. There it was up to twice as fast as the new reader (far skips in 78 and 158 ms with 25 ms per request). With a real round trip the new reader wins at every distance.

## Results with announcements

The demuxer announces (MP4-D43) and both planners listen (HTTP-D68), but tracks are still opened one after the other. Measured on 2026-12-23 in real time: Caddy with HTTPS and the
kernel's own TCP behind a line with 100 Mbit/s, the same test film as above. Times in ms, medians of eight skips.

| Round trip | | `HttpSource` | HTTP/1.1 | HTTP/2 |
|---|---|---|---|---|
| 26 ms | Opening | 521 | 469 | 439 |
| | Far skip / with the index loaded | 145 | 100 / 57 | 117 / 69 |
| | Near skip | 67 | 78 | 93 |
| 50 ms | Opening | 954 | 859 | 849 |
| | Far skip / with the index loaded | 244 | 130 / 73 | 180 / 113 |
| | Near skip | 104 | 72 | 123 |
| 130 ms | Opening | 2395 | 2137 | 2136 |
| | Far skip / with the index loaded | 621 | 332 / 185 | 365 / 178 |
| | Near skip | 267 | 178 | 212 |

- **Playback never waits for the index any more.** Eight seconds of a film with 25 Mbit/s, three runs each: with `HttpSource` up to 25 reads per run waited, and the picture came 0.3 to 0.8 s late
  with 50 ms and 1.7 to 2.5 s with 130 ms. With the new reader no read waited on either protocol.
- **Opening is only a tenth faster.** Eight pages one after the other cost a round trip each. That is what MP4-D44 is for.
- On HTTP/2 skips are up to one round trip slower than on HTTP/1.1, because the pages come after what is still on its way from the last place.
- **Tables of 16 to 256 KiB were read with a round trip for every 16 KiB.** Films have them when each chunk holds half a second or so, as many programs write them. The walk reads such tables whole,
  but announced each 16 KiB only when it got there. A film with one audio track and a 4 MB index then took 4.4 s to open at 130 ms, three times as long as without announcements. Now each
  table is announced in one go: 1.6 s on HTTP/1.1, 1.8 s on HTTP/2, 2.0 s with `HttpSource`. That is still a tenth more than without announcements (1.5 s), where read-ahead brings the
  whole index. MP4-D44 is for that too.

## Results with all parts

Measured on 2026-12-24 with 100 Mbit/s, HTTPS and the kernel's own TCP, in ms, medians of three runs with eight far skips each. "D44 alone" adds tracks opened side by side
(MP4-D44) to the version above. "Now" also has the shorter openings (HTTP-D73, D74), requests that start at the wanted byte (HTTP-D71) and the film right behind the index (MP4-D45,
HTTP-D75).

| Index in front of the film | Round trip | | HTTP/1.1, D44 alone | now | HTTP/2, D44 alone | now |
|---|---|---|---|---|---|---|
| 9 MB | 130 ms | Opening | 1620 | 1082 | 1722 | 1073 |
| | | Far skip | 348 | 337 | 347 | 296 |
| | 26 ms | Opening | 353 | 230 | 342 | 247 |
| | | Far skip | 102 | 101 | 109 | 100 |
| 4 MB | 130 ms | Opening | 1649 | 1080 | 1784 | 1196 |
| | | Far skip | 322 | 315 | 330 | 299 |
| | 26 ms | Opening | 419 | 266 | 427 | 247 |
| | | Far skip | 86 | 81 | 106 | 99 |

- **Opening takes about a third less time** than with MP4-D44 alone.
- What is left at 130 ms is about eight round trips. Three are the connection and the first answer. The others are pages that name the next page, and connections that are still gaining speed.

## Not built

- **Guessing where the next tracks start.** Audio tracks of the same kind have indexes of nearly the same size. Once two are known, a page around the expected start of the third and fourth
  could save their round trips. A wrong guess costs 16 KiB and nothing else, because it is only an announcement.

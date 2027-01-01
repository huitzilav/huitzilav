# Host guide

How an app opens, reads and seeks films with HuitzilAV. "Host" means the app around the engine.

- Codes such as HTTP-D62 or MKV-D49 are entries in the [rule tables](rules/). They say why something is the way it is. You can ignore them while reading.
- The notes on Jellyfin and Plex come from black-box tests against single versions (the 12.4.0 demo and 1.43.x). For Silo (build 31911852) its public source code was read as well,
  see the [clean-room rules](clean-room.md). Other versions may behave differently.

Some words used here:

| Word | Meaning |
|---|---|
| Keyframe | A picture that can be decoded without the ones before it. Every seek has to land on one |
| GOP | The pictures from one keyframe to the next |
| Pre-roll | Pictures between the keyframe and the wanted time. They are decoded but not shown |
| Remux | The server puts the same video into another container while it sends it |
| Transcode | The server also encodes it again |
| Replan | Silo's request for a new address, for example after a seek |

## The shortest way

```rust
let client = HttpClient::new(&HttpClientConfig::default())?; // one for the whole app
let mut config = HttpConfig::new(url);
config.own_connections = true;
config.http2 = true;
let reader = Arc::new(SharedReader::new(&client, config));
reader.open()?;

let mut film = AnyDemuxer::open("mkv", reader.view(0), HeapAllocator, Limits::default())?;
// film.tracks() has the codecs and what the decoder needs to be set up.
while let Some(packet) = film.read_packet()? {
    // packet.data goes to the decoder of the track packet.track_id.
}
```

[packets.rs](../crates/huitzil-transport-http/examples/packets.rs) is a complete program that also finds out the format. For local files, implement `ByteSource` from `huitzil-core`: it
needs a read at a position, the size, and whether seeking is possible.

### Closed captions in video

Pass each H.264, HEVC or MPEG-2 video packet to `huitzil_subtitles::caption_channels(&track, &packet)`.
Keep the distinct channels it reports. Some appear only later in the film.
For the chosen channel use `Subtitles::captions(&track, channel, renderer, style)?`.
Push every video packet in decode order, even pictures without captions. Only caption pairs are kept.
Use `next_change()` to draw ahead safely across B-frames. It can return `None` until another packet arrives.
After the last packet call `end()`, so that `next_change()` names the last captions too. Call `reset()` after seeking.
Some MP4 files have a track of their own for them, with `CodecId::Cea608`. The same calls take that track and its packets.
The [C interface](capi.md#closed-captions) has the same calls.

**Which network reader?**

| Reader | For | Notes |
|---|---|---|
| `SharedReader` with `own_connections` | Films that the server has as a file | The fast one. Several threads can read through it. HTTP/2 and HTTP/3 only work here. Without `own_connections` it is a wrapper around the next one |
| `HttpSource` | HLS segments, and streams the server makes while it sends them | One reader for one thread, HTTP/1.1 |

---

## 1. Setup

### Shared `HttpClient`
Create **one** `HttpClient` per app or playback session with `HttpClient::new(&HttpClientConfig::default())` and open
every `HttpSource` through `HttpSource::open_with_client(&client, cfg, mode)` (`HTTP-D29`,
`crates/huitzil-transport-http/src/lib.rs`).

- `HttpClient` is `Clone + Send + Sync` and shares the HTTP connector’s idle connections across sources.
  Defaults are 16 total, 4 per host and 45 seconds of idle time. Set any of these limits to zero to disable reuse.
  Demand requests prefer recently used connections that have received at least 256 KiB (HTTP-D61).
  A film from a playlist keeps two used ones idle for the next skip (HTTP-D117), so leave at least 2 per host, better 4.
- Ranged sources start `fetch_threads` workers (default 2). Demand and urgent hints can grow the pool on demand to `urgent_fetch_threads` (default 6). Set both to 1 to serialize fetches. Extra workers never start read-ahead. The idle limits above still apply after a burst.
- Sharing cuts HLS start latency by avoiding a new TCP/TLS handshake per segment (measured on Plex at ~150 ms RTT:
  1.45 s → 0.93 s to first packet).
- With `HttpConfig::http3`, the client learns which servers have HTTP/3 (HTTP-D84). Store what `http3_servers()` returns and hand it to `restore_http3_servers()` at the next start. Without that, the
  first film after each start opens over HTTP/2, and so do those that follow it closely. Playlists begin over HTTP/2 until HTTP/3 has shown that it is fast enough there, which is in that list too. The list names the servers that were used, so treat it like the rest of the user's data.
- Cancellation (`CancelHandle`), `Interrupter`, `TransportMonitor`, headers, and `AuthProvider` stay strictly per
  source. Note that `open_with_client` uses the client's `tls_roots`, `certificate_check` and socket timeouts, ignoring those fields on
  `HttpConfig`.
- Keep the default `tls` feature enabled on `huitzil-transport-http` (`TlsRoots::WebPki`). For a self-hosted CA, pass
  `TlsRoots::Custom(der_certs)` in `HttpClientConfig`.

For direct HTTPS, a host that can build missing certificate chains may set
`HttpClientConfig::certificate_check` or, for `HttpSource::open`, `HttpConfig::certificate_check`
to an `Arc<dyn CertificateCheck>` (HTTP-D67). The default is `None`. The callback runs only
after normal verification fails. Verify the requested host, dates and trust chain before
returning true. The input contains DER certificates in wire order, leaf first. Handshake
signatures are always checked. Calls run on a connecting thread under a per-client lock,
so avoid opening another connection on the same client from the callback. The client remembers
the last accepted host and exact chain. Create a new client when the trust policy changes.
Proxied connections continue to use the configured roots through ureq.

### `Limits` and `Allocator`
`Limits::default()` (`crates/huitzil-core/src/lib.rs`) bounds every parser allocation against damaged input:

| Field | Default | When a console host might tune it |
|---|---|---|
| `max_hls_playlist_bytes` | 16 MiB | Fits Jellyfin-style long-URI playlists up to ~15 h at 3 s segments. Lower only if memory is tight. |
| `max_hls_expanded_bytes` | 32 MiB | Bounds `EXT-X-DEFINE` substitution and relative-URI base expansion (`HLS-D18`). |
| `max_hls_seek_hold_bytes` | 32 MiB | Caps packets held during HLS seeks; matches a ~4 s GOP at 60 Mbit/s. Lower on memory-constrained devices (earlier landing, no lost data; `HLS-D13`). |
| `max_ts_seek_hold_bytes` | 32 MiB | Caps packets held while landing on a keyframe in `TsDemuxer::seek`. |
| `max_mkv_seek_scan_bytes` | 32 MiB | Caps forward scan from a chosen cluster in `MkvDemuxer::seek`. |
| `max_box_size` / `max_packet_size` | 16 / 32 MiB | Caps fully read boxes and individual packet payloads. For seekable MP4 with a `moov` payload over 1 MiB, the box limit bounds compacted metadata and retained index data separately. The on-disk `moov` may be larger. A seek or later read can reach the index limit as runs accumulate. |

Pass `HeapAllocator` for standard heap `PacketBuf`s, or implement `Allocator` to allocate directly from a decoder
buffer pool ([architecture](architecture.md#the-byte-source)).

---

## 2. Opening Media

### Direct file vs HLS
- **Direct file (MP4, MKV, TS):** open an `HttpSource` and pass it to `Mp4Demuxer::open`, `MkvDemuxer::open`, or
  `TsDemuxer::open`. The demuxer emits `TransportHint`s (`IndexAt`, `WillRead`, `SeekTarget`, `Sequential`) through
  `ByteSource::hint`; `HttpSource` handles them automatically (`HTTP-D06`–`HTTP-D09`, `HTTP-D28`).
- For HLS, pass a playlist fetch callback to `huitzil_hls::load_media_playlist`, then pass the returned playlist
  and imports with your `SegmentFetcher` to `HlsDemuxer::open_with_imports`. Inside
  `SegmentFetcher::open`, open each segment with `HttpSource::open_with_client` in `Mode::Progressive` (whole-object
  GET, unless `req.byte_range` is set). In `Mode::Auto` each segment takes three requests instead of one. Over a whole test stream of
  about 300 segments with a round trip of 50 ms that added about 35 s of waiting.

### Predicting the first read

When opening a seekable MP4 with `AnyDemuxer::open_with`, leave `OpenOptions.start_time_us` at
`None` if the start is unknown. Use `Some(0)` to play from the beginning, or `Some(t)` for a
positive resume time in microseconds and still call `seek(t)` immediately after open.
A different first operation can waste prefetch bytes but does not change playback (MP4-D38).
Matroska uses a positive time in the same way: its index and the place of the start are asked for during the open (MKV-D49).
Open the demuxer as soon as the reader is open, even if the player isn't ready for packets yet. Until then nobody asks for the place of the start.
In a long MP4 opened 250 ms later, the first picture came 110 to 180 ms later ([measurements](long-mp4.md#short-indexes)).
In C, check `huitzil_has_capability("start_hint")`, include `HUITZIL_START_HINT` in `huitzil_config.flags`
and set `start_time_us`. Zero or negative times predict playback from the beginning (CAPI-D14).

### Reading HDR metadata

MP4 and Matroska/WebM open without fetching a video sample for HDR. If you need colour, range, mastering
display or content light, check `tracks()` again after reading each AVC or HEVC track’s first keyframe.
In C, call `huitzil_track_info` again for that index and check its validity bits. A seek before the first read
still allows this update. Later keyframes do not trigger another search (MP4-D42, MKV-D46).

### Setting up the decoder while the film loads

An MKV or MP4 can say where playback begins before anything of that place has arrived. Call `first_times()`,
then `picture_known()`. If it returns true, `tracks()` is complete: call `seek_by_index(t)`, which leaves reading
at the place to the first packet (MKV-D52), and `announce_playback(len)` with the number of bytes that you need soon.
If it returns false, call `seek(t)` and read the first keyframe before you set up the decoder.
With `OpenOptions::late_index` the open doesn't wait for the index of an MKV either. If `landing_ready(t)` returns
false after it, `seek_by_index(t)` would wait, so call it on another thread while you set up the decoder.
The packet interface in C does this on its own (PKS-D21).

### Sharing a file across threads

Reuse one `HttpClient` across files. Give each file an `Arc::new(SharedReader::new(&client, cfg))`
before calling `open()` once on a worker thread. It returns the length or an error such as
`NoLength`. Use `read_at(offset, &mut buf)` or `view(position)` for independent cursors.
Reads take turns and share cached data. Zero means EOF. A successful read clears
`last_read_failed()`. Call `close()` from any thread to cancel opening and all reads,
release storage and retire the file even if views remain.

Pass `reader.view(0)` directly to a demuxer as a `ByteSource`. Positional reads leave the view position alone.
To forward hints yourself, call `SharedReader::hint` after opening. `SharedReader::resident(offset, len)`
checks whether every byte is ready. Neither waits for another read. A source that reports which bytes have yet to arrive helps long MP4 films open sooner. A fallback source reports true and
accepts hints while free. Direct ranged files can use an additional 4 MiB for pages and 32 MiB for kept ranges.

**Hints from another thread** than the one that reads are fine, once `open` has returned. Announce the place with `WillRead` and `HintPriority::Now`, for example its first MiB (4 MiB at most).
`Landing` and `SeekTarget` say where the same thread reads next: with own connections they ask for nothing while a read waits. With `Now`, everything else waits until the place has arrived.
`SharedReader` does one read at a time, so a second thread that reads holds up the first one. `SharedReader::peek(offset, &mut buf)` doesn't wait: it copies what is in memory, says how much that
was, and doesn't count as a read. Announce what you need with `WillRead`, then look until it is there. If `resident` says yes and `peek` still brings nothing, the server has no ranges or the reader runs
without own connections. Then use `read_at`.

Set initial headers in `cfg.headers`. For login, register `on_login(timeout, callback)` before
opening. Queue the rejected generation for refresh and return promptly. Use a weak reference
if the callback needs the reader. Call `set_headers` with the whole set, even when unchanged.
The reader uses this mechanism in place of `cfg.auth` and handles skips without `cfg.interrupter`.
Give a cursor its own `reader.view(0).with_interrupter(interrupter.clone())` to stop its reads without closing the shared file. Call `rearm()` to continue. Clones of that cursor share the same interrupter.

Set `cfg.open_retry` for the first GET and `cfg.retry` for playback. Sequential buffering starts
automatically. Budget cache and stream separately, for example 16 one-MiB cache blocks plus
`set_stream_buffer(bytes)` sized for the desired playback duration. Shrinking drains unread excess.
Inspect `stats()` for bytes, download time and read waits. Builds with debug assertions or the
Cargo feature `outage` also offer `set_outage(true)` to simulate a lost connection until
`set_outage(false)`. Connections wake every 25 ms in such a build, so don't measure processor time with it.

When the system refuses memory for the film, `SharedReader` on its own connections loads less ahead for a
while instead of ending the program (HTTP-D94). `buffered_bytes` in the statistics then stays below the setting.

Direct connections share the client’s address history and HTTP/1.1 TLS tickets. The client races up to eight addresses within the connect timeout (HTTP-D66). Proxies keep the ureq connector.

For direct ranged files, set `cfg.own_connections = true` before constructing a `SharedReader`
for the fast reader (HTTP-D62). The default is off. Each enabled file dials three
connections, up to eight while one is too slow for the film (HTTP-D69), and budgets the stream target plus 16 MiB for cells. `history_bytes` lowers the 16 MiB on a device with little memory (HTTP-D115). Reusing the client lets later
files use remembered opening sizes and avoid pipelining on incompatible servers. A configured
proxy uses the normal reader. A server that ignores ranges uses progressive buffering. With
`warm_open_connection` off, only one request goes out until the server has answered it.
Set `cfg.plays_from` when a film goes on somewhere in the middle, because the reader can't know that when it opens the file:

| `PlaysFrom` | When | What it brings |
|---|---|---|
| `Start` | The film plays from its start, any other file such as Matroska or MPEG-TS, or you don't know (default) | |
| `Middle` | An MP4 that is resumed | 40 to 200 ms on a distant line (less over HTTP/1.1 with a small index), if a film from this server played before and its connections are gone ([measurements](line-speed.md#an-mp4-from-the-middle)) |
| `MiddleIndexAtEnd` | A Matroska file that is resumed, if you have measured that it helps with your server | On simulated lines up to half the time right after another film. With a real server it brought nothing, and one film came 0.4 s later ([measurements](line-speed.md#the-index-at-the-end)) |

The wrong one only costs time, up to 0.4 s.
The option has no effect on `HttpSource`. In C, set `HUITZIL_HTTP_RESUMES` and the expected format in
`huitzil_http_request`. See [Files from the network](capi.md#files-from-the-network).

Set `cfg.http2 = true` alongside `cfg.own_connections` to offer HTTP/2 over direct HTTPS
(HTTP-D64). The setting defaults to false. The Cargo feature
`http2` is enabled by default and includes TLS. Builds without it continue to use HTTP/1.1.
The reader shares one session across ranges and keeps a second in reserve, up to eight while one is too slow (HTTP-D69). Reuse the same
client to keep a session between files. Redirects and incompatible servers use HTTP/1.1.

### Resuming a direct file
When a seek will immediately follow open on Matroska or fragmented MP4, set
`HttpConfig::open_tail_bytes` to `128 * 1024` before opening in `Mode::Auto`. With the default
extended probe this fetches the end of the file in parallel for `Cues` or `mfra` (`HTTP-D46`).
Leave it at zero for playback from the start, regular MP4 or metered connections. Fragmented MP4 with a
front `sidx` gains nothing and opens about 10 ms later (measured at 40 Mbit/s). The extra
bytes share bandwidth with the probe even when the index is elsewhere.

### Transport `Mode` and validators
| Server response | Mode to use | Result |
|---|---|---|
| Static file (supports `Range`) | `Mode::Auto` | Probes 64 KiB (`HTTP-D01`); `206` enables ranged block cache + `Sequential` streaming. |
| Generated progressive stream (`Accept-Ranges: none` or `200 OK`) | `Mode::Progressive` (or `Mode::Auto` fallback, `HTTP-D02`) | One `GET`, `seekable() == false`, bounded `stream_buffer` (16 MiB default, `HTTP-D03`). |

- **Validators (`HTTP-D21`):** `HttpSource` sends `If-Range` with a strong `ETag` or a
  `Last-Modified` date at least a minute old, and **also** compares `Content-Range` total length, `ETag` (strong or weak), and
  `Last-Modified` on every `206`. If the file changes mid-play (even on servers that ignore `If-Range`), it fails with
  `HttpErrorKind::SourceChanged` and drops cached blocks.
- **Wrong range (`HTTP-D31`):** a `206` whose `Content-Range` starts at a different byte than requested fails at
  once with `HttpErrorKind::UnexpectedRange` (no retry; cached blocks are kept). It points at a broken server or
  proxy; reopening through another path is the host's call.
- **Auth & monitoring:** attach static headers via `HttpConfig::headers` or dynamic refreshable headers via
  `HttpConfig::auth` (`AuthProvider`, single-flight refresh on `401`, `HTTP-D22`). Keep a `TransportMonitor` from
  `source.monitor()` to inspect `stats()` and `last_error()` (`HTTP-D19`). Never log request headers or query strings
  (`HTTP-D16`, `HLS-D05`).
- **Stalls and idle:** `stall_timeout_ms` (default 20 s) is a per-socket-read timeout, never a whole-body limit
  (`HTTP-D27`). In `Sequential` mode, a paused full buffer closes after `idle_close_ms` (20 s) and reopens
  transparently (`HTTP-D25`). In `Progressive` mode, a dropped connection drains buffered bytes then reports
  `HttpErrorKind::StreamLost` (`HTTP-D26`). After `HttpPart::resume_after_cut`, a part of `SharedReader` asks for the rest
  by itself instead, within `HttpConfig::retry` (`HTTP-D116`).

---

## 3. Seeking

### Latest-seek-wins (scrubbing)
Pair a shared `Arc<SeekSlot>` (`huitzil-core`) with a shared `Interrupter` (`huitzil-transport-http`, passed via
`HttpConfig::interrupter`). **Order matters** (`crates/huitzil-core/src/seek_slot.rs`, `HTTP-D30`):

```rust
// UI / control thread: interrupt FIRST, then post.
interrupter.interrupt();
seek_slot.post(target_us);
```

```rust
// Demux thread: take, rearm, verify current, then seek.
loop {
    if let Some((generation, target_us)) = seek_slot.take() {
        interrupter.rearm();
        if !seek_slot.is_current(generation) {
            continue;
        }
        match demuxer.seek(target_us) {
            Ok(SeekOutcome::Done { landed_us }) => {
                active = generation;
                // Flush decoder; decode pre-roll from landed_us up to target_us.
            }
            Ok(SeekOutcome::NeedsReopen { time_us }) => {
                // Reopen server stream at time_us, then demuxer.resume(new_src, timeline).
                active = generation;
            }
            Err(Error::Io(IoError::Interrupted)) => continue,
            Err(e) => return Err(e),
        }
    }
    match demuxer.read_packet() {
        Ok(Some(pkt)) if seek_slot.is_current(active) => { /* submit to decoder */ }
        Ok(Some(_)) => continue,
        Ok(None) => break,
        Err(Error::Io(IoError::Interrupted)) => continue,
        Err(e) => return Err(e),
    }
}
```

Reversing `interrupt()` and `post()` can race and fail the newest seek with `IoError::Interrupted` after `take()`.
`IoError::Interrupted` never poisons the demuxer (`HLS-D20`); `CancelHandle::cancel()` permanently aborts the source
(`HTTP-D15`) and wins over `Interrupter`.

### `NeedsReopen`, `Timeline`, and `landed_us`
- Forward-only sources (`!seekable()`) return `SeekOutcome::NeedsReopen { time_us }` (`crates/huitzil-container/src/lib.rs`).
  The host requests a new stream starting at `time_us` and calls `demuxer.resume(new_source, timeline)`:
  - `Timeline::Continues`: the new stream's timestamps are already on the original clock.
  - `Timeline::StartsAt(origin_us)`: the new stream's time zero corresponds to `origin_us` on the original clock.
- `SeekOutcome::Done { landed_us }` reports the actual keyframe (or fallback) timestamp where packet delivery resumes,
  which is typically **at or before** `target_us`. The host must flush the decoder, decode from `landed_us` without
  presenting frames before `target_us` (pre-roll), and start presenting at `target_us`.
- A subtitle can be on the screen already where a seek lands. Name the tracks that you show with
  `deliver_earlier_subtitles(ids)` before the seek, also when the viewer switches subtitles on. Most MKV files list
  them in their index. They follow the first keyframe with their own times, which lie before it (MKV-D54).

---

## 4. HLS Specifics

- `load_media_playlist` follows one distinct variant, resolving references after redirects. Several variants
  and separate audio are unsupported. HLS-D25 reports skipped subtitles, I-frame or image playlists once.
- Use `load_with_sound` for a separate audio playlist. Pass the returned sound and its own fetcher to `HlsDemuxer::open_with_sound`.
  Give both lists the master’s imports through the same options. Keep reload timing and redirect history per list.
- For live TV, `window()` returns the playable interval and
  recommended live position on the packet clock. `refresh()` asks once for a newer list and preserves queued packets.
  After BehindWindow, seek to `window().oldest_us` or `window().live_us`. Reopen on Restarted.
  A rolling list uses a nonnegative hint, then EXT-X-START, then a delay of three target durations.
  See [Live lists](capi-hls.md#live-lists) for C. For the packet source set `HUITZIL_PKS_LIVE` and call `window` for the latest interval.
  Set `HUITZIL_PKS_SEPARATE_AUDIO` for sound in its own playlist. Allow simultaneous requests for both lists.
  A Rust app can leave the network of the packet source to `list_source` (PKS-D36): prepare a `SharedReader` with headers,
  `on_login` and retries as for a file, but don't open it.
- For growing lists, retry an empty open or a stalled read after `Error::NotReady`. A seek near the listed
  end can land on a keyframe already found. At or beyond the estimated end, seek reloads once before
  choosing a segment. A failed reload or still-unlisted target leaves playback in place (HLS-D21–D23).
- To resume, set `huitzil_hls::OpenOptions.start_time_us` to `Some(hint)` and use `HlsDemuxer::open_with`.
  MP4 takes a packet time. HLS counts microseconds from the first listed segment. In C, check `hls_start_hint`
  and set `HUITZIL_START_HINT`. After opening, seek to `start_us() + hint` (C uses `huitzil_hls_info.start_us + hint`).
  The first playable segment qualifies. A positive hint can override EXT-X-START and start playback at the buffered landing.
  On other lists zero preserves ordinary playback until a seek and honors an EXT-X-START behind the start. A negative hint opens normally.
  The origin is exact for segment zero. For later segments it uses preceding listed durations, including gaps, so rounding
  can change the landing near a keyframe (HLS-D28).
- If you start playback at the landing, set `seek_tolerance_us` at open to get the first picture sooner (HLS-D29).
  About one segment duration usually avoids the extra download on a first TS seek. If you decode to the exact target,
  tolerance gains nothing and may mean more decoding. Leave it at zero in that case. In C, check `hls_seek_tolerance`
  and set `HUITZIL_SEEK_TOLERANCE`. The option also applies to hints and EXT-X-START.
  For example, set `seek_tolerance_us = 6000000` for a six-second resume tolerance. After the resume seek, call
  `demux.set_seek_tolerance_us(0)` for ordinary skips. In C, check `huitzil_has_capability("hls_set_seek_tolerance")` or
  `huitzil_abi_version() >= 65545` and call `huitzil_hls_set_seek_tolerance(handle, 0)`. Playback continues from the buffered landing.
- `start_us()` gives the packet clock origin even after EXT-X-START. `listed_duration_us()`, `segment_count()`
  and `is_ended()` reflect the latest reload. None of these calls fetches data (HLS-D26).
- **Landing guarantees (`HLS-D13`):** A successful `HlsDemuxer::seek` returns `SeekOutcome::Done { landed_us }` (never
  `NeedsReopen`). It prefers observed segment start timestamps over nominal `EXTINF` sums and steps back up to
  `max_hls_seek_step_backs` (8) when `EXTINF` drifts. If a segment has no primary-track timestamps, phase 1 stops at
  the segment boundary (or packet/byte cap) and falls back to another track's clock or the playlist position—never
  `target_us`. If phase 2 hits its hold or scan cap, it stops and lands on the best keyframe so far without dropping
  packets.
- **Faster seeks after playback (`HLS-D13`):** the demuxer tracks the smallest positive primary-track keyframe interval
  observed during reading and seeking. Once playback has seen a few keyframes, phase 2 stops scanning as soon as
  `K <= target_us` and `K + min_interval > target_us` (benchmarked on local HLS TS at 50 ms RTT / 40 Mbit/s: 460 ms /
  2.2 MB → 106–112 ms / 0.46 MB after 3 keyframes).
- **Look-ahead (`HLS-D09`):** `HlsDemuxer` calls `SegmentFetcher::upcoming` for at most **one** segment ahead and never
  prefetches further, avoiding server-side transcode restarts. For an uncached map, the default
  `open_init` calls `open(init)`, then `upcoming(first_media)` before the first init read. Hosts can
  overlap those requests. Over HTTP/1.1 the media segment should then get the connection that is already open: the first picture
  comes one to two round trips sooner than with the init segment on it. With `HttpSource`, give the two requests a
  [`ConnectionTurn::pair`](rules/transport-http.md#http-d105--two-requests-one-open-connection). **`upcoming` must return at once** (start the request on another thread): the demuxer waits for
  the call, and a blocking round trip there costs about one RTT per open and seek. Cache hits skip both calls. Keep one replaceable hint and check the actual
  media request before reuse, since a failed seek or step-back can change it. Keep map bytes stable
  for a given resolved URI and range. While opening and seeking, the adapter opens segments on demand and
  announces the next segment only when it is done.
- **Sound beside the pictures (`HLS-D52`):** segments written by FFmpeg hold all sound behind all pictures. Implement `SegmentFetcher::beside` and `take_beside` to fetch it with a range request of
  its own, or the first sound comes at the end of a segment's download. Both must return at once. With `HttpSource`, use `HttpPart::only` (HTTP-D118).
- **Encryption (`HLS-D06`):** any `EXT-X-KEY` with `METHOD != NONE` fails `HlsDemuxer::open` with
  `Error::Unsupported("encrypted HLS stream")`.
- **Diagnostics to log:** poll `demuxer.take_diagnostics()`. Watch for `HLS-D13` (fallback or cap-stopped seek),
  `HLS-D19` (overlapping segment packets dropped, or large backward timestamp jump passed through), `HLS-D12` (track
  layout mismatch across a discontinuity), and `HLS-D16` (`EXT-X-GAP` skipped).

### C callbacks for HLS

For built-in fetching, use [`huitzil_open_http`](capi.md#files-from-the-network) with capability `http_hls`.

Here the host transport copies request fields, starts a range request and
keeps the final playlist address alive until close. Its reads are sequential.
`transport_start` returns once the request is sent. The optional `upcoming` callback (not shown) can prepare one
request in the background and must return at once.

```c
static int32_t start(void *ctx, const huitzil_hls_request *r, huitzil_hls_stream *s) {
    s->opaque = transport_start(ctx, r->uri, r->offset, r->len);
    if (!s->opaque) return -1;
    s->size = UINT64_MAX;
    if (r->kind == HUITZIL_HLS_PLAYLIST)
        s->uri = transport_final_uri(s->opaque);
    return 0;
}
static int64_t read_range(void *ctx, void *stream, uint64_t off,
                          uint8_t *dst, uint64_t len) {
    return transport_read(ctx, stream, off, dst, len);
}
static void close_range(void *ctx, void *stream) {
    transport_cancel_and_release(ctx, stream);
}
static int32_t play(void *ctx, const char *uri, huitzil_handle **out) {
    huitzil_hls_io io = { .struct_size = sizeof io, .opaque = ctx,
                     .open = start, .read_at = read_range, .close = close_range };
    return huitzil_open_hls(uri, &io, NULL, NULL, out);
}
```

Keep the transport alive through `huitzil_destroy`. Subtract `huitzil_hls_info.start_us`
from packet times converted to microseconds for display. Add it back for seeks.

### Growing lists and new decoder settings in C

Check `huitzil_abi_version() >= 65546`. An ended list with only byte-free unmapped runs returns `HUITZIL_E_NO_MEDIA` at open.
Growing lists can still return `HUITZIL_E_NOT_READY`. Use `huitzil_hls_get_info` for the latest target duration in microseconds
(`target_duration_us`, zero if absent). Before decoding a packet, apply any `HUITZIL_NEW_EXTRADATA` entry to that track.
It can also restore an earlier configuration after a seek. Copy bytes needed beyond the next read or seek.
Each change is sent once: if you drop packets without decoding them, keep the last entry among them.

---

## 5. Silo

Measured on build 31911852 (2026-12-09, a private server) and, the same day, on the older public demo f1e03a03.
Silo is in active development; where the two differ, this says so:

- **Direct play** (`original_http`): `Mode::Auto`. `206` ranges, strong `ETag`, and `If-Range` is honoured.
- **Remux** (`server_remux_progressive`): `Mode::Progressive`. `Range` is ignored, or refused with `409` when the URL
  carries `remux_range=refuse`. On `NeedsReopen`, call `replan` with `seek_reanchor` and open the new plan's URL with
  `Timeline::StartsAt(timeline_offset_seconds)`; don't edit `?seek=` yourself, only the plan reports the origin.
  - Positions are 3–99 ms late, because the stream's first video packet is not at 0. For exact subtitles, subtract that
    packet's pts from the offset.
  - Fragments are 0.5 s with their audio. The older demo sent one fragment per GOP, all video before its audio: there,
    buffer a whole GOP before the first audio packet.
  - Check `player_start_seconds`: a file with a long keyframe gap gave 1,180 s of pre-roll.
- **HLS:** `master.m3u8` is itself a media playlist. Don't add `timeline_offset_seconds` to packet times: they are on the
  source clock, **+10 s** in MPEG-TS and +0 in fMP4. `HlsDemuxer::seek` targets use the same clock.
  - Transcodes list every 2 s segment at once, as MPEG-TS for H.264 or fMP4 for clients that take HEVC. A run from 0 is
    83 ms (H.264) or 125 ms (HEVC) later than one restarted by a seek. Segments really last 2.002 s at 23.976 fps, so
    use packet times, not `EXTINF` sums.
  - Copies are growing `EVENT` playlists starting at the plan's origin: keep reloading them, and `replan` for seeks
    outside the listed segments. `ENDLIST` came within 4 s or not within 40 s.
  - Never request a segment past the end of the list: on fMP4 transcodes that can damage the shared init segment.
- **Subtitles:** every track is offered as a sidecar (`.vtt`, `.ass`, `.sup`) in source time. The URLs carry no `st` and
  need the `Authorization` header.
- **Keep the session alive:** send progress every 10 s, also while paused and in direct play. Without it, sessions were
  gone within 110–158 s.
- **`HttpErrorKind::Gone` (410) is ambiguous on media URLs:** it covers stopped and expired sessions too. Ask progress or
  `replan`: `404` → start a new session; `410` → leave playback.
- **Auth:** use the signed `st` URL without an `Authorization` header, or `header_authenticated_media_v1` with headers on
  every request. An invalid header fails a URL whose `st` is valid. Redact `st` in logs.

---

## 6. Jellyfin

Based on Jellyfin 12.4 OpenAPI docs and black-box tests against the 12.4.0 public demo server (one 90 s H.264/AAC
sample):

- **Prefer Direct Play or HLS for seeking:**
  - **Direct Play** (`/Videos/{itemId}/stream?static=true`): `Mode::Auto`. Supports `206` byte ranges. Demo sent
    `Last-Modified` with **no `ETag`** and ignored an entity-tag `If-Range`; `HTTP-D21` handles this automatically.
  - **Generated progressive HTTP** (`stream.{container}`): `Mode::Progressive`. Demo returned `200`,
    `Accept-Ranges: none`, no validators. Seeking requires `NeedsReopen` with `StartTimeTicks` (**100 ns ticks**, e.g.
    60 s = `600_000_000`; the API doc wording "one tick = 10,000 ms" is inverted).
  - **HLS** (`master.m3u8` → `main.m3u8`): `EXTINF` is nominal (6.0 s while real remux segments varied 5.1–7.0 s). TS
    segments carry a +10 s clock offset; fMP4 segments start at 0.
- **Request `CopyTimestamps=true` and use `Timeline::Continues`:** by default, Jellyfin rebases progressive remux and
  transcode seeks to ~0 from the unreported keyframe before the target, making `Timeline::StartsAt(requested)` off by
  up to one GOP. With `CopyTimestamps=true`, the demo kept the original clock.
- **Session lifecycle:** keep `PlaySessionId` from `PlaybackInfo`, report `/Sessions/Playing`, `/Progress`, `/Stopped`,
  and `/Ping`. In the 12.4.0 demo, `DELETE /Videos/ActiveEncodings` was **asynchronous** (reusing `PlaySessionId`
  immediately twice returned the old job's output). Use a fresh session ID or wait before reusing.
- **Auth & playlist size:** send `Authorization: MediaBrowser ...` headers; Jellyfin also embeds `ApiKey` in
  `TranscodingUrl` and HLS segment URIs, so redact URLs in logs. The 16 MiB `max_hls_playlist_bytes` default now fits
  long Jellyfin titles with ~890-byte segment URIs (previously hit 4 MiB at ~3.8 h).

---

## 7. Plex

Based on black-box tests against one Plex Media Server 1.43.x over HTTPS with three 69–85 min titles:

- **Direct Play first:** open `Part.key` with `Mode::Auto`. Supports `206` ranges and a strong `ETag`, but Plex
  **ignores `If-Range`** (and `If-Match`/`If-None-Match`). Rely on `HTTP-D21`'s per-`206` validator check.
- **Call `decision` before `start`:** progressive starts without a prior `decision` for that session returned `400` in
  3 of 4 tries; with `decision` first, 5 of 5 succeeded. Inspect the `decision` response—do not assume the server
  honoured your requested resolution or audio codec (e.g. a generic Chrome profile at `videoQuality=60` produced 480p
  + MP3).
- **Prefer HLS (`start.m3u8`) for seeks:** Plex HLS outputs MPEG-TS with a complete VOD playlist, nominal integer
  `EXTINF`, and timestamps on the source clock **+ ~10.02 s** (including after `offset=`), so use `Timeline::Continues`.
  Progressive `start.mkv` is forward-only (`Accept-Ranges: none`) and rebases `offset=` to ~0 from an unreported
  keyframe; avoid it when seeking is needed.
- **Offset starts & 188-byte PAT-only segments:** `offset=` on HLS keeps all segments from 0 and sets
  `EXT-X-START:TIME-OFFSET` (handled by `HLS-D15`). Segments before the offset may return `200` with a single 188-byte
  PAT-only TS packet—start at the offset segment, never from segment 0.
- **Repeated segments after job restart:** jumping far back can restart the server job and return a segment overlapping
  the previous one (~2.2 s observed). `HlsDemuxer` drops overlapping packets per track and emits `HLS-D19` (exact for
  remux; for a re-encoded transcode, decode references are not repaired).
- **Auth & teardown:** send `X-Plex-Token` as a header via `HttpConfig::headers` on **every** request (relative segment
  URIs carry no credentials). Call `stop?session=` on end, seek-reopen, and error; stop took effect immediately on
  1.43.x.

---

## 8. Host Checklist

- [ ] Share one `HttpClient` across all `HttpSource`s in a session (`HTTP-D29`).
- [ ] Use `Mode::Auto` for static files and `Mode::Progressive` for generated streams and whole-object HLS segments.
- [ ] Share one `Interrupter` + `SeekSlot`; call `interrupt()` **before** `post()`, and `rearm()` right after `take()`.
- [ ] Flush the decoder on seek and pre-roll from `landed_us` to `target_us` before presenting.
- [ ] Log `TransportMonitor::last_error()` and `demuxer.take_diagnostics()`; never log headers or URL query strings.
- [ ] Silo: `replan` for remux seeks + `Timeline::StartsAt(timeline_offset_seconds)`; subtract 10 s from HLS MPEG-TS
  times; send progress every 10 s; on a media `410`, ask the control API before leaving playback.
- [ ] Jellyfin: pass `CopyTimestamps=true` + `Timeline::Continues`; use `StartTimeTicks` (100 ns); don't assume
  `ActiveEncodings` delete is synchronous.
- [ ] Plex: call `decision` before `start`; prefer HLS for seeks; send `X-Plex-Token` as a header; call `stop?session=`.

---

## 9. Open Questions

Still unconfirmed across other server versions and network setups:

- **Server versions & proxies:** behaviour on Jellyfin releases other than 12.4.0, Plex releases other than 1.43.x,
  reverse proxies, and loaded servers.
- **Idle & job lifetimes:** Jellyfin job/connection lifetime past 60 s and exact `ActiveEncodings` stop latency; Plex
  HLS job idle timeout and HTTP/1.1 keep-alive limit above 130 s.
- **Silo specifics:** the distance at which a request for a not yet encoded segment restarts the transcode; behaviour of
  builds newer than 31911852 (complete VOD playlists for MPEG-TS copies); paused streams past 180 s.
- **Plex specifics:** whether part `ETag` changes when a file is replaced; parameters for fMP4 HLS output; exact
  distance threshold that triggers an HLS job restart.
- **Jellyfin specifics:** HLS video transcode seek clocks, fMP4 init data on restarts, and restart/deletion behaviour on
  long titles.
- **Pre-roll signalling:** whether hosts want an explicit "decode-only" marker on pre-roll packets before `target_us`.

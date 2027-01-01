# C interface (`huitzil-capi`)

The engine's C interface (ABI 1.21) includes a shared library, a static library and one hand-written header,
[huitzil.h](../crates/huitzil-capi/include/huitzil.h). It covers files on disk and [on the network](#files-from-the-network), [HLS](capi-hls.md), [sound decoders](#sound-decoders) and [subtitle drawing](#subtitle-drawing).
Link with `-lhuitzil` on Unix (`libhuitzil.so` or `libhuitzil.a` on Linux). The Windows DLL is `huitzil.dll`.
To ship it, [build the small library](#a-small-library).

The header is the reference for layouts and numbers. This page explains the contracts and the reasons for them. The
[rules](rules/capi.md) list each behaviour with its test, and the [architecture](architecture.md) describes the parts behind the interface.

## Principles

1. **The engine's own semantics, not FFmpeg's.** There are no FFmpeg codec names, flags or channel values in the ABI. A host that
   needs them maps them itself.
2. **One convention each:**
   - **Times:** packets carry ticks of their track's time base. Container times (duration, seek, chapters) are microseconds.
   - **Unknown:** an unknown time or duration is `INT64_MIN`, an unknown size is `UINT64_MAX`, and an absent buffer is `NULL` with size 0.
   - **Widths:** sizes and offsets are 64-bit.
3. **Versioned growth.**
   - Except for the fixed pairs `huitzil_header` and `huitzil_bytes`, every struct starts with `uint32_t struct_size` and, except for `huitzil_config`, ends in reserved zero words.
   - The library reads and writes only the bytes it knows. New fields use reserved words or are appended.
   - `huitzil_abi_version()` returns the major version in the high 16 bits and the minor in the low 16. The major changes only on a break,
     the minor on an added export or field. `huitzil_has_capability(name)` answers feature questions such as `hls`.
4. **Explicit work.** With host I/O only open, read, seek, resume and the attachment read touch I/O. Queries after open never read ahead. The engine never
   decodes to learn parameters, and it decodes sound only through a decoder that the host opens.
5. **Made for constrained devices.**
   - **Threads:** only the network reader starts threads. It can read ahead while the app plays.
   - **Memory:** it stays bounded by the engine's default `Limits`. The interface has no setting for them.
   - **Copies:** payloads go into memory the host allocated, which can be the decoder's input buffer.
     The [architecture](architecture.md#the-byte-source) says why that matters.

## Objects and calls

Most calls return an `int32_t` status code, where 0 and above mean success.

| Call | What it does |
|---|---|
| `huitzil_abi_version`, `huitzil_has_capability` | Version and capability queries. No handle needed |
| `huitzil_probe(bytes, len, size, out_format)` | Detects the format from the first bytes, without a handle |
| `huitzil_open(io, alloc, config, out_handle)` | Opens with an automatic format or a forced one (`config.format`). Reads text sidecars in full and headers for other formats. Releases allocations on failure |
| `huitzil_format_info(h, out)` | Format id, duration in µs, track/chapter/attachment counts, seekable |
| `huitzil_track_info(h, index, out)` | One track (see "Track description") |
| `huitzil_set_track_enabled(h, index, on)` | Whether packets of this track are delivered, from the current place on. MKV and seekable MP4 files jump over those of a disabled track. In other formats, and for the first video track of an MKV (or its first track, without video), they are read, dropped and counted |
| `huitzil_read_packet(h, out)` | Next packet, or `HUITZIL_END` |
| `huitzil_packet_free(h, packet)` | Frees a packet or attachment from the engine's own heap |
| `huitzil_deliver_earlier_subtitles(h, tracks, count)` | Before a Matroska seek, select track indices to get subtitles that began before the landing. They follow the first video packet with their original times. Pass NULL and zero to switch it off. An invalid index leaves the selection unchanged. Other formats and HLS ignore a valid selection. Capability `earlier_subtitles` is always present since ABI 1.14 (65550) |
| `huitzil_seek(h, time_us, flags, out)` | `time_us` is on the packet clock: for MPEG-TS, add the stream's start time to a position counted from zero. `HUITZIL_OK` with the landing time, or `HUITZIL_NEEDS_REOPEN` with the time to reopen at (forward-only source) |
| `huitzil_resume(h, io, timeline, start_us)` | Continues on a reopened source: `HUITZIL_CONTINUES` (same timeline) or `HUITZIL_STARTS_AT` (`start_us`) |
| `huitzil_interrupt(h)` | **Callable from any thread.** Sets the abort flag. The running call returns `HUITZIL_E_ABORTED` at its next check |
| `huitzil_clear_interrupt(h)` | Re-arms the handle after an interrupt |
| `huitzil_chapter_info`, `huitzil_attachment_info`, `huitzil_read_attachment` | Chapters (Matroska), and attachments (Matroska, fonts in ASS files) read on demand into allocator memory |
| `huitzil_take_diagnostics(h, buf, cap, out_count)` | Rule IDs (static strings, for example `MKV-D36`), byte offset and track, oldest first. Up to 1024 wait to be taken |
| `huitzil_counters(h, out)` | Fixed counters: reads, bytes read, direct and copied packet bytes at delivery, resyncs, packets of disabled tracks that were read anyway |
| `huitzil_state(h)` | `HUITZIL_OK`, or `HUITZIL_E_INTERNAL` on a poisoned handle, so a caller can tell a panic from bad data |
| `huitzil_destroy(h)` | Accepts NULL and poisoned handles. Releases every allocator buffer still held |

The calls for HLS are in [capi-hls.md](capi-hls.md). `huitzil_ass_font_names` is described [below](#ass-and-ssa), and so are the `huitzil_audio_` calls [for sound](#sound-decoders) and the `huitzil_converter_` calls [for your output](#sound-for-your-output).

## Status codes

- **Success:** `HUITZIL_OK` 0, `HUITZIL_END` 1 (packet read only), `HUITZIL_NEEDS_REOPEN` 2 (seek only).
- **Errors:**

| Code | Meaning |
|---|---|
| `HUITZIL_E_ARG` | Null pointer, struct too small, or index out of range |
| `HUITZIL_E_DATA` | Malformed input. After a packet read, the next call goes on at the next place it recognises |
| `HUITZIL_E_IO` | A callback or a network request failed |
| `HUITZIL_E_UNSUPPORTED` | Not handled, for example an unknown format or encrypted HLS |
| `HUITZIL_E_NOMEM` | The allocator returned NULL or the opening thread could not start |
| `HUITZIL_E_LIMIT` | A size above one of the `Limits`, a short buffer in `huitzil_ass_font_names` or `huitzil_client_save`, or a full queue in `huitzil_subtitles_push` |
| `HUITZIL_E_ABORTED` | An interrupt, an abort callback or a closed download stopped the call |
| `HUITZIL_E_NOT_CONTINUATION` | `huitzil_resume` got a stream that doesn't match, an HLS stream restarted, or its tracks changed |
| `HUITZIL_E_NOT_READY` | A growing HLS playlist needs more segments or the wait for a download timed out. Retry later |
| `HUITZIL_E_BEHIND_WINDOW` | Playback fell behind a live list. [Get the window and seek](capi-hls.md#live-lists) |
| `HUITZIL_E_NO_MEDIA` | An ended HLS list had only runs without a map and without a byte |
| `HUITZIL_E_INTERNAL` | A caught panic. The handle is now poisoned, and every later call except interrupt and destroy returns this code |

On errors outputs stay unchanged, with six exceptions. `huitzil_read_packet` clears the side data pointer and count, `huitzil_audio_decode`,
`huitzil_converter_run` and `huitzil_converter_finish` clear the samples, `huitzil_subtitles_draw` clears the image pointer and count, and `huitzil_ass_font_names` and `huitzil_client_save` still report the size they need.

## I/O descriptor

The descriptor holds `struct_size`, `flags` (`HUITZIL_IO_SEEKABLE`), `size` (`UINT64_MAX` if unknown), `opaque`, and
these callbacks:

- `read_at(opaque, offset, buf, len) -> int64_t`
  - It returns the number of bytes read, 0 at the end, or a negative value on error.
  - Short reads are allowed.
  - On a forward-only source the engine never asks for an offset below its last read end.
- `abort(opaque) -> int32_t`, optional. Nonzero stops the call. It is polled before every read and before each packet.
- `hint(opaque, const huitzil_hint*)`, optional. It carries the engine's transport hints: will-read, index-at,
  seek-target, sequential, keep and landing. Hosts must ignore unknown hint kinds. For `HUITZIL_KEEP` (5, priority 0),
  the host may load the range behind all other work and keep it while the source is open.
- `resident(opaque, offset, len) -> int32_t`, optional. Return nonzero if the range can be read without waiting.
  NULL means unknown and counts as yes. A zero result postpones background index reads only.

ABI 1.12 (65548) adds `HUITZIL_LANDING` (6, priority 0). Reading resumes at `offset` for `len` bytes
once the announced index bytes arrive. Earlier hints still apply. A matching `HUITZIL_WILL_READ` follows.
Check `huitzil_has_capability("landing")`.

ABI 1.11 (65547) adds Keep and resident. Check `huitzil_has_capability("resident")`. The callback uses the first
reserved word at offset 48 on 64-bit hosts, keeping `huitzil_io` at 80 bytes.

The descriptor is copied at open and on successful resume. Its opaque pointer must stay valid until destroy, or until
`huitzil_resume` replaces it.

A read callback that is already blocked can't be broken by the library. `huitzil_interrupt` makes the next check
return, so how quickly a blocked call returns depends on the host's transport.

## Allocator descriptor

The descriptor holds `struct_size`, `opaque`, and these callbacks:

- `alloc(opaque, size, align, out_token) -> void*`
  - The returned memory must hold `size + config.padding` bytes, aligned to `align`. The defaults are 64 bytes of padding,
    which decoders such as FFmpeg's expect after their input, and 64-byte alignment. Set `HUITZIL_NO_PADDING` with zero padding to opt out.
  - The library writes the payload and zeroes the padding.
- `release(opaque, token)`. The library calls it only for memory it allocated but never handed out: an error
  partway through, a seek, a disabled track, or packets still queued at destroy.

A packet carries `data` and `token`. From then on the caller owns them. The token is whatever the host needs to find
its buffer again. A host that uses FFmpeg can for example allocate an `AVBufferRef`, return its data pointer and use the reference as the token.

`alloc = NULL` selects an engine heap allocator, freed with `huitzil_packet_free(h, packet)`.

Normal delivery transfers ownership of a host buffer without copying it. Inside the engine such a buffer is a `PacketBuf` that holds a
`HostBuffer`, so `huitzil-core` needs no `unsafe` code for it. `bytes_direct` in `huitzil_counters` counts packets delivered this way.

## Track description

`huitzil_track_info` copies a snapshot. For MP4 and Matroska/WebM, call it again after the first AVC or HEVC
keyframe on each video track if you need colour, range, mastering display or content light. The first
keyframe can fill missing fields even after an initial seek. Earlier copies stay unchanged and their
borrowed pointers remain valid until destroy. Use the same single-caller rule as for packet reads.

- `kind`: video, audio, subtitle or other.
- `codec`: the engine's own stable number, append-only, for each `CodecId`. Unknown codecs come as
  `HUITZIL_CODEC_UNKNOWN` plus their FourCC, with no name strings to compare.
- `time_base`: numerator and denominator.
- `duration` in ticks, and `language`, a NUL-terminated string owned by the handle.
- `name`, and flag bits: default, forced, hearing-impaired, visually-impaired, original, commentary.
- `codec_delay` and `seek_preroll` in ns.
- `extradata`, owned by the handle until destroy, and **`bitstream`**: `HUITZIL_ANNEX_B`, `HUITZIL_LENGTH_PREFIXED_1`, `_2` or `_4`,
  or `HUITZIL_NONE`. Callers don't have to guess the framing.
- **Video**:
  - width, height, frame rate, sample aspect ratio, field order and rotation
  - colour (CICP), mastering display and content light level. `HUITZIL_COLOR` can include unspecified codes (2), even for all three
    components. Check `HUITZIL_FULL_RANGE` separately. `mastering_xy` holds x/y pairs for red, green, blue and white
  - each with a validity bit.
- **Audio**: sample rate, channels, bits per sample and profile (DTS, TrueHD, Atmos and so on), each with a
  validity bit.
- **Track side data**: a list of typed entries `{type, data, size}`, the Dolby Vision configuration record
  as raw bytes plus profile, level, layer flags and compatibility, followed by the Matroska BlockAddition mappings.
  Without entries the list is `NULL` with count zero.

## Packet

- `track` index, `pts` and `dts` in track ticks (`INT64_MIN` if unknown), `duration` in ticks (`INT64_MIN` if
  unknown), and the byte position `pos` (`UINT64_MAX` if unknown).
- `flags`: `HUITZIL_KEY` and `HUITZIL_CORRUPT` (resync or continuity gap before this packet). `HUITZIL_DISCARD` is reserved.
- `data`, `size` and `token`, as described under "Allocator descriptor".
- `trim_start` and `trim_end` in samples per channel (codec delay, discard padding, Opus pre-skip). They count at the rate of the decoded sound, which can differ from `sample_rate` of the track: for HE-AAC
  that can be half as high.
- **Packet side data**: a list of typed entries, valid through packet free until read, seek, resume or destroy: Matroska
  BlockAdditional with its ID and the track's mapping, HDR10+ T.35 payloads, WebVTT settings and identifiers, and
  `HUITZIL_NEW_EXTRADATA` for [HLS decoder updates](capi-hls.md#decoder-configuration).

## Threading

- **Single caller:** a film, decoder or subtitle handle is used by one thread at a time. Separate handles are independent.
- **Exception:** `huitzil_interrupt` is safe from any thread. It sets an atomic flag and interrupts a pending network read without touching parser state.
- **Callbacks** (read, abort, hint, resident, alloc, release) run only on the thread that is inside a library call.
- **Destroy** must not race a running call. The host serialises it, for example with a mutex, and calls `huitzil_interrupt` first
  for a quick close.

## Checks

- **Panics and pointers:** every export catches panics. Pointers, lengths and `struct_size` are checked before use as far as C allows.
- **Layout:** a C test program checks struct sizes and offsets at compile time, then opens, reads and seeks through the library.
- **Fuzzing:** the `capi` fuzz target drives the exported functions with short reads, forward-only sources, interrupts, sound decoders, subtitle drawing and closed captions.

## Standalone subtitles

`HUITZIL_FORMAT_SRT` and `HUITZIL_FORMAT_WEBVTT` each expose one subtitle track in milliseconds.
Automatic detection and the capability names `srt` and `webvtt` work for small files too.
`text_code_page` in `huitzil_config` (since ABI 1.2) names the encoding of SRT files that are not Unicode.
Supported are 1252, 1251, 932, 936, 949, 950 and 65001, and zero selects 1252. Other values return `HUITZIL_E_UNSUPPORTED` for SRT. A Unicode byte order
mark or valid UTF-8 takes precedence. WebVTT ignores the fallback.

Open reads up to 16 MiB and retains up to 200,000 cues. Even on forward-only I/O,
`huitzil_seek` returns `HUITZIL_OK` with the requested display time. The following packets
include all cues ending after that time, with their original timestamps. See the
[subtitle rules](rules/subtitles.md) for payload and diagnostic details.

### ASS and SSA

The default `ass` feature (since ABI 1.3) adds capability `ass` and `HUITZIL_FORMAT_ASS` (11) for both
versions. The SRT code page, limits and seek rules above apply. Read embedded
fonts through the attachment calls, even on forward-only input. Open lists
decoded sizes and the attachment read decodes the selected font.

`huitzil_ass_font_names(data, len, kind, out, cap, needed)` accepts UTF-8 track
extradata (kind 0) or a Matroska-format ASS packet (kind 1) from either source.
It needs no handle. Pass a writable `needed` and separate input and output
buffers. The result is a sequence of NUL-terminated UTF-8 names with no extra
terminator. A size query with NULL output and zero capacity returns
`HUITZIL_E_LIMIT` for nonempty results and `HUITZIL_OK` for zero names. A short buffer
stays untouched. Allocate the reported byte count and retry. Without the
feature the function returns `HUITZIL_E_UNSUPPORTED` and reports zero bytes.

### Standalone SUP

The default `sup` feature (since ABI 1.4) adds capability `sup` and format `HUITZIL_FORMAT_SUP` (12).
Open a separate handle for the streamed PGS subtitle track. Each packet carries one
Matroska-compatible display set with a 90 kHz composition timestamp and unknown duration.
A set remains visible until the next one. On seek, decode from the returned landing
time through the target to reconstruct the display. Forward-only or unknown-size
sources return `HUITZIL_NEEDS_REOPEN`. A known-size seekable source permits one additional
tail read of up to 64 KiB at open to estimate duration from the last composition.

## Host-fetched HLS

The default `hls` feature enables capability `hls` and playlist detection as `HUITZIL_FORMAT_HLS` (13). `huitzil_open_hls` opens a stream
whose playlists and segments the host fetches. `huitzil_open` rejects playlists, because it has no way to fetch segments. Without the
feature all HLS exports return `HUITZIL_E_UNSUPPORTED`. [HLS in the C interface](capi-hls.md) has the callback rules, seeking and growing lists.

## Files from the network

ABI 1.16 (65552) adds the fast reader. Check `huitzil_has_capability("http")`. The Cargo feature `http` includes HTTPS and HTTP/2.
The default feature `http3` includes both and adds HTTP/3. The capabilities are `http`, `http2` and `http3`.
Without `http` these calls return `HUITZIL_E_UNSUPPORTED`, except that resident returns zero and hint does nothing.

[network.c](../crates/huitzil-capi/examples/network.c) opens a film, lists the tracks and reads a few seconds of packets.
It takes an address, optionally followed by the time in seconds. Put any `-H "Name: value"` options first.

1. Call `huitzil_client_open(NULL, &client)` once for the app. Sharing the client across films lets it reuse connections and
   remember how servers behave. Call `huitzil_client_network_changed(client)` after a change of network or a wake from standby.
2. Set `struct_size` and `url` in a zeroed `huitzil_http_request`. Call `huitzil_http_start(client, &request, &file)` for each
   address. It copies the UTF-8 strings and starts opening on another thread. It accepts HTTP and HTTPS. Set `proxy` if needed.
   The reader sends no User-Agent of its own. Set it and other headers in `headers` and `header_count`. They belong to the
   original server. Only User-Agent follows a redirect to another origin.
3. Call `huitzil_open_http(file, allocator, config, &film)`. It waits for the download to open, then works like `huitzil_open`.
   Read, seek, free packets and destroy the film as usual. Open the same download again for another cursor. A server that
   ignores ranges gives forward-only input. A single file needs a length. An HLS playlist can arrive without one.
4. Call `huitzil_http_destroy(file)` and eventually `huitzil_client_destroy(client)`. Both accept NULL. An open film keeps the
   download alive and a download keeps the connections it needs. This also works if the app destroys the client first.

**HLS over HTTP.** Check `huitzil_has_capability("http_hls")`, available with both `http` and `hls`.
Set the request's `format` to `HUITZIL_FORMAT_HLS` for a known playlist. With AUTO a path ending in `.m3u8`
(any case, ignoring the query) also starts with a plain GET. Both require `#EXTM3U` at the start.
For other AUTO addresses the reader checks the beginning of small files and tries a plain GET if the
length is missing. Recognizing a playlist this way costs another round trip. An explicit file format skips detection.

Ready means the media playlist is loaded, including selection of a single variant from a master.
Each `huitzil_open_http` starts its own film from this list. Pass AUTO or HLS in the film config.
The [HLS start hint, seek tolerance and list information](capi-hls.md) work as for callback playback.
A growing list can return `HUITZIL_E_NOT_READY`. Try again later. The reader limits reloads to once per
target duration, or half that after an unchanged list. Opening an empty or rolling list again uses the latest snapshot and refreshes it when due.
See [Live lists](capi-hls.md#live-lists) for the window, pause and recovery calls. HTTP follows a separate sound playlist
automatically with `hls_separate_audio` (ABI 1.18). Each list has its own reload deadline and redirect history.
Encryption and multiple qualities remain unsupported. Use `huitzil_seek` on the film. It cannot use `huitzil_resume`.

Playlist and segment requests to an https address share one HTTP/2 or HTTP/3 connection if the server and the client allow
it ([HTTP-D107](rules/transport-http.md)), and otherwise reuse the client's HTTP/1.1 connections. HTTP/3 has to be fast enough for that: HTTP/2 goes first on a server that isn't known yet, and a segment that HTTP/3 brings too slowly goes on over HTTP/2 ([HTTP-D119](rules/transport-http.md)). So does a list where HTTP/3 can't bring two answers at once ([HTTP-D120](rules/transport-http.md)). Of the HTTP/1.1 connections, two stay idle while a film plays, so that a skip finds them open ([HTTP-D117](rules/transport-http.md)). If a segment holds its sound behind all its pictures, as FFmpeg writes them, that sound is fetched beside the segment with a range request, at the start and after a skip ([HLS-D52](rules/hls.md)). Relative addresses use the final location after redirects. User-Agent follows every request.
Other app headers and login stay with the original origin, including a same-host HTTPS upgrade under
[HTTP-D50](rules/transport-http.md). Once a foreign server chooses an address, its redirects and playlist
references cannot restore these headers or login, even on a return to the original server. A live or growing list is asked for
at the address of its first answer, and that address gets the same headers every time, also after a reload that led to another server. If that server's list names addresses at the original one, the files of this list go without them from then on.
One login covers simultaneous refusals. The next request uses any replacement headers.
Each film can load two segments at once, so budget up to twice the configured read-ahead per film.
Download counters include the playlists and all films. Size stays `UINT64_MAX`. There is no single file
to read, so `huitzil_http_read_at` returns `HUITZIL_E_UNSUPPORTED`, resident returns zero and hint does nothing.

To remember HTTP/3 servers, call `huitzil_client_save(client, NULL, 0, &needed)` after a film and when the app goes into
the background. On `HUITZIL_E_LIMIT`, allocate `needed` bytes and try again. A short buffer stays untouched. Keep the
result private because it contains server names. Call `huitzil_client_restore(client, data, len)` just after
`huitzil_client_open`. On `HUITZIL_E_DATA` the client is unchanged. Delete the damaged or outdated block and carry on.
With HTTP but without HTTP/3, save writes an empty list and restore only checks the bytes.

For a film that starts in the middle, set `HUITZIL_HTTP_RESUMES` in the request flags and give the expected `format` if known.
For MP4 the reader then asks for more of the start. Other formats load as usual. This only changes what loads
first. The actual start time and `HUITZIL_START_HINT` still go in `huitzil_config`. Seek after opening.

**Settings.** Pass a `huitzil_client_config` to choose timeouts for connecting and for a stalled read (10 and 20 seconds).
`HUITZIL_NO_HTTP3` disables HTTP/3. `HUITZIL_NO_HTTP2` disables both. Supply `roots` and `root_count` to replace Mozilla's
list with copies of DER certificates. If the list rejects a server, the optional `accept_certificate` callback gets the
host name and the DER chain, server first. It must check the name and the whole chain itself before returning nonzero.
Android's network security settings and Apple's App Transport Security rules for plain HTTP do not apply to these sockets.
Check the app's policy before allowing plain HTTP.

The request allows 15 seconds of retries while opening and 120 seconds afterwards (`open_retry_ms`, `retry_ms`).
Budget the read-ahead size plus up to 16 MiB per download for the fast reader. Set `buffer_bytes` at start or call
`huitzil_http_set_buffer(file, bytes)` later. Zero selects 16 MiB and the maximum is 256 MiB. The other 16 MiB hold what was read already, so that a
short skip back needs no network. A device with little memory can lower them to as little as 1 MiB with `history_bytes`. 4 MiB is a good value there: ten seconds
back then costs about one or two round trips.

**Threads and login.** Client and download calls can run concurrently. Serialize each destroy with the app's other calls on that
object. Both callbacks run on library threads, possibly before start returns. A Java host must attach the thread first.
Keep the callback data alive until destroy returns. Destroy waits for running callbacks and prevents later ones, even for
films that keep playing. Neither callback may close or destroy an object.

On a 401 the optional `login(opaque, file)` callback should notify the app and return promptly. Call
`huitzil_http_set_headers(file, headers, count)` with the whole new set, even if unchanged. This call is also allowed inside
`login` if the headers are already available. The request waits up to `login_timeout_ms` (default 15 seconds).
Without the callback a 401 ends the request.

Call `huitzil_http_close(file)` from any thread to stop opening and all reads. It can be repeated and does not wait for
callbacks. Use `huitzil_interrupt(film)` to stop just one film's read. Call `huitzil_clear_interrupt(film)` to continue.

**Waiting and errors.** An optional `huitzil_http_wait(file, timeout_ms)` returns `HUITZIL_OK` when ready,
`HUITZIL_E_NOT_READY` on timeout, `HUITZIL_E_IO` on network failure and `HUITZIL_E_ABORTED` on close.
For playlists it also reports format, support, allocation and size errors directly. Only transport failures set
the network error and HTTP status fields.
`huitzil_http_get_info(file, &info)` never waits for a read. It reports connecting, ready, failed to open or closed.
Size is `UINT64_MAX` until known. Check `error` and `http_status` for the opening failure or last failed read.
A successful read clears them. Closing and interrupting leave them alone. The counters cover all cursors and include
received and buffered bytes, requests, reconnects, retries, reads that waited, total and longest wait and download time.
Times are in microseconds.

With your own demuxer, use `huitzil_http_read_at`, `huitzil_http_resident` and `huitzil_http_hint` as the corresponding
`huitzil_io` callbacks with the download as `opaque`. Keep it alive until the last callback returns. A read waits for open
and returns a byte count, zero at the end or a negative status. Hints and residency checks never wait for data.

## Sound decoders

The default `audio` feature (since ABI 1.13) adds capability `audio` and decoders for PCM, FLAC, ALAC, MP1, MP2, MP3, Vorbis and Opus.
[sound.c](../crates/huitzil-capi/examples/sound.c) is a small complete program. Without the feature the calls return `HUITZIL_E_UNSUPPORTED`.

| Call | What it does |
|---|---|
| `huitzil_audio_open(track, codec, out)` | Makes a decoder for a track. `codec` is a decoder of the host's own, or NULL. `HUITZIL_E_UNSUPPORTED` if none takes the track |
| `huitzil_audio_info(a, out)` | Sample rate, channels, speaker mask and the name of the decoder in use. Before the first packet this is what the track says, afterwards what the sound really is |
| `huitzil_audio_decode(a, packet, out)` | The samples of one packet |
| `huitzil_audio_reset(a)` | Forgets the packets so far. Call it after every seek |
| `huitzil_audio_destroy(a)` | Accepts NULL |

- **Independent of the demuxer:** a decoder needs only a `huitzil_track` and its packets, so they can also come from another demuxer.
- **Samples** are 32-bit floats, interleaved in the channel order of WAVE files. Full scale is 1, and sound from lossy formats can go beyond it: limit it before you convert to integers.
  They live until the next call on the decoder.
- **Cuts are done:** `trim_start` and `trim_end` of the packets are already applied. `cut_start` says how many samples per channel are missing at the front, so the first one is that much later than `pts`.
  A packet can have no samples at all.
- **Damage:** on `HUITZIL_E_DATA` play silence for as long as the packet lasts, less its `trim_start`, and go on with the next one.
- **Format changes:** `format_changed` comes with the first samples that have another sample rate, channel count or speaker mask than the last ones. For the very first samples the comparison is with
  what `huitzil_audio_info` said before. If you wait for the first samples before you set up the output, you don't need the flag for that.
- **New settings:** a `HUITZIL_NEW_EXTRADATA` entry changes the settings from its packet on. The demuxer sends it once. If you drop packets without decoding them, for example what is queued at a
  seek, keep the last such entry and add it to the next packet you decode. `HUITZIL_E_UNSUPPORTED` and `HUITZIL_E_NOMEM` mean that no decoder could be made for the new settings. The next packet tries again.

**On another thread:** decoding may run on another thread than reading. Then copy side data before you pass the packet on, because it is only valid until the next read. `huitzil_packet_free` is a call
on the demuxer handle, so it must not run at the same time as a read. With your own allocator there is nothing to give back.

**Settings:** the demuxers of the engine fill in `extradata` as the decoders need it. If your packets come from elsewhere, it has to hold this:

| Format | `extradata` | One packet |
|---|---|---|
| Vorbis | The three headers with Xiph lacing, as in Matroska | One audio packet |
| Opus | `OpusHead` as in Ogg and Matroska, or the content of `dOps` from MP4. Can be missing for one and two channels. The pre-skip in it is not applied: put it into `trim_start` | One packet, also with several streams |
| FLAC | STREAMINFO, bare, behind the signature or as in `dfLa` | One frame |
| ALAC | The 24 bytes of `ALACSpecificConfig`, bare or in its atoms | One packet |
| MP1, MP2, MP3, PCM | Nothing. PCM needs `bits_per_sample`, `pcm_float` and `pcm_big_endian` | One frame, for PCM whole samples for all channels |

### Your own decoder

`huitzil_audio_codec` connects a decoder of the host, for example the platform's decoder for AAC. The library then does the cuts and the changes of settings for it as well.

- `open` gets the track and returns `HUITZIL_E_UNSUPPORTED` for everything it doesn't want. Those tracks go to the built-in decoders. With `HUITZIL_BUILTIN_FIRST` it is only asked for what they don't take.
  For AAC the track has the AudioSpecificConfig in `extradata`. Without it the packets start with ADTS headers.
- `decode` gets one packet and points to all its samples. The library copies them.
- `reset`, which is optional, follows a seek. Every successful `open` gets one `close`.

**Not yet:** decoders that hand out the samples of a packet one or more calls later. Many platform decoders do. Their cuts would hit the wrong samples and the end of the film would be missing, so use those directly for now.

### Licences

Some decoders are translations of code under other licences: ALAC (Apache-2.0) and Opus (BSD-3-Clause) ask you to pass on their notices with your app. They are in [LICENSES](../LICENSES), and
[provenance.md](provenance.md) says which files they are about. MP1, MP2 and MP3 come from code in the public domain (CC0-1.0).

## Sound for your output

The default `convert` feature (since ABI 1.20) adds capability `convert`: decoded sound goes in, and 32-bit floats for the speakers and the sample rate of your output come out.
It works behind any decoder, also one of your own, and has nothing to do with the handles above. Without the feature the calls return `HUITZIL_E_UNSUPPORTED`.

| Call | What it does |
|---|---|
| `huitzil_converter_open(config, out)` | Makes a converter for one output: rate, 1 to 8 channels and their speaker mask |
| `huitzil_converter_run(c, sound, out)` | Converts one packet of samples |
| `huitzil_converter_finish(c, out)` | The rest at the end of the sound, a few milliseconds if the rate changes |
| `huitzil_converter_set_matrix(c, from, factors, count)` | Factors of your own instead of those of the standards |
| `huitzil_converter_reset(c)` | Forgets what is still inside. Call it after every seek or gap |
| `huitzil_converter_destroy(c)` | Accepts NULL |

```c
huitzil_convert_config config = {.struct_size = sizeof config, .sample_rate = 48000, .channels = 2};
huitzil_converter *converter;
huitzil_converter_open(&config, &converter);
/* for the samples s of each packet, which begin at the time t: */
huitzil_raw_samples raw = {.struct_size = sizeof raw, .sample_rate = s.sample_rate, .channels = s.channels, .layout = s.layout,
                           .form = HUITZIL_F32, .data = s.data, .frames = s.frames};
huitzil_converted ready = {.struct_size = sizeof ready};
if (huitzil_converter_run(converter, &raw, &ready) == HUITZIL_OK && ready.frames)
    play(ready.data, ready.frames, t - ready.early_ns / 1e9);
```

- **What goes in:** unsigned 8-bit, signed 16 and 32-bit integers, 32 and 64-bit floats, interleaved in `data` or one block per channel in `planes`. Any rate up to 768 kHz that is less than 256 times that of the output, and the other way round.
- **Time:** a change of rate works in blocks, so a call can give nothing, and the next one more than went in. `early_ns` says how much earlier than the first sample of the call the first one that comes out belongs. From `huitzil_converter_finish` it counts from the end of the sound, because nothing goes in there.
  Altogether there are exactly as many samples as the two rates say, and the cuts between packets make no difference.
- **Fewer speakers:** the factors are those of ITU-R BS.775 and ETSI TS 103 190-1, for example 1 for left, 0.7071 for the centre and 0.7071 for the left surround from 5.1 to stereo. The bass channel is left
  out unless you set `bass`. Then everything is turned down together so far that mixing can't go beyond full scale, by 7.7 dB in this example. With `HUITZIL_MAY_EXCEED` it stays at full level, for an app that has a limiter or turns the volume down itself.
- **Above full scale:** a change of rate can go a little beyond full scale with loud sound, because the new samples lie between the old ones. If your output takes integers, limit or clamp the samples first.
- **More speakers:** channels go straight through and nothing is made up. The surround channels of 5.1 play on the side speakers of 7.1.
- **Changes in the middle:** just pass on the new format. The rest of the old sound comes out first. Factors of your own for the new format can be set before that and don't change the rest.

The [rules](rules/audio-convert.md) have every factor and the numbers for the quality.

## Subtitle drawing

ABI 1.14 (65550) adds the default feature and capability `subtitles`. Without it the calls below return `HUITZIL_E_UNSUPPORTED`.
The demuxer call `huitzil_deliver_earlier_subtitles` works in either build.
[subtitles.c](../crates/huitzil-capi/examples/subtitles.c) saves an image subtitle from a film or a standalone SUP file as a transparent PAM image.

| Call | What it does |
|---|---|
| `huitzil_text_style_default(out)` | Fills in the default style. Its font name is a static string |
| `huitzil_subtitles_open(track, renderer, style, out)` | Opens one track. NULL style selects the defaults |
| `huitzil_subtitles_push(h, packet)` | Copies a packet to show when its time comes |
| `huitzil_subtitles_draw(h, time_us, width, height, out)` | All images at this time on the packet clock, for the given width and height of the film on screen in pixels |
| `huitzil_subtitles_reset(h)` | Forgets the packets and clears the picture. Call after each seek |
| `huitzil_subtitles_destroy(h)` | Closes the renderer and releases the images. Accepts NULL |

The track can come from another demuxer. Only `codec`, `tb_num`, `tb_den` and `extradata` count. PGS, DVB and DVD need no renderer.
SRT, WebVTT and ASS need one or open returns `HUITZIL_E_UNSUPPORTED`. For now ASS keeps only the words, without styles or effects.

Push packets ahead of playback. Pass `data`, `size`, `pts` and `duration` in track ticks, and any `HUITZIL_BLOCK_ADDITIONAL` entries
(WebVTT settings have id 1). A missing `pts` gives `HUITZIL_E_DATA`. A duration of zero or less is unknown.
On `HUITZIL_E_LIMIT` the queue is full. Draw to make room and retry the same packet.
Before a Matroska seek call `huitzil_deliver_earlier_subtitles` with the track indices you want. Keep the packets with times
before the landing that follow the first picture. A line may still be on screen at the target.

Draw at increasing times. The picture and pixels last until the next call on this subtitle handle.
A change of placement also sets `changed` while images are visible. Even when `changed` is zero you get the full list, from bottom to top. With no images the pointer is NULL and the count is zero.
On error clear the display until the next picture. `next_change_us` says when to draw again if no packet comes first.
`INT64_MIN` means there is no known change.

Scale the canvas to the rectangle in `place` (left, top, width, height from the upper left of the film).
Images can extend beyond it. Rows are packed from top to bottom. `HUITZIL_RGBA` has four bytes per pixel with RGB already
multiplied by alpha. `HUITZIL_MASK` has one byte of coverage per pixel. Multiply the alpha of its straight RGBA `color`
by coverage divided by 255. `HUITZIL_IMAGE_FORCED` marks images meant to show even with subtitles off.
Cache pixels by `id` within one handle, including across resets. Position, colour and flags can change with the same id.

### Closed captions

American films and channels often have captions in CEA-608 inside the H.264, HEVC or MPEG-2 video. No track lists them.
ABI 1.15 (65551) adds the capability `captions`, which comes with the feature `subtitles`.

| Call | What it does |
|---|---|
| `huitzil_caption_channels(track, packet, channels)` | Sets the bits `HUITZIL_CC1` to `HUITZIL_CC4` for the channels this video packet has commands for, or 0 |
| `huitzil_captions_open(track, channel, renderer, style, out)` | Opens one channel. It needs a [renderer](#text-renderer) |
| `huitzil_subtitles_end(h)` | Says that no more packets come |

Ask every video packet for its channels and collect the bits. The call reads the packet in place and costs next to nothing. A channel can first
appear late in a film. CC1 is usually English and CC3 Spanish. An HLS playlist can name them (`INSTREAM-ID`), and the language is known only there.

Some MP4 files have the captions in a track of their own too, a subtitle track with `HUITZIL_CODEC_CEA608`. The same calls work with
that track and its packets, and it is less work than looking through the video.

Of the track, `codec`, `tb_num`, `tb_den` and `bitstream` count. Another codec gives `HUITZIL_E_UNSUPPORTED`. Push every packet of
the video track in the order they come, with `dts` too, and not only those with captions. Only the few caption bytes are copied. A missing
`pts` is no error here.

Video packets come in another order than the pictures. So `next_change_us` names a caption only when no picture before it can still
come. After the last packet call `huitzil_subtitles_end`, or the last captions are never named. If you draw for every picture of the film
instead of waiting for that time, you don't need the call. `huitzil_subtitles_reset` after a seek takes it back.

### Text renderer

Open copies the callback table, style and UTF-8 font name. Set renderer flags to zero. Style lengths are fractions of picture
height from 0 to 1. Colours are straight RGBA. `HUITZIL_TEXT_BOLD` selects bold type and `HUITZIL_TEXT_BOX` a background
instead of outline and shadow.

The required `draw` callback gets a complete UTF-8 ASS v4.00+ script with a trailing NUL outside its length. Render all lines
at time zero at the given size. Return `HUITZIL_OK` with up to 4096 images and 256 MiB of pixels in total.
Keep the array and pixels until the next callback. The library copies them, skips empty images and assigns its own ids.
Any renderer error or bad image gives `HUITZIL_E_DATA`. The optional `close` runs once at destroy after a successful open,
even for a track that never used the renderer. A failed open leaves it with the caller.

## Start hints

Check the capability `start_hint` and set `HUITZIL_START_HINT` to announce in `start_time_us` where playback will start. The library can then request
the right bytes during open. The host still calls `huitzil_seek`. MP4 and Matroska take a time on the packet clock.
HLS has its own capability and [counts differently](capi-hls.md#start-hint).

## A small library

`cargo build --profile release-dist -p huitzil-capi` builds the library for shipping, in `target/release-dist`. It is optimised as a whole and
has no symbol table. For 64-bit ARM on Android it is 7.0 MB instead of 11.6 MB, or 8.1 MB for a normal release build without its symbols. In our measurements it was
also 1 to 6 % faster. It takes longer to build, so use `--release` during development. Call stacks in crash reports then have no function names from the library.

To save more, leave out what you don't need with `--no-default-features` and a list of `--features`.

## Rust hosts

Rust hosts that link the crate as a Rust library can use `huitzil::ffi` for the descriptors, constants and unsafe C calls. Enable `hls`, `audio`, `convert` and `subtitles` for
the corresponding declarations. The caller contracts in `huitzil.h` apply unchanged.

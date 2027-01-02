# C demuxer interface

Sources are the sections of the [C interface](../capi.md), the principles of the [architecture](../architecture.md#principles)
and the rules of other parts. Tests below are relative to the huitzil-capi crate.

| ID | Source | Behaviour and reason | Test |
|---|---|---|---|
| CAPI-D01 | Principles 2–3, Checks | Check the size prefix before accessing known fields. Leave outputs unchanged on errors and ignore future trailing bytes. Freeze numeric codec IDs and the 64-bit layout. | src/types.rs and tests/smoke.c |
| CAPI-D02 | I/O descriptor | Cache up to 4096 probe bytes to replay the beginning without a backward callback. Check for a format at the first read reaching 512 bytes, then after each 25% increase and at the end of probing. Accept short reads and poll abort before reads and packet iterations. Forward-only seek outside resident text tracks returns the requested reopen time. | tests/smoke.c |
| CAPI-D03 | Allocator descriptor | Initialize known payloads by copying directly, zero only the padding, and initialize read destinations before exposing Rust slices. Release undelivered host allocations on drop, including filtered tracks. Transfer delivered tokens to the host. Keep heap buffers until free or destroy. | src/storage.rs (pool_copy_initializes_payload_and_padding) and tests/smoke.c |
| CAPI-D04 | Track description, Packet | Keep an open-time track snapshot so borrowed strings and extradata stay valid. Translate IDs to indices. Use the longest known track time when container duration is unavailable. A zero packet duration represents unknown timing. | tests/smoke.c and tests/smoke.rs |
| CAPI-D05 | Status codes, Checks | Mark the handle poisoned before running an operation and clear that marker on normal return, including ordinary errors. Catch unwinding at the boundary so destroy remains usable. | src/lib.rs (panic_poisons_until_destroy) and tests/smoke.c |
| CAPI-D06 | Threading, I/O descriptor | Serialized calls project a mutable reference to the state field directly from the raw pointer. Interrupt borrows only the disjoint flag and optional network interrupter (CAPI-D39). The source and state own clones. Relaxed ordering suffices because the flag publishes no other data. Destroy must wait for every caller, including interrupt. Poll before and after callbacks. | tests/smoke.c and src/lib.rs |
| CAPI-D07 | Objects and calls, TS seek prerequisites | Resume validates the new descriptor and tracks before replacing the context. Mismatch returns −8. Refresh Matroska attachment offsets and chapters on success. Their strings expire at the next successful resume or destroy. TS requires both seekable I/O and known size. | tests/smoke.c |
| CAPI-D08 | Track description, Packet | Use one reserved word for each list pointer. Keep the Dolby Vision record in the track snapshot and expose profile, level, layer flags and compatibility when present. Absent scalar fields use 255. ABI 1.5 uses the first reserved side-data word for mapping_type. Follow DV with non-DV mappings. Keep packet BlockAdditional and HDR10+ entries on the handle through packet free until read, seek, resume or destroy. Omit disabled tracks and clear the output side-data pointer and count on delivery failure. | src/lib.rs (dolby_vision_snapshot) and tests/smoke.c |
| CAPI-D09 | Packet, counters, architecture principle 5 | Retain the first 1024 undrained events, counting recovery even if full. MKV-D36, TS-D03, MP4-D10, FLAC-D02, RAW-D03 and OGG-D01 mark recovery. These and TS-D06 mark the next packet for that track, or the next packet overall without a track. DISCARD stays reserved. Count actual callback invocations and bytes, the packets of disabled tracks that were read anyway (CAPI-D53), and delivered packet bytes by input storage at Pool::recover. Attachments do not contribute packet bytes. | tests/smoke.c |
| CAPI-D10 | Allocator descriptor, versioned growth | Keep zero-filled config compatible with 64-byte padding. Set HUITZIL_NO_PADDING in the first former reserved word and padding to zero for unpadded storage. Give zero-length heap allocations at least one byte for a valid unique token. | tests/smoke.c |
| CAPI-D11 | Standalone subtitles | ABI 1.2 consumes the reserved word at offset 32 for the SRT fallback code page. Preserve the 56-byte config and append format IDs 9 and 10. Resident tracks support seek on forward-only input. | tests/smoke.c (subtitle) and tests/smoke.rs (tiny_srt_seek) |
| CAPI-D12 | ASS and SSA, SUB-D11–17 | ABI 1.3 appends format 11. Resident ASS fonts share the attachment API. The stateless name query reports the full byte count including terminators even on HUITZIL_E_LIMIT and never writes a partial list. | tests/smoke.c (ass_subtitle) |
| CAPI-D13 | Standalone SUP, SUB-D18–26 | ABI 1.4 reserves ID 12 for SUP even when ASS is disabled. Expose the sup capability when built. Stream display sets and require seekable I/O with known size for local seeking. | tests/smoke.c (sup_subtitle) |
| CAPI-D14 | MP4-D38 | ABI 1.6 advertises start_hint. Keep config at 56 bytes and use the word at offset 40 for signed microseconds only with HUITZIL_START_HINT. Accept config prefixes through align (24 bytes) and read only complete following words. Missing time or flag means unknown. | tests/smoke.c |
| CAPI-D15 | [HLS callbacks](../capi-hls.md), D01, D06 | ABI 1.7 reserves format 13 and status −10. Require open, read_at and close. Adopt each successful stream before checking cancellation or descriptor fields. Close once on the caller thread, including unwind and destroy. Failed and unchanged opens transfer nothing. Poll before and after open and read, and require contiguous forward reads. | src/hls/tests.rs and tests/hls_smoke.c |
| CAPI-D16 | HLS-D05, D18, D24 | Bound actual playlist bytes through EOF regardless of advertised size. Copy the effective address before close and reload the final media address. Reject embedded NUL before dispatch. Keep addresses out of diagnostics. Only reloads accept unchanged. | src/hls/tests.rs and tests/hls_smoke.c |
| CAPI-D17 | HLS-D17, D21–26, CAPI-D03, D09 | Share packet delivery, recovery and counters with files. Include playlists in read totals. Leave positions unknown. Read timing from the latest list without I/O and publish duration only when ended. Seek on the packet clock and return −10 when more segments are needed. | tests/hls_smoke.c and tests/smoke.rs |
| CAPI-D18 | HLS-D28, CAPI-D14 | Advertise hls_start_hint only with HLS. Use playlist time for the hint and seek to start_us plus the hint. | tests/hls_smoke.c |
| CAPI-D19 | HLS-D29 | ABI 1.8 uses the last word at offset 48 in the 56-byte config for seek_tolerance_us. Require HUITZIL_SEEK_TOLERANCE (4) and the full word. Only HLS advertises hls_seek_tolerance. Other formats accept and ignore the flag. | tests/hls_smoke.c, tests/smoke.c |
| CAPI-D20 | HLS-D28, HLS-D29, CAPI-D06 | ABI 1.9 adds huitzil_hls_set_seek_tolerance. Advertise hls_set_seek_tolerance only with HLS. Return HUITZIL_OK without I/O, packet loss or interrupt changes. Return HUITZIL_E_ARG for NULL and HUITZIL_E_UNSUPPORTED for files or any call without HLS. | tests/hls_smoke.c, tests/smoke.c |
| CAPI-D21 | huitzil.h | Export mastering pairs in red, green, blue, white order. HUITZIL_COLOR includes code 2. HUITZIL_FULL_RANGE is independent. | tests/smoke.c |
| CAPI-D22 | HLS-D31 | Report NoMedia as HUITZIL_E_NO_MEDIA (−11). | tests/hls_smoke.c |
| CAPI-D23 | HLS-D32 | Keep the latest disabled-track update until delivery. Suppress a return to the held bytes. | hls_smoke.c (config_after_disabled) |
| CAPI-D24 | HLS-D26 | ABI 1.10 stores target duration in microseconds at offset 32 of huitzil_hls_info. | smoke.c, hls_smoke.c |
| CAPI-D25 | Rust hosts | Check unsafe huitzil::ffi signatures against private exports at compile time. | tests/ffi.rs (rust_host_hls) |
| CAPI-D26 | MP4-D43 | ABI 1.11 advertises resident. Use the first reserved word at offset 48 for the optional caller-thread callback. NULL or nonzero means ready. Send Keep as kind 5 with offset, length and priority zero. Hosts must ignore unknown kinds. | src/source.rs (resident_and_keep), tests/smoke.c |
| CAPI-D27 | HTTP-D68 | ABI 1.12 advertises landing. Send Landing as kind 6 with offset, length and priority zero before the matching WillRead. Earlier hints still apply. | src/source.rs, tests/smoke.c |
| CAPI-D28 | [Sound decoders](../capi.md#sound-decoders), [audio rules](audio.md) | ABI 1.13 advertises audio. A decoder is a handle of its own, made from a track description that may come from anywhere. Only codec, fourcc, time base, sample rate, channels, PCM fields and extradata count. Numbers that are no sound codec are unsupported. Without the feature all calls return −4. | tests/audio_smoke.c, src/audio.rs (every_sound_codec_comes_back) |
| CAPI-D29 | Packet, AUD-D03 | Copy each payload into a buffer that is kept, and take duration, cuts and NEW_EXTRADATA from the packet. An unknown duration counts as zero. The samples stay in the handle until its next call. Clear the output before decoding, so that nothing points to old samples after an error. | tests/audio_smoke.c, tests/smoke.rs (c_audio) |
| CAPI-D30 | Sound decoders | A host decoder gets packets as a struct with only data and size filled in, so that more can follow. It gets the track as the host described it, with the current extradata and without borrowed strings and side data. Its samples are copied. A null or unaligned pointer, no channels or an impossible size count as a damaged packet, other results than 0, −4 and −5 too. Close once after each successful open, also when settings change. | tests/audio_smoke.c (host_decoder) |
| CAPI-D31 | MKV-D54 | Translate all indices before changing the selection for the next seek. Zero indices clear it. Other formats accept the list and ignore it. | tests/smoke.c (earlier_subtitles), tests/ffi.rs (rust_host_hls) |
| CAPI-D32 | [Subtitle drawing](../capi.md#subtitle-drawing), IMG-D01 | ABI 1.14 advertises subtitles when built. Open a separate handle from codec, time base and settings. Copy payload, timing and BlockAdditional entries. Reject missing pts and let the host retry a full queue. Without the feature return −4. | tests/subtitles_smoke.c, src/subtitles.rs (every_subtitle_codec_comes_back) |
| CAPI-D33 | IMG-D02, IMG-D06, CAPI-D05 | Return every image until the next call, even on an unchanged draw. Clear the output list on error. Keep the last nonempty picture's allocations alive across errors and resets. Match allocations to reuse ids regardless of colour or place. | tests/subtitles_smoke.c (pgs), tests/smoke.rs (subtitles_example), src/subtitles.rs (mask_id_follows_the_allocation, panic_poisons_until_destroy) |
| CAPI-D34 | Text renderer, TXT-D03 | Copy style and renderer. Close once at destroy after successful open. Check every returned descriptor and pixel size before copying. Accept at most 4096 images and 256 MiB in total. Any callback error or bad result gives −2. | tests/subtitles_smoke.c (text) |
| CAPI-D35 | [Closed captions](../capi.md#closed-captions), CC-D03, CC-D10 | ABI 1.15 advertises captions with subtitles. Channels are bits, for the answer and for open, where exactly one must be set. Take the layout of the video data from bitstream. Read packets in place, since video packets are large and only a few bytes of them are kept. Pass on dts and a missing pts. Without the feature return −4. | tests/subtitles_smoke.c (captions) |
| CAPI-D36 | [Files from the network](../capi.md#files-from-the-network), HTTP-D54 | ABI 1.16 adds clients and downloads. Advertise http and http2 together, http3 when built. Validate the descriptors, URL and headers before starting. Copy the inputs. Without http return −4, zero for resident and nothing for hint. | tests/http_smoke.c, tests/smoke.rs (c_http) |
| CAPI-D37 | HTTP-D54, HTTP-D101 | Open on a worker and wait for its result before reading. Use the expected format only to choose the first requests, and only for a resumed MP4. HTTP-D100 is left out, because it made a film slower with a real server. Share the file open path with host I/O and give each film a view. The last owner closes the reader. Explicit close wakes all waits, even during open. | tests/http.rs (cancel_open, forward_only_and_playlist), tests/http/playback.rs (films_and_callbacks) |
| CAPI-D38 | HTTP-D55, HTTP-D67 | Only send headers to the original origin. Login may replace them directly or later. Ask for a certificate decision only after the roots reject the server. Destroy waits for running callbacks and prevents any more. | tests/http.rs (renew_headers, redirect_drops_headers, destroy_waits_for_login, no_login_after_destroy, certificates) |
| CAPI-D39 | CAPI-D06, HTTP-D95 | Interrupt the film's own view. Order interrupt and clear with one lock around both the flag and the reader operation, so that a new request cannot be lost between them. A resumed film can switch back to host I/O. | tests/http.rs (interrupt_read), tests/http/playback.rs (films_and_callbacks) |
| CAPI-D40 | HTTP-D102 | Report the state of opening, the last failure and any HTTP status separately. Read the counters without waiting for a read. Closing and interrupting do not count as failures. | tests/http.rs (opening_errors, interrupt_read, cancel_open), tests/http_smoke.c |
| CAPI-D41 | [Files from the network](../capi.md#files-from-the-network), HTTP-D84 | Save the confirmed servers in order. Check the whole block before restoring any entry. Leave expiry and performance limits to the reader. A short output buffer stays untouched. | src/http/saved/tests.rs, tests/http_smoke.c (saved), fuzz `client_saved` |
| CAPI-D42 | HLS-D24, HTTP-D103 | With http_hls, open explicit HLS and AUTO .m3u8 directly. Probe small files and lengthless responses in AUTO. Ready includes master selection. Preserve playlist errors and give each film an independent list. | tests/http/playlist.rs (recognition_and_lifetime, playlist_errors, vod_packets_and_seeks), tests/http_smoke.c |
| CAPI-D43 | HTTP-D50, HTTP-D104, HLS-D35 | Resolve references after redirects. Share login generations and keep login and all app headers except User-Agent off after a foreign hop, including through master selection. A list that came without such a hop shows its address the login again at every reload, wherever the answer before came from. A foreign answer must not choose what gets the login. If one names a segment, setup segment or key at the origin, all that this list names goes without the login from then on, also what the origin itself names later, and also if the answer was too old to be used. Other films from the same download are only concerned once the list is shared (CAPI-D47) and the shared one got such an answer. Include active and finished parts in download totals. | tests/http/playlist/auth.rs, growing_and_reload_status, a_foreign_list_cannot_choose_what_gets_the_login, each_film_trusts_the_lists_that_it_uses, once_per_part_and_parallel_init |
| CAPI-D44 | HLS-D09, HLS-D17, HLS-D52, HLS-D53, HTTP-D105, HTTP-D117, HTTP-D118, HTTP-D122, CAPI-D39 | Overlap init and media, and let the media request choose its connection first (HTTP-D105). A later segment leaves used connections idle for the next skip once 3 s of film lie before it (HTTP-D117, HLS-D51). Fetch sound that lies far behind the pictures of a segment beside it (HLS-D52). Match announcements by kind, address and range. Retry a failed announcement on demand. Cancel abandoned requests without joining, suppress announcements with four outstanding cancellations (per list, CAPI-D48). Close stays permanent through interrupt rearming. | once_per_part_and_parallel_init, first_segment_gets_the_open_connection, a_skip_finds_open_connections, the_next_film_finds_open_connections, sound_comes_while_the_segment_does_not, a_server_without_ranges_is_asked_once, tests/http/playlist/recovery.rs |
| CAPI-D45 | RFC 8216 §6.3.4, HLS-D14 | A growing list returns NotReady until a target duration since the last load began, half after an unchanged list. Report the status of a failed reload and allow a later retry. | playlist_reload_intervals, growing_and_reload_status |

### Saved servers (CAPI-D41)

All numbers are unsigned and little-endian. The four bytes `HZ3S` are followed by version 1 and a count from 0 to 64,
one byte each. Each entry starts with a one-byte length and that many host bytes (1 to 255 printable ASCII bytes,
no spaces). Next come the original and HTTP/3 ports (16 bits each), expiry (64 bits), persist flag, handshake duration
(64 bits), optional TCP speed (64 bits, bytes per second), slower film count (one byte) and optional rest expiry (64 bits).
Times are whole milliseconds, absolute times since 1970 UTC. Flags are one byte, zero or one. Each optional field starts
with such a flag and only a one is followed by the value. The last eight bytes are FNV-1a 64 over all preceding bytes.

## CAPI-D46 — Live HLS

ABI 1.17 advertises hls_live with HLS. Get the packet-clock window without I/O or interrupt changes.
Refresh checks cancellation like a read and returns OK even when unchanged. Map BehindWindow to −12 and Restarted to −8.
See hls_smoke.c (live), smoke.c, live_http_pause and live_http_status.

## CAPI-D47 — HTTP list reuse

Before opening a film from an empty or rolling list, update the saved list if due. Share the live snapshot and deadline across films.
Compare media sequence plus count to decide whether to halve the next interval. Keep each film’s playback cursor independent.
If the list answers 410 after a missing segment, report the 410.
See playlist_reload_intervals, live_empty_download_reopens, live_http_pause and live_list_gone_beats_missing_segment.

## CAPI-D48 — Separate HTTP sound

With hls_separate_audio, HTTP loads the selected sound alongside the variant. Share counters, cancellation and error reporting.
Give each list a snapshot and reload deadline. Start both with the master’s trust and follow redirects independently.
Announced requests are left out while four per list are still open.
See sound_redirect_and_callbacks, sound_gone and sound_of_a_quick_skip_is_asked_for_with_the_picture.

## CAPI-D49 — Callback opt-in

ABI 1.18 uses the first reserved word of the request for list and padding. Zero is master or picture, one is sound.
Only HUITZIL_HLS_SEPARATE_AUDIO permits the second list. Limit streams and replace hints per list.
See sound_redirect_and_callbacks and smoke.c.

## CAPI-D50 — Times and repairs in the list information

`huitzil_hls_info` ends with the four times of HLS-D46 in milliseconds, `UINT32_MAX` for a step that never came, and with two counters: the packets that were cut or rewritten and
the times that were made up. They take the place of reserved fields, so the size stays the same and an older host sees no difference.

## CAPI-D51 — What ABI 1.19 adds

The functions for subtitle files (`huitzil_subtitles_from_sup`, `huitzil_subtitles_from_vobsub`), the palette switch and CEA-708, two kinds of side data, signed 8-bit PCM and the fields of CAPI-D50.
A host built for 1.18 runs unchanged. See abi_version and smoke.c.

## CAPI-D52 — Conversion of sound

ABI 1.20 advertises `convert` when built. A converter is a handle of its own for one output, with the rules of [audio-convert.md](audio-convert.md). Read the samples in place: only numbers are asked for, so any bits will do. Refuse a missing or unaligned
pointer and a size that doesn't fit the address space with −1, and a form, number of channels, speaker or rate that can't be converted with −4. If `planes` is set, `data` doesn't count. Clear the output before converting. The samples stay in the handle until its next call.
Without the feature return −4. See convert_smoke.c.

## CAPI-D53 — Tracks that are off

In MKV and seekable MP4 files jump over the packets of disabled tracks instead of reading and dropping them. With four sound tracks and
three of them off that saves about 30 % of the instructions, and it needs no memory from the host. An MKV still reads its first video track, or its first track if it has no video (MKV-D58),
and the other formats, HLS and forward-only MP4 read everything. What is read anyway is dropped at delivery and counted.
Enabling a track again takes effect at the current place, and right after a skip to the start from its first packet. A track that comes on in the middle has no
lead-in to cut off, and brings no pictures from before the gap (MP4-D62). A resumed film keeps the selection.
See disabled_tracks.rs (the_others_stay_the_same, skips_land_at_the_same_place, a_track_can_come_on_after_a_skip_to_the_start).

## CAPI-D54 — How much stays for a skip back

ABI 1.21 takes the first reserved number of `huitzil_http_request` for `history_bytes` (HTTP-D115). Zero, which older hosts pass, means 16 MiB as
before, and more than that counts as 16 MiB. The size of the struct stays the same.
See http.rs (what_was_read_stays_as_long_as_the_host_wants).

## CAPI-D55 — A list film for Rust

`ListDownload` gives a Rust host, in practice the packet source, what `huitzil_open_http` does with a list (CAPI-D42), over a `SharedReader` of its own and
without the C descriptors around it. It differs in three points. The host can interrupt while the lists still load, because the interrupt belongs to the download and not
to the handle. Every address needs the host's consent before a request. The counters are those of the transport and count the lists and segments only.
It is not part of the C interface. See network.rs of the packet source.

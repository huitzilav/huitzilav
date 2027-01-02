# HLS Source Adapter Named Rules

Every behaviour, recovery, or design choice in `huitzil-hls` is recorded here and cited by rule ID in code.

| ID | Source | Behaviour & Rationale | Test |
|---|---|---|---|
| `HLS-D01` | RFC 8216 §4.3.1.1 | Every playlist must begin with `#EXTM3U` (after an optional UTF-8 BOM). A missing `#EXTM3U` header fails parsing with `Error::InvalidPlaylist`. | `crates/huitzil-hls/src/playlist.rs::tests::missing_extm3u_fails` |
| `HLS-D02` | RFC 8216 §4.1 | Unknown `#EXT*` tags and comment lines (`#...`) are ignored without error. Malformed non-fatal lines or attribute values emit a `Diagnostic` (`HLS-D02`) and continue where RFC 8216 allows. | `crates/huitzil-hls/src/playlist.rs::tests::unknown_tags_ignored_and_malformed_emits_diagnostic` |
| `HLS-D03` | draft-pantos-hls-rfc8216bis-22 §4.4.3.8 | `EXT-X-DEFINE` supports `NAME`/`VALUE`, `QUERYPARAM` (extracted from the playlist URI's query string), and `IMPORT` (from an optional parent multivariant playlist define map). `{$name}` references are substituted in URIs and quoted attribute strings. | `crates/huitzil-hls/src/playlist.rs::tests::define_name_queryparam_and_import` |
| `HLS-D04` | RFC 3986 §5.2 | Segment, `EXT-X-MAP`, and variant URIs are resolved against the playlist URI using RFC 3986 §5.2 reference resolution and dot-segment removal. | `crates/huitzil-hls/src/uri.rs::tests::resolve_rfc3986_cases` |
| `HLS-D05` | Own choice (credential hygiene) | Playlist and segment URIs and query strings are never included in `Error` messages or `Diagnostic` records; errors carry at most the segment sequence number. | `crates/huitzil-hls/tests/hls_tests.rs::error_messages_never_leak_uri_or_query` |
| `HLS-D06` | RFC 8216 §4.3.2.4 and own choice (which encryption) | Segments with `METHOD=AES-128` and the identity key format are decrypted, with the sequence number as IV if the tag has none (RFC 8216 §5.2). Any other `METHOD` than `NONE` and any other `KEYFORMAT` give `Error::Unsupported("encrypted HLS stream")`, at the open and when a reload brings one. The C interface opens no encrypted list at all. | `crates/huitzil-hls/tests/hls_tests.rs::{encrypted_playlist_returns_unsupported,aes128_like_the_plain_segments,aes128_goes_on_after_a_failed_skip}` |
| `HLS-D07` | Own choice (segment format sniffing) | Segment format is detected per run: `EXT-X-MAP` selects fMP4; otherwise the first bytes are sniffed for MPEG-TS (`0x47` every 188 bytes) or ISOBMFF boxes (`ftyp`/`styp`/`moov`/`moof`/`sidx`). Packed audio (ID3/ADTS) or unknown formats return `Error::Unsupported`. | `crates/huitzil-hls/tests/hls_tests.rs::parity_ts_and_fmp4_fixtures` |
| `HLS-D08` | Own choice (forward-only segment chaining) | Segments within a continuous run are chained into a single forward-only (`seekable() == false`) `ByteSource` (with the `EXT-X-MAP` init segment prepended for fMP4) and fed to `Mp4Demuxer` or `TsDemuxer`. The last complete init segment is reusable by resolved URI and byte range up to the smaller of 1 MiB and `Limits::max_box_size`. Failed or interrupted reads and lengths inconsistent with the source or range are never cached. Crossing a segment boundary opens the next segment on demand. Opening a TS run first asks for a few packets only, or a run of tiny segments would be fetched up to 64 KiB before the first one is looked at. | `crates/huitzil-hls/tests/hls_tests.rs::parity_ts_and_fmp4_fixtures`, `live/tiny.rs::skips_ask_only_for_segments_they_need` |
| `HLS-D09` | Own choice (bounded look-ahead) | At most one segment ahead of the active segment is announced via `SegmentFetcher::upcoming` when the current segment is opened. An uncached init may announce the run’s first requested media segment before reading the init. During the open and during seeks, including step-backs, further segments are opened on demand and the successor of the active segment is announced only afterwards, so that it doesn't compete for bandwidth. The C interface's own network code sends that request only when the active segment is nearly here (HLS-D53). Older hints are superseded and media opens remain authoritative; the adapter never prefetches further ahead to avoid restarting server-side transcodes. | `crates/huitzil-hls/tests/hls_tests.rs::upcoming_is_at_most_one_ahead`, `growing.rs::open_announces_the_next_segment_last` |
| `HLS-D10` | Packet clock | Preserve timestamps in the run chosen at open, subject to HLS-D39. | parity_ts_and_fmp4_fixtures |
| `HLS-D11` | RFC 8216 §4.3.2.3 & Own choice (discontinuity mapping from packets) | At `EXT-X-DISCONTINUITY` or a new `EXT-X-MAP`, a new inner demuxer is opened for the new run. Its timestamps are offset onto the output timeline so its first primary timestamp continues from the largest emitted primary pts (`max pts/dts + duration` when known, else `+ last observed DTS frame interval`), falling back to `base_offset_us + sum(earlier EXTINF)` only when no packet of the previous run was emitted. | `crates/huitzil-hls/tests/hls_tests.rs::discontinuity_maps_timeline_monotonically`, `nominal_extinf_discontinuity_continues_from_packets`, `bframes_discontinuity_continues_from_max_pts` |
| `HLS-D12` | Own choice (no mid-stream track changes & PID remapping) | If a post-discontinuity run has different track count, track kinds, codec IDs or time bases than the initial run, emit diagnostic `HLS-D12` and return `Error::TrackMismatch`. Otherwise, map the new run's track IDs onto the initial run's track IDs by position and rewrite `pkt.track_id` for every packet. | `crates/huitzil-hls/tests/hls_tests.rs::discontinuity_maps_timeline_monotonically`, `discontinuity_with_different_pids_remaps_track_ids` |
| `HLS-D13` | Seeking | Land on a primary keyframe using observed times and EXTINF. See below. | hls_tests.rs, listed below |
| `HLS-D14` | RFC 8216 §6.3.4 | Reload at the listed end. See below. | event_playlist_grows_across_reloads |
| `HLS-D15` | RFC 8216 §4.3.5.2 | EXT-X-START counts from the start, or from the end if negative. At or before the start it changes nothing: the open is there already, and a seek would ask for the first segment again. See HLS-D38. | ext_x_start_seeks_on_open, tag_at_the_start_asks_for_nothing, a_seek_to_the_start_asks_for_nothing, a_seek_to_the_start_loses_no_sound, live_start_slides_out_of_the_list |
| `HLS-D16` | RFC 8216 §4.3.2.8 (`EXT-X-GAP`) | Segments marked with `EXT-X-GAP` are skipped without fetching, emitting diagnostic `HLS-D16`, while their `EXTINF` duration still advances the playlist timeline. | `crates/huitzil-hls/tests/hls_tests.rs::gap_segment_is_skipped_with_diagnostic` |
| `HLS-D17` | Own choice (recoverable fetch error & abort) | If `SegmentFetcher::open` returns `IoError`, `read_packet` returns `Error::Io(e)` without advancing segment state. If a segment's `ByteSource::read_at` fails mid-segment, the broken source is dropped while keeping `seg_pos` (or `init_pos`); on retry the segment is reopened through the fetcher and resumed at that offset (directly if `seekable()`, or by reading and discarding up to that offset on forward-only sources). `ByteSource::aborted()` is forwarded through. | `crates/huitzil-hls/tests/hls_tests.rs::retry_after_transient_fetch_error`, `retry_mid_segment_read_error_on_forward_only_source`, `forward_retry.rs` (MP4-D41 and TS) |
| `HLS-D18` | Own choice (safety & resource bounds) | `#![forbid(unsafe_code)]`, fallible `try_reserve`/`try_reserve_exact` allocations (segments pre-counted from `#EXTINF` capped at `max_hls_segments`), checked arithmetic, and `Limits` bounds on playlist size (`max_hls_playlist_bytes`, default 16 MiB), expanded text (`max_hls_expanded_bytes`, default 32 MiB), segment count, line length, define count, seek step-backs, and held seek packets and bytes (`max_hls_seek_hold_packets`, `max_hls_seek_hold_bytes`). Inherited `EXT-X-MAP` and `EXT-X-KEY` values are shared via `Arc` (and kept as the same `Arc` when repeated with an equal value) rather than cloned per segment. A line may not grow past `max_hls_line_bytes` through variable substitution, and total bytes added by `EXT-X-DEFINE` substitution and relative URI base resolution are bounded by `Limits::max_hls_expanded_bytes`. Malformed inputs return errors or diagnostics and never panic. | `crates/huitzil-hls/tests/hls_tests.rs::fuzz_truncated_and_mutated_inputs_never_panic`, `crates/huitzil-hls/tests/fuzz_regressions.rs` |
| `HLS-D19` | Own choice (segment overlap drop & backward-jump reset) | Per output track, track a high-water mark (last emitted DTS, or PTS when DTS is absent). Packets at or below the mark within a bounded backward window (`2 × EXT-X-TARGETDURATION`, or 30 s if absent) are dropped as segment overlap, emitting one `HLS-D19` diagnostic per overlap event (segment sequence as offset, track ID). Larger backward jumps inside a run are passed through as an implicit timestamp reset with an `HLS-D19` diagnostic (updating the high-water mark without remapping). High-water marks reset on `seek` and discontinuity. Note: for a re-encoded (transcoded) restart the first kept video packets after an overlap may reference a dropped keyframe; for a remux the bitstream is identical so dropping is exact; decode references are not repaired. | `crates/huitzil-hls/tests/hls_tests.rs::overlap_drops_repeated_packets_with_single_diagnostic`, `large_backward_jump_passes_through_with_diagnostic`, `seek_non_primary_audio_survives_timestamp_reset_in_same_run` |
| `HLS-D20` | Own choice (interrupt reset point for latest-seek-wins) | `IoError::Interrupted` during `seek` or `read_packet` propagates as `Error::Io(IoError::Interrupted)` without poisoning the demuxer or emitting corrupt-data diagnostics. On `read_packet`, the interrupted segment source is dropped while preserving byte offset (`HLS-D17` retry-safe); the next `seek(t)` discards buffered/segment state and opens a fresh run producing the exact same landing and subsequent packets as a fresh demuxer. An interrupt during `open` fails `open`. | `crates/huitzil-hls/tests/interrupt_tests.rs::hls_ts_interrupt_during_seek_and_read_packet_recovers`, `hls_fmp4_interrupt_during_seek_and_read_packet_recovers` |
| `HLS-D21` | Growing seek scan | On `NotReady`, land on the last eligible primary keyframe if found. Keep held packets and the inner reader, including unfinished TS access units. A growing TS seek probes from a packet boundary and may stop probing after track discovery without flushing. Propagate other errors and `NotReady` without a keyframe. | `growing.rs::growing_ts_keeps_open_pes`, `growing_fmp4_keeps_scan_packets` |
| `HLS-D22` | Growing seek range | At or beyond the estimated next segment start (HLS-D13), reload once before segment selection. Preserve playback position on reload failure or if the growing list still falls short. Return `NotReady` in the latter case. ENDLIST restores normal clamping. | `growing.rs::reload_before_segment_selection`, `unavailable_seek_preserves_next_packet` |
| `HLS-D23` | Empty list | Opening a growing list with no segments returns `NotReady`. An empty ended list is invalid. | `growing.rs::empty_event_can_be_retried` |
| `HLS-D24` | RFC 8216 §4.3.4 and host policy | Load media directly or follow one distinct resolved variant URI. Use the effective URI at each level, retain master imports for reloads and combine diagnostics. Reject nested or variantless masters as invalid. Reject several variants. The single-list loader also rejects external audio in any referenced group. See HLS-D40. | `load.rs::follow_unique_variant_with_imports_and_redirects`, `reject_unsupported_masters`, `direct_media_and_fetch_errors` |
| `HLS-D25` | Auxiliary streams | Ignore separate subtitles, I-frame and image streams with one diagnostic per master at the first ignored line. | `load.rs::follow_unique_variant_with_imports_and_redirects` |
| `HLS-D26` | Playlist information | Without I/O, report the established packet clock base even after EXT-X-START, summed listed duration, saturating target duration in microseconds (zero if absent), segment count including gaps and ENDLIST status from the latest accepted list. | `growing.rs::listed_info_tracks_growth_after_start_offset` |
| `HLS-D27` | Own choice (run opening goes on) | If opening the run after a discontinuity fails or returns `NotReady`, no packet is lost: before the run's tracks are known, the next read opens it again from its first segment, and after that it goes on where it stopped. A seek drops the pending run. | `growing.rs::new_run_stalled_at_the_list_end_keeps_its_packets`, `damaged_ts.rs::retries_after_a_missing_segment_do_not_read_the_run_again`, `new_run_failed_reload_keeps_its_packets` |
| `HLS-D28` | Own choice | Open at a listed resume position as described below. | `tests/support/start.rs` |
| `HLS-D29` | Own choice | Optional seek tolerance as described below. | tests/support/start.rs, demuxer/seek_parity.rs |
| `HLS-D30` | TS-D47, MP4-D40 | Check the buffered fMP4 keyframe as described below. | start::hdr_at_open |
| `HLS-D31` | Empty runs | Skip byte-free unmapped runs. See below. | growing.rs (empty_tail_seek_hint_and_return, empty_runs_and_short_data, empty_open_and_later_media) |
| `HLS-D32` | Decoder configuration | Announce configuration on delivery. See below. | growing.rs (decoder_configuration_at_delivery, in_band_parameter_sets_are_not_announced) |
| `HLS-D33` | ISO BMFF box size 0 & own choice | A reader can be done before its segment is, such as behind a box of size zero, which reaches to the end of its file. Leave out the rest of that segment, report it and open a new run at the next one, whose times go on as in HLS-D11. In an init section this leaves out every segment that uses it. | early_end.rs |
| `HLS-D34` | RFC 8216 §§4.3.4.1–2 | Keep optional INSTREAM-ID and CLOSED-CAPTIONS so the host can name channels found in video. Attribute parsing removes quotes, so NONE always means no group. Missing or unfamiliar IDs do not prevent playback. | `caption_groups` |

## HLS-D13 — Seeking

Each segment's observed first primary-track timestamp (output timeline) is recorded during reading and seeking in a map bounded by the retained segments,
backed by O(1) `EXTINF` prefix sums. The packet's own byte position decides which segment that is: a TS reader asks for 64 KiB at once and can be many
small segments ahead of the packets it hands out. `seek(target_us)` binary-searches for the target segment preferring observed starts over summed `EXTINF`s plus
`base_offset_us`. Phase 1 probes for the segment's first primary-track timestamp up to `Limits::max_hls_seek_hold_packets` packets,
`Limits::max_hls_seek_hold_bytes` bytes, or until the first packet of a later segment. If no primary timestamp is
found, it falls back to the first timestamp of any other track in the batch (aligning post-discontinuity runs the same way), else the segment's playlist
position (never `target_us`), skips step-back and phase 2, emits `HLS-D13`, and keeps the batch buffered without recording an observed start. Otherwise it
steps back up to `Limits::max_hls_seek_step_backs` if the segment's first primary-track PTS is past `target_us`, then reads forward and lands on the last
primary-track keyframe at or before `target_us` (keep non-primary packets even before the keyframe in read order if untimed or at `pts >= landed_us`). The
demuxer tracks the smallest positive primary-track keyframe interval observed across sequential reading and seek scans (resetting the previous-keyframe
anchor on seek, step-back, and discontinuity while keeping the minimum). Once phase 2 lands on a keyframe `K <= target_us` with `K + min_interval >
target_us`, it stops scanning early without emitting `HLS-D13`. For fMP4 it can also stop if the next consecutive primary non-sync samples described by the
current fragment reach a PTS strictly past the target in decode order, after edits and run alignment. Neither segment durations nor the next observed start
prove this. If phase 2 reaches `Limits::max_hls_seek_hold_packets`, `Limits::max_hls_seek_hold_bytes`, or `4 × Limits::max_hls_seek_hold_packets` scanned
packets, it stops scanning, emits `HLS-D13`, and lands on the best keyframe so far (else the first primary time seen, else playlist position) without
dropping packets. Base-offset and discontinuity-run probes also enforce `Limits::max_hls_seek_hold_bytes` (with discontinuity runs falling back to another
track's first timestamp). Successful seeks return `SeekOutcome::Done { landed_us }`. Growing lists also follow HLS-D21 and HLS-D22. See HLS-D29 for
optional early landing.

Tests in `hls_tests.rs` include

- `seek_between_keyframes_and_step_back`
- `seek_into_post_discontinuity_run_matches_sequential_pts`
- `seek_stops_and_lands_without_dropping_packets_at_hold_limit`
- `seek_stops_and_lands_at_hold_byte_cap`
- `seek_video_without_timestamps_bounds_segments_and_uses_audio_clock`
- `seek_into_damaged_segment_followed_by_normal_segments_resumes_video`
- `seek_no_timestamps_on_any_track_lands_at_playlist_position`
- `seek_restarting_timestamps_without_discontinuity_is_bounded`
- `seek_uses_observed_segment_starts_to_avoid_step_back`
- `seek_in_large_playlist_is_fast_and_opens_few_segments`
- `seek_stops_early_using_observed_keyframe_interval`
- `seek_when_keyframe_interval_shrinks_still_lands_at_or_before_target`
- `skips_in_tiny_segments`, `skips_in_tiny_segments_with_sound_first` and `interrupted_skip_keeps_segment_times` in `live/tiny.rs`
- `seek_non_primary_audio_survives_timestamp_reset_in_same_run`
- `audio_before_landing_keyframe`

## HLS-D14 — Reaching the listed end

Without ENDLIST, ask the fetcher to reload. An early reply or a list without new segments returns NotReady.
A seek scan can still land under HLS-D21. ENDLIST alone completes the list. For dropped segments see HLS-D36–38.

### HLS-D30 — HDR metadata at open

After ordinary or hinted open, fill missing mastering display and content light from the first buffered primary keyframe. Inspect only
length-prefixed AVC or HEVC NALs preceding the first slice. Leave packets in place. Do not fetch more bytes or change run matching.

## HLS-D28 — Start hint

Count microseconds from the first listed segment, which is time zero even if it is a gap or empty. For a positive hint
below the listed duration, choose the segment by cumulative `EXTINF`, moving back over gaps. The first playable segment qualifies. Open normally if no playable segment starts at or before
the hint or a discontinuity or map change separates the chosen segment from the start. Use the current snapshot even for EVENT.
Do not reload for a hint.

Probe only the chosen segment. Subtract preceding listed durations, including gaps, from the first primary timestamp to get
`start_us`. This origin is exact for segment zero. Keep it fixed, record the observed segment start and use HLS-D13 at
`start_us + hint`. Inexact durations can shift the target across a keyframe. HLS-D09 still applies.
Keep the landing buffered for playback or repeated seeks from the landing
through the target, inclusive. For an early stop under HLS-D29, every such target is within the same tolerance of the landing.
A read or any other seek ends reuse, even if it fails.

An applicable positive hint overrides EXT-X-START. Reading without a seek starts at the landing.

Every open at the start, with a zero hint or without any, is an ordinary open. If its first primary packet is a timestamped
keyframe and no other track begins in an earlier segment, keep that landing too. Only a seek to the start leaves out sound
before the keyframe. At zero, an EXT-X-START behind the start wins. With separate sound, a list that begins with a gap or an
empty segment can still cause a second request for the sound at that seek.

After a positive hint also open normally after a missing packet, track or primary timestamp, a container parse failure,
or a TS segment without the data that describes an audio or video track. Discard the attempt's
diagnostics and state. It can cause a second request for the first segment. Return I/O, interrupt, allocation and limit errors directly.

## HLS-D29 — Seek tolerance

`OpenOptions.seek_tolerance_us` sets the initial tolerance for TS and fMP4, including a start hint and EXT-X-START.
`HlsDemuxer::set_seek_tolerance_us` changes it for subsequent seeks without fetching data or disturbing buffered packets.
Reuse a buffered HLS-D28 landing across its range if the usual scan proved it. If tolerance alone stopped the scan, reuse it
only when the current tolerance is at least the one used then. Otherwise scan again, even if the new tolerance covers the distance.

Zero keeps HLS-D13 unchanged. Clamp larger values to `i64::MAX`. In phase 2, stop without a diagnostic at the first primary
keyframe K at or before the target whose saturating distance from the target is at most the tolerance. Otherwise keep scanning
as usual. This gives the usual landing or an earlier keyframe within tolerance. It never moves a landing past the target.
Only actual consecutive keyframes contribute intervals. Segment choice, step-back, fallback, limits, the non-primary floor,
HLS-D09 announcements and HLS-D21/D22 growing list rules are unchanged.

## Parity Notes

All fixtures achieve 100.0 % on `track`, `duration`, `size`, `keyframe`, and `hash` with 0 diagnostics, and `fmp4_vod` achieves 100.0 % on every column including `pts` and `dts`. Remaining `pts`/`dts` differences below 100 %:

- **`ts_vod` and `byterange` (`pts`/`dts` 57.7 %):** Every video packet matches `ffprobe` 100.0 %. For AAC audio, `ffprobe` interpolates multiple frames inside a single PES (16 frames per PES in these fixtures) using its own fractional accumulator, whereas `TsDemuxer` floors the exact `pts + k * 1024 * 90000 / 44100`, causing a ±1 tick (11 µs) difference on multi-frame AAC PES packets (see `docs/rules/mpegts.md`).
- **`discontinuity`:** `huitzil-hls` now maps `run1` onto the output timeline from the preceding run's last emitted primary-track packet (`HLS-D11`), aligning post-discontinuity offsets with decoded duration rather than nominal `EXTINF` (leaving only the ±1 tick multi-frame AAC PES difference in `TsDemuxer`).


## HLS-D31 — Empty runs

At a run boundary or ENDLIST, zero bytes without a map mean there is no packet. Skip the run during discovery and playback.
If discovery exhausts the ended list this way, return NoMedia. With tracks known, seek lands at the estimated segment start.
An empty hint falls back to ordinary discovery. At a growing edge return NotReady and keep the position. Propagate I/O errors.
Nonempty unrecognized input still follows HLS-D07.

## HLS-D32 — Decoder configuration

Keep the first run’s tracks. For each track, compare nonempty run extradata with the initial or last delivered configuration.
After seek and overlap filtering, attach changed bytes as NewExtradata with zero id and mapping type, including on a return seek.
Switching between Annex B and length-prefixed video fails HLS-D12.
Video in TS announces nothing: its headers are in band, and real encoders change them between keyframes within a run.

## HLS-D35 — Redirects on reload

Resolve relative references in a reload against the effective URI reported by the fetcher.
Match the overlap by media sequence even when the base changes. A map change within the appended
part follows the usual run boundary rules. See `redirected_reload_keeps_packets_across_map_change`.

## HLS-D36 — Taking over a list (RFC 8216 §§4.3.3.2–3, 6.2.2)

Count from the initial media sequence. Keep durations and run numbers in the overlap and update addresses, ranges and maps.
Compare maps inside the new snapshot when appending. Across a gap, estimate missing time with the target duration.
Continue the last run only for equal discontinuity sequences and maps. Reject encrypted reloads as in HLS-D06.
Ignore an older end. Three consecutive older lists or an index that cannot fit mean Restarted.
A list that reaches the known end but starts earlier, as from a second server, adds nothing at the front. From an empty list take only ENDLIST.
Keep at most one extra window from the reader’s position. Carry the time estimate across eviction and bound pending diagnostics at 1024.
See live_playback, live_reload_errors, live_windows_of_two_servers and live_empty_list_in_between.

## HLS-D37 — Falling behind

Finish queued packets and the open segment. Return BehindWindow when the next segment is gone.
For segment I/O errors check the window, reloading once if rolling and the segment is still listed.
If that reload fails, the segment's error stands, but Restarted and an encrypted list are reported.
Interrupt and abort keep HLS-D17. Once behind, reads make no requests until a successful seek.
See live_gap_is_sticky, live_retries and live_restart_with_lost_segments.

## HLS-D38 — Joining and seeking (RFC 8216 §§4.3.5.2, 6.3.3–4)

An unfinished list rolls after a drop or when opened without a type at a positive sequence.
Use a nonnegative hint including zero, then media or master EXT-X-START, then three target durations before the end, clamped to the start.
Ignore an EXT-X-START at or beyond the end. After a hint the host seeks, so open never waits for a place that is not listed yet.
Try HLS-D28 in any run. Keep that run on the packet clock and align earlier runs before it.
For rolling TS the byte cursor can lead delivery by several segments. Use open, run and seek timestamps instead of recording that cursor as a packet start.

Window reports the current interval on the packet clock. Use a negative start offset or the default delay for live_us.
Refresh once before a rolling seek. Never step back before the listed start. HLS-D22 still applies beyond the end.
Explicit refresh keeps the reader in place and returns false for an unchanged list, an early request or a completed list.
See live_join, live_start_beyond_the_list, live_master_start_after_break and live_pause_and_seek.

## HLS-D39 — TS seeks across a wrap

A fresh TS-D17 reader can choose a different epoch from the running reader.
In the pass-through run move the first time to within half a wrap of its estimate by adding whole periods of 2^33 ticks to the run.
See live_seek_over_wrap.

## HLS-D40 — Picking sound (RFC 8216 §§4.3.4.1–2)

Use the first variant’s audio group. Prefer the first DEFAULT, then the first AUTOSELECT, then the first member.
An unknown group, absent URI or the variant’s own address keeps the original tracks. Announce separate sound before fetching the variant.
Resolve each child at its own final address with the same imports and rolling start rule. Keep diagnostics in master, picture, sound order.
See sound_selection.

## HLS-D41 — One clock (RFC 8216 §§4.3.3.3, 6.2.4)

The picture establishes one offset per discontinuity sequence. Reuse it after seeks and map changes.
Sound waits for that offset unless the picture has passed the sequence or ended. Apply HLS-D39 after the shared offset.
Discard offsets older than both retained lists. If the picture is three target durations past the listed place of the break and hasn't had it,
the lists number their breaks differently: report it once and line up the sound by itself from then on, as in HLS-D11.
See shared_epochs and sound_with_other_break_numbers_does_not_wait_for_ever.

## HLS-D42 — Joining tracks (RFC 8216 §4.3.4.2.1)

Keep the picture list’s non-audio tracks, then the selected list’s audio tracks with fresh IDs. Fill missing language and name from the rendition.
Open sound in the picture’s discontinuity sequence and correct the estimate on the packet clock. Preserve leading sound at the start.
Sound may begin up to two of its packets behind the landing, at most 100 ms, or one packet if that is longer. Lists cut by their own clocks begin that
far apart, and the segment before would cost a request for a single packet. If nothing earlier is listed, the open doesn't look for it.
A variant without a picture keeps its own sound.
Compare one packet from each list by DTS, falling back to PTS and then the preceding time. Picture wins ties. Drain either complete tail.
See sound_complete, sound_seek, sound_lengths, sound_breaks, sound_replaces_embedded_track, sound_just_behind_the_picture_takes_one_request,
sound_begins_soon_after_a_skip, sound_that_starts_later_is_asked_for_once, sound_behind_an_empty_segment_keeps_its_time
and variant_without_picture_keeps_its_own_sound.

## HLS-D43 — Retrying with two lists

Keep the other list’s held packet across errors. Keep the old picture cursor until a seek lands. On success discard both held packets.
Retry a failed sound seek from the new picture landing and omit earlier sound. See sound_request_retries and sound_seek_errors.

## HLS-D44 — Two growing lists

Use the intersection of the two windows and clamp the picture’s live point to it. Either list can roll. Both must end.
Refresh both lists. While one waits, hold the other at one target duration beyond the waiting list’s end.
While one has nothing new and the other goes on, ask for the first again once the other is half a target duration further, or after a wait
was reported. Packets come much faster than they play, so asking with each of them would be a flood. A fetcher that answers without a request
is still asked each time.
An unavailable sound seek waits on subsequent reads. Either list can put the handle behind the window.
Then ask for both, or the two lists of different age would have no time in common.
See sound_growth, sound_rolling, sound_late_seek, sound_reload_errors and list_without_news_is_asked_for_at_intervals.

## HLS-D45 — Sound hints

Before opening or seeking the picture, announce a likely sound segment and its uncached map.
A host can overlap both downloads. Match the actual request before using either response. See sound_hints.

## HLS-D46 — Where the time of the opening goes

`HlsDemuxer::open_timings` gives four times, all in microseconds from the start of the open (`OpenOptions::asked_at`, or the call itself): when the lists were read, when the
setup segment was read, when the first byte of the first media segment came, and when the first packet was ready. A step that never came is `None`, a list without a setup
segment for example. Only the first run of each step counts, so a later skip changes nothing.

Tests: times_of_the_opening

## HLS-D47 — Encrypted setup segments (RFC 8216 §4.3.2.5)

With `EXT-X-KEY:METHOD=AES-128` before an `EXT-X-MAP`, the setup segment is encrypted as a whole. `SegmentMap::key` keeps that key, because the segments after it can
have another one. So the same address after a change of key counts as another setup segment. The IV has to be in the tag: without one the list is refused with
`Error::Unsupported`. After a lost connection decrypting starts again at the front, and what was handed out already is skipped.

Tests: `aes128_setup_segments_with_changing_keys`

## HLS-D48 — A request beside the announced segment

A decryption key is asked for after the segment was announced. The C interface's fetcher takes an announced download only for the same address, range and kind. A key
request leaves the others running, and so does asking again for the segment before the announced one. A request for any other segment ends the announced download.
The order of requests stays the key, the setup segment, the segment. So far the C interface opens no list that is encrypted from the start (HLS-D06), so this
matters to a growing list that gets a key later.

Tests: `a_key_request_leaves_the_announced_segment` in the C interface

## HLS-D49 — Character references in a DASH manifest (XML 1.0 §§2.2, 4.1, 4.6)

Addresses and attributes of a manifest are decoded before use: `&amp;`, `&lt;`, `&gt;`, `&quot;`, `&apos;` and decimal and hexadecimal character references. A name
that isn't one of the five, and a number that is no XML character, stay as they are.

Tests: `dash::tests::character_references_are_decoded`

## HLS-D50 — A list is parsed once

A host that parses a reloaded list itself, for example to find out when to ask again, can hand over the result with
`SegmentFetcher::reload` instead of the bytes. The reader then doesn't parse it a second time. It takes over the diagnostics as well, and
everything else happens as with the bytes. The host has to use the address the answer came from and the variables the playlist was opened with.
The C interface's own network code does this. It keeps the latest list parsed and no longer its bytes.

Test: `a_parsed_list_counts_like_its_bytes`, and every second reload of the other tests in `live` hands over a parsed list.

## HLS-D51 — How much film lies before the next segment

The fetcher hears with `upcoming_after` how much film lies between the last landing and the segment it may prepare. After an open or a seek that is what the segment being read still has, going by the share of its
bytes that were read and its length in the list. It is 0 when the source doesn't know its size. Each further segment adds its length, once, also if it has to be opened again after an error. `landed` comes before the first of them.
A fetcher can tell from this whether somebody soon waits for the segment. Both only inform: one that implements just `upcoming` gets the same calls as before. Test: `film_before_the_next_segment`.

## HLS-D52 — The sound of a segment beside its pictures

A player needs picture and sound to begin. FFmpeg's fMP4 segments hold all pictures first and all sound behind them, so the first sound only came once nearly the whole segment was there, at every start and every
skip. If the fragment at hand is like that (MP4-D64), the sound is now fetched a second time with a request of its own, beside the segment. Nobody waits for it. Until it arrives the pictures come as before, then the
sound they have passed follows at once, and from there on both come in the order of their time. What didn't arrive in time comes with the segment.

- `SegmentFetcher::beside` begins it, and `take_beside` hands over what is there without waiting. The default does nothing, so hosts that don't implement them get the sound with the segment. The C interface's own network code
  implements both, hosts with their own callbacks don't get it.
- In the segment of the landing it comes before the next segment is announced, because the player waits for it. In the one after that, the next segment is announced when it is opened, as always.
- Only if the sound lies at least 512 KiB ahead and is no larger than 4 MiB, only for fMP4 without encryption, and once per segment.
- Only while less than 1.75 times the segment's length of film lies before the end of the segment being read (HLS-D51). That is the segment of the landing, and the next one if the landing was late in the first.
- A seek, a new run or the next request ends it. If anything goes wrong, the film goes on without it.

It costs one or two requests per start or skip, and the bytes of that sound twice, 1 to 2 % of the first segments. A server that sends its answers over HTTP/3 one after the other would bring the sound too late. The
connection notices that and uses HTTP/2 there (HTTP-D120).

Measured on 2026-12-31 with nginx over simulated lines with TLS, H.264 with 19 Mbit/s in segments of 6 s. Time until the reader had handed out picture and sound, median of 3 starts and 6 skips:

| Line | Protocol | Start before | Start now | Skip before | Skip now |
|---|---|---|---|---|---|
| Round trip 26 ms, 40 Mbit/s | HTTP/1.1 | 3.80 s | 0.29 s | 3.43 s | 0.35 s |
| | HTTP/2 | 3.59 s | 0.38 s | 3.66 s | 1.50 s |
| Round trip 26 ms, 100 Mbit/s | HTTP/1.1 | 1.59 s | 0.27 s | 1.76 s | 0.23 s |
| | HTTP/2 | 1.53 s | 0.29 s | 1.33 s | 0.62 s |
| Round trip 40 ms, 100 Mbit/s, the first answer on a connection 370 ms late | HTTP/1.1 | 1.91 s | 1.19 s | 1.40 s | 0.24 s |
| | HTTP/2 | 2.02 s | 0.81 s | 1.35 s | 0.54 s |

Short segments (2 s, 6 Mbit/s) gain less: 0.62 to 0.36 s on the first line on average, and nothing with a round trip of 80 ms.

Tests: `tests/beside.rs`: `the_same_film_with_or_without`, `asks_for_it_once_and_first`, `a_seek_ends_it`, `only_where_it_helps`, `inside_a_larger_file`. In the C interface `sound_comes_while_the_segment_does_not` and
`a_server_without_ranges_is_asked_once`, in the packet source `opens_before_the_sound_of_the_segment_is_there`.

## HLS-D53 — The segment being read comes first

The next segment is announced once the landing is over (HLS-D09), long before anybody needs it. The C interface's own network code prepares the request, but sends it only when the segment being read is nearly here
(HTTP-D122), so that the two don't share the line. That also holds for a separate sound playlist, which has its own segments. If the size of the segment being read isn't known, the next one is asked for at once.

If the segment being read comes more slowly than the film needs it, two at once may bring more, and the next one doesn't wait. What the film needs is the size of the segments opened since the last announcement by the
film in them, as a rule that of one segment. One that is opened again counts once. Right after a landing it is what is still missing by the film from the landing to the end of the segment.

A skip or a read that needs the announced segment while it still waits asks for it at once, as for any other segment. If that fails, it is asked for once more, like an announced one (CAPI-D44). After a skip back inside
the segment being read, which opens it again, the next one waits for the new answer. After a read error in the middle of a segment it still waits for the old one, and goes out once that has been silent for 500 ms and
twice the time of an answer.

Hosts with their own callbacks decide this themselves. `upcoming_after` comes at the same time as before.

Tests in the C interface: `the_next_segment_waits_for_the_one_being_read`, `a_skip_to_the_next_segment_does_not_wait`, `a_skip_to_the_next_segment_takes_an_open_connection`, `the_next_segment_waits_for_the_one_that_is_read_again`,
`the_next_segment_waits_for_none_that_is_slower_than_the_film`, `what_the_film_needs_counts_all_segments_since_the_last_time`, `a_segment_goes_as_soon_as_the_one_in_front_is_here`, `a_segment_that_waits_may_fail_once`

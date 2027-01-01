# Packet source

`huitzil-packet-source` is a C interface through which a host that already uses FFmpeg can take packets from this engine. It reads HLS, MKV and MP4.
[Its header](../../crates/huitzil-packet-source/include/huitzil_packet_source.h) has its own names and numbers, and the host translates them into
FFmpeg's types. The header is the full reference. This is the part of the contract that the rules build on.

## Contract

- **One export.** `huitzil_packet_source_get_api(2)` returns a table of functions. Any other version returns NULL.
- Check the table size before calling `window`. It copies the latest HLS interval without I/O. Files return `HUITZIL_PKS_E_UNSUPPORTED`.

## HLS

- **One worker thread per stream** runs the engine and keeps packets ready in a queue. `create` returns at once. `wait_open` waits for the result.
- **The host supplies the network** as callbacks: `open`, `read`, `final_uri`, `close`, `interrupt` and `released`. The worker calls all of
  them except `interrupt`, which comes from the thread that seeks or cancels and must return at once.
- **Network retries and login stay in the host.** A failed playback request stops loading until the next seek. `net_error` holds the host's code.
- **Queued packets come first.** `state` shows a final status at once, while `read` still delivers what is in the queue.
- **Accepted:** one H.264 or HEVC track with at most one AAC, AC-3 or E-AC-3 track. Subtitles and other kinds are left out. Everything else is refused
  while opening with `HUITZIL_PKS_E_UNSUPPORTED`, so that the host can play the stream another way.

**Our own network.** In Rust `list_source(reader, config, allowed)` takes a `SharedReader` instead of the callbacks (feature `http`) and returns the
reference for `api()` with a monitor for the counters. Everything else stays as described here. The reader lends its address, headers, login, retries,
buffer, connections and outage switch, and isn't opened. `allowed` is asked for each address before a request, so that a list can't send the app elsewhere.
A redirect isn't asked about, but the segments beside a list that was redirected are.
A cut segment goes on where it ended, and `net_error` holds an HTTP status or one of `HUITZIL_HTTP_*` as a negative number.

**Threads.** `read` and `seek` come from one thread at a time. All other calls may come from any thread. `interrupt_read(1)` makes `read`
return `HUITZIL_PKS_E_INTERRUPTED` until `interrupt_read(0)`, without losing a packet.

**Growing lists.** When a list has nothing new, the worker waits and asks again. After `list_wait_ms` (60 seconds by default) it ends with
`HUITZIL_PKS_E_LIST_STALLED`. A seek to a place that isn't listed returns `HUITZIL_PKS_E_NOT_LISTED` after one reload, and playback goes on. Opening at such
a place waits for it on a growing list, up to the same limit, and then takes the end of the list. On a complete list it takes the end at once.

**Live lists.** Set `HUITZIL_PKS_LIVE` to follow a moving window. At zero join a rolling list at EXT-X-START or three target durations before the end.
A positive start and the returned list position count from the first segment listed at open. Seek on the packet clock.
After `HUITZIL_PKS_E_BEHIND_WINDOW` seek to the oldest or live time from `window`. Reopen on `HUITZIL_PKS_E_NOT_CONTINUATION`.

While the queue is full or playback is behind, the worker refreshes an unfinished list one target duration after the last list request
(bounded to 250 ms through five seconds). A failed refresh leaves the queue, status and network error alone unless the channel restarted.
A seek, cancellation or last release interrupts the request.

**Separate sound.** Set `HUITZIL_PKS_SEPARATE_AUDIO` to follow the selected sound playlist. Requests name list zero for the master or picture and one for sound.
Allow one init and one media segment or two media segments per list, on both lists at once. The worker can request sound before reading the picture during
opening and seeking. The window covers the time common to both lists. Both must end for `HUITZIL_PKS_ENDED`.

**Times.** Packet times are passed on unchanged. `landed_us` is where delivery starts on that clock, and `list_position_us` is the same moment counted from
the start of the list. On a stream opened in the middle, the second one relies on the listed durations and is an estimate.

**End.** `HUITZIL_PKS_END` follows at least one packet since opening or the last seek. `HUITZIL_PKS_END_EMPTY` means there was none. A failure is never
reported as an end. `HUITZIL_PKS_E_DATA` stands for one damaged place, and `read` can be called again.

**Closing.** `cancel` never waits. It frees the queued packets, and blocked calls return `HUITZIL_PKS_E_CANCELLED`. The last `release` cancels too. The worker then
closes its streams and calls `released` exactly once, as the last callback. Only after that may the host free its network object.
A packet stays valid after its source is gone and can be freed from any thread, so the library has to stay loaded until the worker has ended and every packet is freed.

## Files

Call Rust `file_source(source, interrupt, config)` and use the returned reference with `api()`. No worker starts. The source must
make a blocked read return `IoError::Interrupted` when the callback receives true, and keep doing so until false. The callback
can run on any thread and must return at once. Hold a reference throughout each call. Serialize reads and seeks.
Cancellation wins over interruption. Clearing an interrupt while a read is still waking takes effect when that operation ends.
A failed seek leaves its error on subsequent reads until a successful seek.

`wait_open` opens once on the caller's thread. It reports every track in file order, including unread tracks. Use the zero-based
index for `subtitle_track`. The source reads one video track (H.264, HEVC, AV1, VP9, MPEG-2, VC-1 or MPEG-4 Visual), all accepted audio tracks and the selected supported subtitle.
It refuses a file if it cannot describe the video or any audio safely. See the header for codecs and configuration bytes.
Opening retains up to 32 MiB of packets to find colour and HDR from the first keyframe. State reports no queued data.

`start_us` counts from the earliest known video or audible audio time. A seek uses the packet clock and takes the last video keyframe
at or before its target, or the first if none precedes it. Tolerance is ignored. Packet timestamps stay on their original clock.
Track starts are in track ticks. An unknown start is INT64_MIN. See MKV-D51 and MP4-D46 for the bounded probe.

## Rules

Contract tests call the public table with shorter internal timers. The C smoke test uses the normal shared library.

| Rule | Decision | Tests |
|---|---|---|
| PKS-D01 | Expose one versioned table. Check sizes before access and write outputs only on success. | c_host |
| PKS-D02 | Align to 64 bytes and pad with 64 zero bytes. Each token owns its layout until freed. | packet_lifetime_and_limit, c_host |
| PKS-D03 | Count packet allocations and setup bytes. Stop at the limit and resume at three quarters. | packet_lifetime_and_limit |
| PKS-D04 | Use host I/O. Prepare one matching range during unread init and close each success once. | prepared_and_redirected, interrupted_preparation |
| PKS-D05 | Only the worker uses the C handle. Copy borrowed setup before reading again. | changed_setup, packets_and_resume |
| PKS-D06 | Accept one video and up to one audio track. Disable other kinds. | low_rate, low_rate_adts, ts_aac_configuration, ac3_without_setup |
| PKS-D07 | Serialize interrupt changes under one lock. Cancel permanently and release the host last. | race_200, blocked_callbacks |
| PKS-D08 | Charge only reload sleeps. Reset on growth or a list call over five seconds. | growth_and_end, slow_reload, cancel_wait |
| PKS-D09 | Seek from a positive list offset. Clamp at the listed end after the wait or on completion. | past_list, growing_empty_end |
| PKS-D10 | Start on a video keyframe. Drop audio ending before or at landing. Keep packet times. | packets_and_resume, audio_before_keyframe, opens_before_the_sound_of_the_segment_is_there |
| PKS-D11 | Keep the queue for an unlisted seek or read interrupt. Other failed seeks clear it. | unlisted_keeps_queue, interrupt_read |
| PKS-D12 | Publish final status while draining. A successful seek restarts delivery. | empty_tail, failures, failed_seek_recovers |
| PKS-D13 | Report a configured engine limit as unsupported. Reserve out-of-memory for allocation failure. | playlist_line_limit |
| PKS-D14 | Version 2 has a shared table. HLS is optional. File creation does no I/O and repeated opens share one result. | c_host, c_file_contract, no_hls, middle_and_failed_seek |
| PKS-D15 | Preserve file indices, read every sound track, leave other subtitles out. Normalize setup and put red first. | file_tracks_and_lifetime, refused_tracks, normalized_setup, rgb_order, keyframe_only_hdr_and_refusals |
| PKS-D16 | Retry interrupted reads at the same element or sample. Keep cancellation permanent. A failed seek blocks reads until a successful seek. | interrupt_each_read, cancel_each_read, seek_faults, file_race_200 |
| PKS-D17 | Use the packet allocator directly. Bound opening by the retained payload and its padding. Keep tokens alive across release. | file_tracks_and_lifetime |
| PKS-D18 | Return connection errors separately from EOF. Allow another read after damage up to 100 consecutive errors. | source_failures, cut_and_damaged, failed_allocation |
| PKS-D19 | State the depth of lossless sound only: from the setup of FLAC and ALAC, 24 for TrueHD and for DTS that the container calls lossless. Ignore what files claim for other codecs, because an app that believes it would throw precision away. | depth_of_lossless_sound_only |
| PKS-D20 | List sound that can't be described as a sound track with codec 0 and `NOT_READ`, so the first, second or third sound track is the same as in the file. The app may have selected a different one. Refuse the film only if no sound is left. | unknown_sound_is_left_out |
| PKS-D21 | Open a file without reading at the place it starts from, if the index gives the landing (MKV-D52, MP4 sample tables) and the header or the film's first picture says all about the picture (`picture_known`). Announce about a second of film from there with `Landing`, 512 KiB to 8 MiB by the mean rate of the file, so that it loads while the app sets up its decoder (HTTP-D96). If the index is wrong, the keyframe that comes decides from where sound is delivered. Otherwise read up to the first video keyframe before returning. | opening_in_the_middle_reads_nothing_there, a_wrong_index_costs_no_sound, opening_announces_what_plays_next, opening_in_the_middle_knows_the_brightness, interrupt_each_read_after_opening_in_the_middle |
| PKS-D22 | If the index of an MKV has yet to arrive (`landing_ready`), return from opening without it, with `landed_us` and `list_position_us` unknown. A thread looks up the landing and announces the film there, then ends. The first read does the same if it comes first, waits for the thread otherwise, and tries again after an interrupt. A skip replaces the landing. After the last release the thread can hold the source until its read has ended. | tests/late_index.rs |
| PKS-D23 | After a landing in an MKV, deliver what began earlier in the selected subtitle track and is still on the screen there (MKV-D54). It comes after the first picture with its real time, which is before the landing. | a_subtitle_that_began_before_the_landing |
| PKS-D24 | Without LIVE start at the first rolling segment and refuse drops. Say so with a hint of zero when opening (HLS-D28, HLS-D38) instead of a seek afterwards, which would ask for the first segment and the list again. | live_rejected_on_slide, untyped_list_starts_at_its_first_segment, opening_at_the_start_asks_once, growing_sound_opens_at_the_start_once |
| PKS-D25 | Append window to version 2. Publish under the queue lock. Check flags and descriptor sizes. | window_lifetime, file_window, c_host |
| PKS-D26 | With LIVE count dropped segments and use the moving end for seeks. | sliding_film, join_and_seek, listed_and_observed_end, tagged_join_and_wait |
| PKS-D27 | With LIVE report a restart or changed tracks after the queue. Otherwise report unsupported. | restart_and_track_change |
| PKS-D28 | With LIVE refresh only while full or behind. Ignore failures except restarts. Over our own network (PKS-D36) the list is asked for when RFC 8216 §6.3.4 says so, at most a second late: one target duration after the last request, or half of one if nothing new came. | paused_refresh, paused_restart, refresh_race_200, a_paused_film_looks_soon_enough |
| PKS-D29 | Deliver queued packets before reporting a lost segment. Keep the window current for recovery by seek. | behind_and_recover |
| PKS-D30 | Match ranges per list. Overlap sound and picture on open and seek. | sound_parity, overlapping_sound, sound_preparation_lifetime |
| PKS-D31 | `info` tells how long the steps of opening a list took, all counted from the start of the open (HLS-D46). `state` counts the packets that were cut or rewritten and the times that were made up (MP4-D56), so that a log can show it when a film looks wrong. | basic, repairs_are_counted, made_up_times_are_counted |
| PKS-D32 | A TS source that can't seek is a live stream: its times go on behind a break of the clock (TS-D50). All other files keep their own times. | a_new_clock_in_a_live_stream |
| PKS-D33 | A packet that was cut or rewritten lies in the host's memory like every other one. | repaired_packets_are_delivered |
| PKS-D34 | Jump over the attachments of an MKV (MKV-D57). The interface has no call for them. | no_request_for_fonts |
| PKS-D35 | Wake waiting threads for a packet only if the queue was empty: a read waits for nothing else, and each wake-up is a system call. The first tracks, the end, errors, seeks and cancellation always wake. | packets_and_resume, refresh_race_200, race_200 |
| PKS-D36 | A list source has a network of one of two kinds, and the worker treats both alike: the host's calls, or a `SharedReader` (CAPI-D55). With the second one the film ends its own requests when it is cancelled, moved or released, and leaves the reader as it is. The engine prepares the sound by itself there, so SEPARATE_AUDIO changes nothing. | same_film_as_over_calls, a_cut_after_a_redirect, a_live_list_that_moves_and_comes_back, growing_and_sliding_lists, waits_end_at_once, cancelled_and_moved_at_any_time |
| PKS-D37 | Ask the app about every address of a list source before a request, the first one included, and refuse the film as unsupported if it says no. Report an HTTP status in `net_error` as it is and any other reason as a negative number, so that the two can't be mixed up. | refused_addresses, errors_and_what_comes_after |

## HLS queue details

The default queue holds 16 MiB plus at most one crossing packet. Opening waits for all first packets, a full queue or termination.
Once the landing is known, two seconds on one track also suffice. Missing start times use INT64_MIN.
The maximum queued duration is the largest sum of known packet durations on one track.
A list wait sleeps half a target duration, bounded to 250 ms through five seconds and the remaining budget.
Before a handle exists there is no target duration available, so the minimum applies.

A damaged place consumes one queue entry. After 100 consecutive data errors the worker stops loading. A network failure preserves
the host error code. End without a deliverable packet is empty, including a complete TS containing only tables.
On Windows link the static library with only `huitzil_packet_source_get_api` exported.

Video requires decoder configuration. AAC with no configuration carries ADTS headers in the packets and must exceed 24 kHz.
For other AAC, the AudioSpecificConfig has to settle the rate of the decoded sound, because the sample entry may hold the core rate.
SBR can be named first (explicit_sbr_rate) or after the settings of AAC-LC, where older decoders skip it: 11 bits `0x2b7`, 5 bits for the
type 5, one bit for whether SBR is there, then its rate (sbr_named_after_the_plain_part, aac_rate_from_the_setup). If that bit is zero, it is plain AAC-LC
at the rate in front. AAC-LC at up to 24 kHz that says nothing about SBR is refused (refused_tracks). With SBR first, a reserved output rate is refused as well. AC-3 and E-AC-3 may omit configuration.
The packet source preserves the configuration bytes when supplied.

An interrupted preparation is discarded. Only an actual request can report an unexpected interruption as a network failure.

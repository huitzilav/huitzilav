# Text sidecars

Sources are the [sidecar design](../sidecar-subtitles.md), the project's own SRT tolerance
choices and [WebVTT §6](https://www.w3.org/TR/webvtt1/#parsing). Tests are in
`huitzil-container/tests/subtitles.rs`. All fixture text was written for these tests.

| ID | Source | Behaviour and reason | Test |
|---|---|---|---|
| SUB-D01 | Detection, WebVTT §6.1 | Check existing formats first. Recognise the WEBVTT signature line or an SRT timing line after optional blank lines and an optional decimal index. | tiny_detection |
| SUB-D02 | SRT, packets | Accept CR, LF, CRLF, long or single-digit hours, comma or period and one to three fraction digits. Ignore position suffixes and recognise a numbered cue after a missing blank line. Preserve tags and join text with LF. Drop empty cues. Sort by start then source position. Use millisecond timestamps, the timing line byte offset and the latest end as track duration. | srt_packets |
| SUB-D03 | Damaged input | Skip malformed and reversed cues and resume at subsequent timings. Keep at most 1024 diagnostics. | recover_bad_cues |
| SUB-D04 | WebVTT §§6.1, 6.3 | Normalise line endings, replace NUL and invalid UTF-8, allow omitted hours and require three fractional digits. Keep the header and pre-cue STYLE and REGION blocks. Skip NOTE. If settings or identifier are present, emit BlockAdditional ID 1 as ASCII-trimmed settings LF identifier LF (UTF-8, draft codec §5.4.4). | vtt_blocks |
| SUB-D05 | File clock | Ignore and diagnose X-TIMESTAMP-MAP. The host controls offsets. | timestamp_map |
| SUB-D06 | Text encoding | For non-Unicode SRT use the requested Windows code page or 1252. Include the encoding name in the diagnostic. Reject unknown page numbers. | legacy_pages |
| SUB-D07 | Text encoding | A UTF-8 or UTF-16 LE/BE mark takes precedence in both formats. Otherwise prefer valid UTF-8. | unicode_precedence |
| SUB-D08 | Seeking | Land at the exact requested microsecond even on forward-only input. Emit every event ending strictly later in start order, including earlier active events. | seek_filter |
| SUB-D09 | Reading | Hint the known range with Now, read once at open and enforce encoded byte, event count and decoded packet limits. | bounded_load |
| SUB-D10 | Packets, MKV-B11/B12 and MKV-D25 | Sidecar and muxed SubRip have identical text, start and duration in the same time base. | matroska_equivalence |

To regenerate the black-box reference in `crates/huitzil-container/tests/fixtures/subtitles`, run

```sh
ffmpeg -y -v error -i cues.srt -map 0:s -c:s copy -fflags +bitexact cues.mkv
ffprobe -v error -show_format -show_streams -show_chapters -show_packets -show_data_hash adler32 -of json cues.mkv > cues.mkv.ffprobe.json
```

## ASS and SSA

The [Matroska subtitle mapping](https://www.matroska.org/technical/subtitles.html)
defines the header and block layout. The tolerance and recovery choices below are
the project's own. The embedded font encoding follows the SSA v4 description. All font bytes are synthetic.

| ID | Source | Behaviour and reason | Test |
|---|---|---|---|
| SUB-D11 | Own choice, text encoding | Match a whole Script Info section line ignoring ASCII case after BOM, blanks and semicolon comments. Use the SRT fallback policy. | ass_detection |
| SUB-D12 | Matroska mapping, own choice, Matroska track mapping | Use Ass for both versions. Map Dialogue fields by Format, defaulting to standard order. SSA Marked gives layer zero. Preserve commas in final Text. Ignore other event kinds. | ssa_layout |
| SUB-D13 | Own choice, seeking | Count Dialogue lines including damaged ones for zero-based ReadOrder. Require hours, two-digit minutes and seconds and 1–3 fraction digits. Diagnose and skip bad or reversed times. Keep empty Text because the other packet fields remain valid. Sort by start then position and apply SUB-D08. | ass_timing |
| SUB-D14 | Matroska mapping, own choice | Emit UTF-8 lines with LF through the Events preamble and Format. Move later styles before Events. Exclude Fonts and Graphics because fonts have an attachment API and graphics are unsupported. | ass_header |
| SUB-D15 | SSA v4 encoding, own choice | Accept 1–80 encoded characters per nonblank line, values 33–96, six high-first bits each. Final groups of two or three yield one or two bytes. Only known whole section headers interrupt Fonts. Skip and diagnose damaged fonts individually. Apply Matroska count and read-size limits. Label ttf, otf and ttc as font/ttf, font/otf and font/collection, otherwise application/octet-stream. | ass_fonts |
| SUB-D16 | Own choice, font names | Use each style section’s Fontname column (second by default) and nonempty `\fn` overrides inside Text braces. Trim and remove a vertical @ prefix. Compare Unicode lowercase names and keep the first spelling. | ass_names |
| SUB-D17 | Matroska mapping and black-box mux below | For this LF fixture the header, including the final LF, matches byte for byte. Compare packet bytes, millisecond timestamps and durations. Source positions necessarily differ. | matroska_equivalence |

Regenerate the ASS reference in the same fixture directory with
`ffmpeg -loglevel error -i sample.ass -map 0 -c copy -bitexact sample.mkv`.
Inspect the header with `ffprobe -v error -show_entries stream=extradata -show_data sample.mkv`.

## Standalone SUP

Format facts come from the section on SUP facts in [provenance.md](../provenance.md).
Tests are in `huitzil-container/tests/sup.rs` unless indicated.

| ID | Source | Behaviour and reason | Test |
|---|---|---|---|
| SUB-D18 | Segment prefix | After existing detectors, require PG and a composition header with room for the state. Check the next PG at the declared boundary when both bytes are available. | detection |
| SUB-D19 | Matroska mapping | One HdmvPgs subtitle track with no extradata and nonzero canvas dimensions from the first composition. Strip each ten-byte prefix and keep type, size and payload through the zero-length end, including unknown framed types. Use the first prefix offset, composition PTS for both times, zero duration and key flags for states 0x40 and 0x80. | packet, mux |
| SUB-D20 | Clock | Use 1/90000 ticks. Add the unsigned 32-bit difference from the first PTS to that first PTS. This handles a wrap consistently during playback and random probes for streams spanning less than one clock period (about 13.26 hours). | wrap |
| SUB-D21 | Open budget | On seekable input of known size, read at most 64 KiB from the end in one extra request. Report the last verified composition time as duration. Leave it unknown after a short tail read or when no composition is found. | tail, wrap |
| SUB-D22 | Damaged framing | Discard the set and report this rule on bad magic or length. Scan up to max_resync_scan for a known header followed at its declared boundary by another known header or EOF. Bound assembled bytes by max_packet_size. | damage, limits |
| SUB-D23 | Missing end | A new composition drops and diagnoses the previous unfinished set. `SupIter` reports it as damaged. | replacement, sup_drops_unfinished_sets |
| SUB-D24 | EOF | Drop and diagnose a trailing unfinished set, `SupIter` too. | unfinished, sup_drops_unfinished_sets |
| SUB-D25 | Seek | Signal a zero-length SeekTarget. When the first and last times span a positive interval, estimate the first byte position by linear interpolation. Bisect thereafter. Verify compositions as for resync. Start each probe at 64 KiB. Walk left in adjacent windows doubling up to 512 KiB across gaps or normal sets, reusing buffered bytes to verify headers across boundaries. Land on the last standalone set at or before the target. At max_sup_seek_probes or max_sup_seek_bytes (64 windows or 16 MiB by default), use the best eligible set seen, otherwise the first set. Hint the landing window and return its composition time. | seek, aligned_seek, seek_budget, large_objects, half_megabyte_objects, long_normal_runs |
| SUB-D26 | Stream contract | Forward-only and unknown-size inputs need reopen. Resume with the supplied timeline. Preserve buffered segments through interrupted reads and searches. | forward, interrupt_tests.rs sup_interrupt |
| SUB-D27 | [Matroska subtitle page](https://www.matroska.org/technical/subtitles.html), WebVTT §6.4 | Times inside a WebVTT cue count from the start of the cue in every packet, as Matroska demands. In a file they count from the start of the film, so the reader converts them, one before the start of its cue to zero. They then move along when the host shifts the packets, for example by X-TIMESTAMP-MAP. A tag that isn't a valid time stays as it is. | word_times, vtt_word_times_move_with_the_cue |

To reproduce the reference, concatenate two copies of the SUP set generated by
`fuzz/make-seeds.sh` (the same bytes as `set(0, 128)` in the test) into `two-sets.sup`.
Run `ffmpeg -f sup -i two-sets.sup -map 0 -c copy pgs.mkv`. Compare the demuxed packet payloads.

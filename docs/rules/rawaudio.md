# Raw audio elementary streams

- **RAW-D01** Expose track 1 in sample ticks. ETSI TS 102 366 §§4.3.0–1,
  4.4.1 and E.1.2.0–2 define syncframes. As in TS-D29 each syncframe
  (including each dependent E-AC-3 substream) is a separate packet and
  advances the clock. Inspect up to eight E-AC-3 packets for Atmos.
  Count the bass channel once when AC-3 or E-AC-3 sets lfeon.
- **RAW-D02** ETSI TS 102 114 §5.3 and §§7.5.2–3 give core and extension
  sizes. Group the big-endian core and consecutive extension indices from
  zero, or use extension zero and its successors without a core. Use the
  core clock where present, otherwise the extension reference clock.
  Count one bass channel for core LFF 1 or 2. Keep the base count for 0, reserved 3 or a ten-byte probe.
- **RAW-D03** Require a matching second frame after losing alignment or
  skipping leading garbage. Report the first discarded byte and stop at
  `max_resync_scan`. Skip buffered non-candidates only where eleven bytes are
  available, stopping for TAG and APETAGEX and preserving the refill boundary. Retain at most 1024 pending diagnostics.
  For ADTS and MPEG audio, require eleven sync bits and a third byte other than `FF`.
- **RAW-D04** Dolby TrueHD High-Level Bitstream Description §§2.3, 3.1,
  4.1–4.2 and Table 10 define access units, timing and channel assignment.
  Count one packet per unit. Only major syncs permit entry. Accept the
  legacy MLP BB signature with its rate nibble in the following byte.
- **RAW-D05** PTS and DTS start at zero and advance by header samples.
  TrueHD/MLP, DTS with extension substreams and DTS-UHD use a variable
  rate index. Other streams (including AC-3 and E-AC-3) use the opening
  bytes/sample ratio while it remains constant across probed and indexed
  frames. Fixed bytes per frame map byte offsets directly to frame numbers,
  so scaling synchronized offsets gives exact sample times for intact CBR.
  Forward-only inputs need reopening.
- **RAW-D06** Estimate duration at open from known size after leading tags
  and up to 256 frames (stop after reaching 256 KiB). Variable rates,
  trailing tags and damage can bias this estimate. Count samples to EOF
  on a full drain or explicit `scan_duration()` (`huitzil-probe --exact-duration`).
  For variable rates, a seek beyond the indexed prefix extends it through
  the requested sample, without clamping to estimated duration. Read headers
  at frame boundaries and skip payloads by length. Opening and contiguous
  packet reads also extend the prefix. Binary-search the last retained key
  at or before the target. Keys are TrueHD/MLP major syncs, UHD syncs and
  every other codec's complete frames. At 2^20 entries halve the table
  and double the key stride (16 MiB of offset/sample pairs at most).
- **RAW-D07** Retain TS-D29 ADTS and MPEG layer I–III framing. Build ASC
  from object type, rate index and channel configuration using the existing
  LATM packing convention. Count 1024 samples per ADTS raw block. Skip a
  leading ID3v2 tag including any footer (ID3v2.4 Structure §§3.1, 3.4,
  6.2). Stop at a trailing ID3v1 block or APE tag marker. Xing/Info frames
  remain packets and no TOC is assumed.
- **RAW-D08** ETSI TS 103 491 §§5.2.3.1, 6.4.3–14 define DTS-UHD variable
  fields, sync words, clock, sample multiplier and chunk navigation. Add
  metadata and audio chunk lengths to the FTOC length. Inherit presentation
  and chunk state between sync frames. Channel count is unknown for UHD.
- **RAW-D09** Limit lazy scans to `max_raw_index_scan_bytes` (default
  1 GiB of frame spans, cumulative, excluding playback and open). On
  exhaustion, invalid framing or read failure, retain the prefix and emit
  this diagnostic once to mark subsequent estimated landings outside it.
  Use the opening ratio there and for CBR, counting nearby targets from
  origin or backing off 64, 256 or 1024 frame durations and refining for
  up to 2048 frames. Explicit duration scans return no exact value on
  failure. Propagate interrupts and aborts. Retry from the first unfinished
  frame without disturbing playback or discarding completed entries.

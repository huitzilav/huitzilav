# DVB bitmap subtitles

The source is ETSI EN 300 743 V1.6.1. Tests in `huitzil-subtitles/src/dvb/tests.rs` build the segments by hand.

| ID | Source | Behaviour and reason | Test |
|---|---|---|---|
| DVB-D01 | §§5.1.2, 7.1, 7.2.6, 8.2, TS-D14, TS-D30, MKV-B12 | Accept bare segments and the PES prefix and terminator. Read big-endian composition and ancillary IDs when present, otherwise accept the track's segments together. Only objects, CLUTs and the end marker may come from a separate ancillary page. Keep object positions across packets at one PTS until the end marker or a new composition. | pages_and_packets |
| DVB-D02 | §§5.1.1, 5.1.5, 5.3, 8.4.3 | Keep region indices, including hidden regions, across updates and acquisition points. Use the background code on first allocation or a size or depth change, then fill only when requested. A mode change clears regions and CLUTs but keeps the display definition, which can precede the page. | cumulative_regions |
| DVB-D03 | §§5.1.1, 5.4.1, 7.2.2 | Use the display set PTS plus the latest timeout, including zero, even for an update without a page segment. Container durations can describe only part of a service update. Erase only the visible page at expiry. | timeout_and_refresh |
| DVB-D04 | §§7.2.4, 10, IMG-D04 | Start each depth with its own default colours. Round percentages to bytes, zero-fill missing low bits in reduced entries and round opacity from (256 − T) / 256. Y zero overrides T. Apply every indicated depth where the index fits. | default_and_defined_colours |
| DVB-D05 | §§7.2.5, 9, 10 | Start each field with default maps so a field also decodes independently when repeated. Check non-modifying entry 1 after mapping to the region CLUT. Clip runs at the region edge and consume the string up to its terminator. | fields_and_maps |
| DVB-D06 | §§5.2, 7.2.1–3, damaged input | Allow 1,310,720 stored indices (320 KiB at two bits each), 4,096 placements per set, and per packet 4,096 segments, 2 MiB input, 2 MiB of field data counting repeats and 5,242,880 pixel writes. This bounds repeated fills and reuse of a single object. Reject invalid dimensions, truncated structures and exhausted budgets and clear partial state. | damage_and_limits |
| DVB-D07 | §5.1.6, image reuse | Apply received changes even if versions repeat. Expand only dirty visible regions and compare the resulting bytes before replacing an allocation so repeated fills and changes to unused colours cost no new upload. | reuse_and_recolour |

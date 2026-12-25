# Native FLAC
- FLAC-D01 (RFC 9639 §§8.1–8.8, ID3v2.4 §3). Skip a leading synchsafe tag. Require STREAMINFO first and expose its 34 bytes. Ignore unrelated blocks.
- FLAC-D02 (RFC 9639 §§9.1, 9.3). Check header CRC-8 and frame CRC-16, diagnose discarded bytes. Fixed frame numbers multiply by STREAMINFO maximum block size. Variable blocks encode sample offsets.
- FLAC-D03 (§8.5.1). Seek from a preceding relative seek point or cached frame and scan under the raw index budget.

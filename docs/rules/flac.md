# Native FLAC
- FLAC-D01 (RFC 9639 §§8.1–8.8, ID3v2.4 §3). Skip a leading synchsafe tag. Require STREAMINFO first and expose its 34 bytes. Ignore unrelated blocks.
- FLAC-D02 (RFC 9639 §§9.1, 9.3). Check header CRC-8 and frame CRC-16, diagnose discarded bytes. Sound can look like a header with a valid CRC-8, about once in 16 MB, so a frame ends at the first header where its CRC-16 is right. If there is none within twice the size without compression, drop the frame up to the first header. Reading again is limited to 1 MiB plus four times the position. Fixed frame numbers multiply by STREAMINFO maximum block size. Variable blocks encode sample offsets.
- FLAC-D03 (§8.5.1). Seek from a preceding relative seek point or cached frame and scan under the raw index budget.
- FLAC-D04 (§8.1). Load only STREAMINFO and as much of the seek table as the index can hold. Step over all other metadata, however large.

# Closed captions

FCC below means 47 CFR §15.119 in the 2007 edition. Byte tests are in
`crates/huitzil-subtitles/src/captions/tests.rs`. The film test is in
`crates/huitzil-subtitles/tests/captions.rs`.

| ID | Source | Behaviour and reason | Test |
|---|---|---|---|
| CC-D01 | ATSC A/72 Part 1 §7.4, ETSI TS 101 154 Annex B | Visit all AVC SEI and HEVC prefix and suffix SEI units. Jump by the indicated lengths or follow start codes. Remove escape bytes while reading messages. Only registered T.35 data with country B5, provider 0031, GA94 and type 3 carries these captions. Keep complete pairs even at a cut. | units_and_cuts |
| CC-D02 | ATSC A/53 Part 4 §6, ETSI TS 101 154 Table B.9 | Also read GA94 type 3 in MPEG-2 user data. Honour the process flag, pair count and valid bit. Only types 0 and 1 carry line 21. | fields_and_flags |
| CC-D03 | FCC (i), channel discovery | List each parity-checked command that selects a caption style or flips memories. Addresses, programme information and Text alone cannot identify a caption service. | fields_and_flags |
| CC-D04 | FCC (i), (j), packet timing choice | Require odd parity. Replace damaged letters with a block and discard controls with a damaged second byte. Ignore one adjacent repeat within 100 ms, even with bad first-byte parity if the second byte agrees. The time limit accounts for discarded padding. | parity_and_repeats |
| CC-D05 | FCC (c), (i), field two extensions | Bit 3 selects the second channel of either field. Accept 15 and 14 hex for field two commands before adding that bit. Skip Text until a caption style resumes. Skip field two programme data from 01–0E until 0F or a control. | services_and_text, reserved_pairs_do_not_switch_services |
| CC-D06 | FCC (d)–(f) | Load pop-on into hidden memory and paint directly into visible memory. Flip on EOC. Erase either page independently. Stop at the last column, allow four occupied rows per page and ignore writes on a fifth. Backspace and delete operate within a row. | memories_and_edits, backspace_keeps_preamble |
| CC-D07 | FCC (f)(1), drawing choice | Entering roll-up clears both pages. Move the window with its base, keeping it within the grid. Shrinking loses the top rows. Roll by one row on carriage return, in a single update to avoid continuous rendering. | roll_window |
| CC-D08 | FCC (g), W3C character tables, external FFmpeg tests | Translate the basic and special sets, leaving a hole for transparent space. Extended letters replace their single-byte fallback. | letters |
| CC-D09 | FCC (e), (h), (i), background extensions | Preambles select a row, indent and style. Tabs skip cells. Mid-row attributes consume a space. Italics keep the colour and colour ends italics. White uses the viewer’s ink. Apply solid backgrounds and black text to the preceding space and following letters. Half and fully transparent backgrounds fall back to the viewer’s settings. | addresses_and_attributes |
| CC-D10 | Decode order, bounded memory | Queue at most 4096 nonempty pairs of the selected field per packet. Use the previous PTS if absent, skipping untimed leading packets. Offer changes through the latest DTS or, without DTS, through the previous maximum PTS when a new maximum arrives. Drawing directly still drains all due pairs. Reset forgets both clocks. | order_and_storage |
| CC-D11 | FCC (d), (n)(12), proportional fonts | Use the middle 80% of both dimensions. Anchor unwrapped runs at their lower left after trimming spaces. Centre a single pop-on run within 1½ columns of centre, or single-part rows whose centres span at most one column on their shared midpoint. Keep at least one font height between occupied rows, moving the block down for a 5% top margin. | grid_and_spacing |
| CC-D12 | FCC (h), (j)–(k) | Blink on film half-seconds. Mixed runs keep their glyph widths while invisible. The rule gives no 16-second silence timeout. Gaps between digital packets alone do not erase memory. | flash_and_cache |
| CC-D13 | Renderer cost | Cache images by visible script including picture size. Empty screens and hidden edits need no renderer call. | flash_and_cache |
| CC-D14 | Generated films and external FFmpeg tests | Follow both fields through reordered pictures in Matroska, MP4 and MPEG-TS. Compare every change with its source picture relative to the first video timestamp. | films_in_picture_order |

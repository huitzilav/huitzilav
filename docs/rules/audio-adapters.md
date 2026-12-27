# Rules of the adapters for other sound decoders

The crate only connects the libraries. Their source code wasn't read, only their public documentation.

| Rule | Source | Behavior | Tests |
|---|---|---|---|
| ADA-D01 | Own choice | Refuse a track before the first packet if the library can't play it, so that the next codec gets its turn. | what_is_refused |
| ADA-D02 | The header fields of TS-D29 | Without settings expect an ADTS header in every packet. Open the library again when the profile, rate or channels change. Refuse frames with several blocks. | adts_headers, every_channel_in_its_place |
| ADA-D03 | Black-box test with `ffmpeg` | Put AAC channels into WAVE order by the places that the library names. Of two pairs in front it names the inner one like the outer one, so swap these. Leave the order alone and give no speaker mask if a place is unknown or taken twice. | every_channel_in_its_place |
| ADA-D04 | Own choice | Treat a packet with samples beyond 64 as damaged and reset the library, because the next packet would overlap with it. | damaged_packets_do_no_harm |
| ADA-D05 | Own choice, black-box test with `ffmpeg` | Play HE-AAC (versions 1 and 2) at its full rate and with both channels, also when the settings don't mention it, which ADTS headers never do. The first packet that has more than the settings say opens the library again with what it has. With one channel, look for parametric stereo in the first 32 packets. | he_aac_in_every_place, parametric_stereo |
| ADA-D10 | RFC 7845 §5.1, Opus in ISOBMFF §4.3.2 | Read `OpusHead` or the content of `dOps`. Accept channel mapping families 0 and 1 with the usual assignment only, and apply the output gain. | what_is_refused, the_gain_of_opus, every_channel_in_its_place |
| ADA-D11 | RFC 7845 §5.1.1.2, AUD-D01 | Put Opus channels into WAVE order. | every_channel_in_its_place |
| ADA-D20 | Own choice, black-box test | Decode every frame of a packet with `fdk-aac-rs`: one without a header of its own, otherwise at most 64. The library makes up frames without end from the rest of an xHE-AAC packet. Clear its input after each packet, except for LATM, where that loses the settings. | damaged_packets_do_no_harm, what_the_other_cannot |
| ADA-D21 | The library's documentation, black-box test | Switch off the limiter and loudness correction. Conceal errors with noise, because the default way delays all sound by a frame. | agrees_with_the_other_library |
| ADA-D22 | Black-box test with `ruaac` and `ffmpeg` | Ask for up to eight channels, since the library mixes down to six by default. Derive the speaker mask from the kind and number of each channel. Give no mask if one is unknown or they aren't in WAVE order. | agrees_with_the_other_library |
| ADA-D23 | Own choice | On a reset open the library again. For LATM tell it that the next packet is unrelated instead, because only some packets repeat the settings. | a_reset_starts_afresh |
| ADA-D24 | The library's documentation | Treat a packet as damaged if the library says that it made up a frame. The player then fills the gap as it does with every other codec. | damaged_packets_do_no_harm |

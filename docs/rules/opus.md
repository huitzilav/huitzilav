# Opus decoder rules (`OPU-D01` … `OPU-D09`)

The decoder in `crates/huitzil-audio/src/opus/` is a translation of [libopus](https://opus-codec.org) 1.6.1 and gives the same samples. The rules say what it does around that, and
where it differs. The tests are in `crates/huitzil-audio/src/opus/tests.rs`.

| Rule | Text | Source | Test |
|---|---|---|---|
| **OPU-D01** | The settings are an `OpusHead`, or the content of the `dOps` box of MP4 files, which has the other byte order and no name in front. Versions from 16 on refuse the track. The rate in the settings is that of the original, the sound always comes out at 48 kHz. | RFC 7845 §5.1, Opus in ISOBMFF §4.3.2 | `settings_in_files` |
| **OPU-D02** | Without settings the track has to have one or two channels. | Own choice | `without_settings` |
| **OPU-D03** | Mapping family 0 is for one or two channels, family 1 for up to eight. Family 1 without a table has the usual assignment, as in MPEG-TS. Any other table is used as it is, silent and repeated channels included. All other families refuse the track. | RFC 7845 §5.1.1, own choice | `settings_in_files`, `whole_streams_sound_like_libopus` |
| **OPU-D04** | Three and five to eight channels are put into WAVE order. | RFC 7845 §5.1.1.2, `AUD-D01` | `settings_in_files` |
| **OPU-D05** | The gain of the settings changes every sample once. libopus applies it twice to the 5 ms that it makes up when the coding changes between speech and music without a hint in the packet. | RFC 7845 §5.1 | `whole_streams_sound_like_libopus` |
| **OPU-D06** | A packet is damaged if the frames of any stream don't fit, or if the streams aren't equally long. Such a packet leaves the decoder as it was. | RFC 6716 §3.4, Appendix B | `packets`, `streams_of_different_length` |
| **OPU-D07** | A frame of at most one byte was left out by the encoder, usually in silence. The last sound goes on and fades. Before the first packet it is silent. An empty packet is damaged. | RFC 6716 §3.2.1, libopus | `whole_streams_sound_like_libopus`, `streams_of_different_length` |
| **OPU-D08** | The redundant copy of the packet before is skipped, because films don't arrive with single packets missing. Where one is missing, `AUD-D03` asks for silence. | Own choice | `whole_streams_sound_like_libopus` |
| **OPU-D09** | The padding is skipped unread. What libopus can put into it or do with neural networks when built for it isn't part of the translation. | RFC 6716 §3.2.5, own choice | `packets` |

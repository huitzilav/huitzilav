# Vorbis decoder rules (`VOR-D01` … `VOR-D11`)

The decoder in `crates/huitzil-audio/src/vorbis/` follows the
[Vorbis I specification](https://xiph.org/vorbis/doc/Vorbis_I_spec.html) of 4 July 2020 and was written from it alone. The rules say where the decoder made a choice, or
where the specification is easy to miss. A § is a section of it. The tests are in `crates/huitzil-audio/tests/`.

| Rule | Text | Source | Test |
|---|---|---|---|
| **VOR-D01** | The settings are the three headers with Xiph lacing. The comment header is skipped unread, so damage in it does no harm. The end of the packet in either of the others refuses the track. | `draft-ietf-cellar-codec-22` (`A_VORBIS`), §4.2; own choice | `headers_cut_short_are_refused` |
| **VOR-D02** | Three to eight channels are put into WAVE order. All their masks fit the speakers that Vorbis names: with four to six channels the rear ones are the WAVE back channels, with seven and eight the sides are the side channels. More than eight channels stay in the stored order, with layout 0. | §4.3.9 | `files_match_other_decoders` |
| **VOR-D03** | A tree of codewords has to be exactly full. The one exception is a single entry of one bit, where either value of the bit stands for it. | §3.2.1, errata 20150226 | `wrong_headers_are_refused`, `submaps.ogg` |
| **VOR-D04** | Everything the specification calls undecodable refuses the track. So do a partition whose size isn't a multiple of the book's dimensions, and a floor 0 with a rate or map size of 0, which its formula divides by. | §4.2, §6.2, §7.2.2, §8.3, §8.6.1 | `wrong_headers_are_refused` |
| **VOR-D05** | Floor 1 values are limited to their range at each step, not only at the end. That makes a difference for damaged packets alone. | §7.2.4 | fuzz target `audio_vorbis` |
| **VOR-D06** | A packet may end early. In the floors the whole packet is silent, in the residues what came before the end counts, down to the last vector. A codeword that is cut off doesn't count. | §2.1.8, §4.3.2, §8.6.2 | `packets_may_end_early`, `submaps.ogg` |
| **VOR-D07** | The overlap uses the slope that both blocks announce. If they don't agree, for example after a lost packet, it takes the short one, which fits into both. | §4.3.1; own choice | `damaged_packets` |
| **VOR-D08** | A packet with a reserved floor 0 book, or with samples above 10³⁰ or not a number, is an error. It then counts as a silent block, so the next packet gives as many samples as it would have. A packet that isn't audio, is empty or names an unknown mode is an error and changes nothing. | §4.3, §4.3.1, §6.2.2; own choice | `a_packet_that_cannot_be_decoded_counts_as_silence`, `packets_without_sound_change_nothing` |
| **VOR-D09** | Announced sizes are checked against the bits that are left. An ordered list of lengths is kept as at most 32 runs, whatever the number of entries. Vectors of lookup type 1 are put into tables up to 4 MiB per track and worked out when needed beyond that. | Own choice | `announced_sizes_are_not_trusted`, `large_book.ogg` |
| **VOR-D10** | A class word above the number of combinations is split like any other, by remainders. A partition of a type 2 residue may begin and end in the middle of a group of channels. When a packet ends inside a partition of a type 0 residue, its vectors up to there count. The reference library treats all three differently, and today's encoders write none of them. | §8.6.2, §8.6.5 | none |
| **VOR-D11** | The first packet after the start or a reset gives no samples. If the container says that this packet loses its start, as MKV does with `CodecDelay`, that start is what the decoder has left out already, so `AudioDecoder` cuts nothing from the next packet. | §4.3.8; number of samples from `ffmpeg` | `files_match_other_decoders`, `a_packet_without_samples_uses_up_its_lead_in` |

## Accuracy and references

The limit in the tests is 3 · 10⁻⁷, relative to the loudest sample if that is above full scale. For encoder-made files the reference is `ffmpeg`. It reads neither lookup type 2 nor books
with more than 2¹⁶ entries nor every floor 0 stream, so the hand-made files are compared with GStreamer's `vorbisdec`, which runs the
reference library. Both were only run as programs. The transform is compared with the direct sum in 64-bit arithmetic for all block sizes.

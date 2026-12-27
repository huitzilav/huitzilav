# Packet audio decoding

A frame here means one sample per channel. A FLAC frame holds a block of these.
The caller keeps the output vector and can reuse it for the next packet.

| Rule | Source | Behavior | Tests |
|---|---|---|---|
| AUD-D01 | RFC 9639 §9.1.3, own choice for PCM | Interleave in WAVE order at full scale 1. Default speaker masks for one through eight channels are 0x4, 0x3, 0x7, 0x33, 0x37, 0x3F, 0x70F and 0x63F. Other counts get zero. | masks, tones |
| AUD-D02 | Own choice | Try supporting codecs in order. Return the first error if all fail. The last NewExtradata in a packet replaces the settings before decoding. Retry the current codec first. After failure require fresh settings. | selection_and_cuts |
| AUD-D03 | Own choice | Report format changes relative to the track, then the last successful packet. Require whole frames, nonzero channels and rate. Clear output on error. Carry unused front cuts across packets, report the number removed from this packet, and apply end cuts only to this packet. On failure deduct the packet duration rounded to output frames from the pending front cut. Reset clears the cut. | selection_and_cuts |
| AUD-D04 | Own choice | Read packed PCM in either byte order. Centre unsigned 8-bit on 128. Scale it and signed 16/24/32-bit integers by the reciprocal of half the range. Convert 32/64-bit floats to f32 and silence non-finite results. Drop an incomplete final frame and reject packets with no complete frame. | pcm_formats |
| AUD-D05 | RFC 9639 §§9.1.8, 9.3 | Decode one FLAC frame. Check header CRC-8, zero padding and frame CRC-16. Ignore later bytes. | appendix_d, settings_and_damage |
| AUD-D06 | RFC 9639 §§8.2, 10.2–10.3, own choice | Accept bare STREAMINFO, native metadata with the signature or the dfLa payload. Complete headers need no settings. | settings_and_damage, damaged_audio |
| AUD-D07 | RFC 9639 §9.1 | Read fixed and variable blocks. Use explicit block size, rate, depth and channels from each frame, falling back to STREAMINFO for omitted rate and depth. Reject reserved codes and sizes above 65535. | header_codes, settings_and_damage, tones |
| AUD-D08 | RFC 9639 §§9.2.1–9.2.6, Appendix A | Decode constant and verbatim samples, fixed predictors of orders 0–4 and linear predictors of orders 1–32. Check each reconstructed sample before reuse. Restore wasted bits last. | predictors_and_escape, appendix_d |
| AUD-D09 | RFC 9639 §9.2.7 | Decode partitioned Rice residuals with four or five parameter bits, including escaped partitions of width zero. Require a residual in the first partition and magnitudes below 2³¹. | residual_limits, predictors_and_escape, appendix_d, tones |
| AUD-D10 | RFC 9639 §§4.2, 9.1.3 | Restore left/side, side/right and mid/side stereo. Allow a 33-bit side channel. Check the final pair against the frame depth. | wide_side, mid_side, tones |
| AUD-D11 | Own choice | The probe writes one track as extensible float WAV. Replace damaged packets with silence for their duration. Refuse existing paths and stop before a format change or RIFF size overflow. | decode_wav, damaged_audio, wav_limits |

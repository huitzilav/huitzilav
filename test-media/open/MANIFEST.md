# Synthetic demuxer fixtures

Generated with FFmpeg 9.0.2. Run `bash generate.sh [output-directory]` with
Fontconfig, Liberation Mono Regular, libx264, libx265 and libopus installed.
The sine and testsrc2 sources require no random seed. Encoder builds and
font versions can affect hashes.

The generated media and subtitle text have the same licence as the project, MPL-2.0.
The unmodified embedded Liberation Mono Regular remains under SIL OFL 1.1.
The copyright notice and terms from the liberation-mono-fonts package follow below.

Sizes and durations come from ffprobe 9.0.2 (-show_format -show_streams).
The sidecars have no reported container duration. Their last cue ends at 2.1 s.

| File | Feature | Codecs | Bytes | Seconds | SHA-256 |
|---|---|---|---:|---:|---|
| captions-hevc.mkv | CEA-608 CC1 and CC3, B-frames | hevc | 5848 | 4.000000 | 2cd73b9a013c02c461cca23eb4fa3e7d2f4fd21cdc79080c5242fe04e1302d0b |
| captions-mpeg2.ts | CEA-608 CC1 and CC3, B-frames | mpeg2video | 34780 | 4.000000 | 32039ee9f8a9b9e2166fea62a1e75c686b5ec6effc78066add9731e922edb7fd |
| captions.mkv | CEA-608 CC1 and CC3, B-frames | h264 | 3862 | 4.000000 | b886e2f443a2b50e8196fb1a4fec6739c3a5632d88a8d8f1c8b25d2906b50852 |
| captions.mov | CEA-608 CC1 in a track of its own | h264 + eia_608 | 5414 | 4.000000 | a2a31386354d476cdd437f0ce0b7b361b8df9d920cf151732a23395c5726d62d |
| captions.mp4 | CEA-608 CC1 and CC3, B-frames | h264 | 4478 | 4.000000 | f6faa7e4c646b31fd805c7193ed0ee05d8704bcc83bd980ab98d20245a0c88ac |
| captions.ts | CEA-608 CC1 and CC3, B-frames | h264 | 33840 | 4.000000 | 6269f434545c0206d697849ce0f611fee6679dcbb5e56d93f643d6c0e7b6ecba |
| visual.avi | AVI idx1 | mpeg4, mp3 | 75926 | 2.100000 | e73af2656ab9a6eb1d3581102012a9140ba373bf2248270f922c75562916724b |
| bframes.avi | AVI idx1, B-frames | h264, ac3 | 49862 | 2.256000 | a30899959e397a1fb9f3e8f2ac52ced8296b008d8dcca067fa21e4c942b76a27 |
| odml.avi | AVI OpenDML only | mjpeg, pcm_s16le | 202544 | 2.000000 | 2292087fdfb4aa4366039e8d0c90b6a7267a32563fd928d0a59f74f8ab06911f |
| table.flac | Synthetic audio | flac | 13978 | 0.320000 | 0d58c77bba183cf4443135ffd4dbd45a97e385c0c2787cfa1a8f6e6683742121 |
| tone.flac | Synthetic audio | flac | 13704 | 0.320000 | 725eeec1ddc9a79cc1ee6de838d63c3be230ffc14b1984d13933f243e6050f71 |
| flac.oga | Synthetic audio | flac | 5651 | 0.320000 | ba6b6edafdec74695885928cef455a4ca3108395f9de241183183795cb4b2e5e |
| vorbis.ogg | Synthetic audio | vorbis | 4167 | 0.320000 | 8ac4c44aa8b894a80e62f029f95a4cd2e1dfc42dfb206e6b86c0fe76e3069528 |
| tone.opus | Synthetic audio | opus | 3571 | 0.326500 | 175a243e40cb2842adea4d46205ae2c397c5056bdd87efb3405949234bec1196 |
| dts.wav | Synthetic audio | dts | 30778 | 0.320000 | 20059b18ae2e7b02de3474c1e4be7a0233e63418a91662812e0a9dbdd4bfa297 |
| float.wav | Synthetic audio | pcm_f32le | 61498 | 0.320000 | 2ca47a4c9064332c11bb7aa50b7f4fe52e59a6aef9520bea5ef782d63152b451 |
| pcm.wav | Synthetic audio | pcm_s16le | 31374 | 0.320000 | 8a9e3d09c6e36138c11fe64741c1da8b7691f57ec5a87d2c57e923020bc30896 |
| pcm24.wav | Synthetic audio | pcm_s24le | 46148 | 0.320000 | dfef15230d10f8e92c246edfb7698151485138f1984b7f94820b7f35d3a1e3a1 |
| rf64.wav | Synthetic audio | pcm_s16le | 30800 | 0.320000 | 89aa2685993e5badd28842ab10d3aee3b17a624c917b4430efc67e215bd0b64e |
| surround.wav | Synthetic audio | pcm_s16le | 184388 | 0.320000 | 35b257c5369b899ae14a107526fbf926f575df6bfbf5a26ed9e2cd0aec00b065 |
| avc-tff.mkv | Top field first | h264 | 55647 | 2.200000 | c907574235885630291f0b18d3366226801b10f1d3865d7e5877c1482b38fea9 |
| avc-tff.ts | Top field first | h264 | 70312 | 2.200000 | 3766ae5979ac32c183e7f6c75bf43a5eea4929c69f33fc62bd76ed69ad9a1d0b |
| avc.mkv | 24000/1001 | h264, aac | 60267 | 2.221000 | fc5633b170035cafe50edafbea7cb5eeeb21b1b635c3d8651c89720411b5477a |
| avc.mp4 | 24000/1001 faststart | h264, aac | 60878 | 2.210542 | 73066e50dc9e229f25bd93db3aba1a61fcdf0ebd1928ad0939b45bb2d8d3334e |
| avc.ts | 24000/1001 | h264, aac | 74448 | 2.231866 | 348be91fdc227bdcf8ba2188b83e00db39a1c1d284fde0969aa6d1de23feaa60 |
| dts.mkv | DTS core | dts | 213904 | 2.200000 | 6fd6d0627ffca20d4bfa71fc3f96b6c5d6cf55da9b7082767b22ef6d39f2da8a |
| dts.ts | DTS core | dts | 242332 | 2.197333 | ae2311cf8de65c39ec705e2aae18363829b9367141573f712c87229fad53ca4a |
| hevc.mkv | 24000/1001 | hevc, eac3 | 69240 | 2.211000 | e261a9e988917f4482824de570be7d67d0185fbf8dc56ddcac1c64417c0ed40c |
| hevc.mp4 | 24000/1001 faststart | hevc, eac3 | 69956 | 2.210542 | ecb5d47409df060a153d0a67c1c2ebf55c85e97af2ade8870463c8bbd64cbc0c |
| languages.mkv | eng default, fra forced, spa | aac, ac3, opus | 69974 | 2.221000 | b20f7bb3d95cd25bff60302f1679467267f8e0f7f6c9300b1dd036be28e72f78 |
| lines.mkv | SRT cues | h264, subrip | 40132 | 2.211000 | 62bdf0798a9bcea116a686c8dcca0367f63910e9bd29418727ff36255bb1da4e |
| lines.srt | SRT cues | subrip | 83 | — | 91d146bf34c71f7693c8881006cc17766bbf5cb2b4a65209c9944d817d7555a1 |
| signs.mkv | PGS cues | h264, hdmv_pgs_subtitle | 40778 | 2.211000 | 9c41d846f9219d5d389e8ec4c75bd2f03edb536622883e62c698fda6c28ff6e4 |
| signs.sup | PGS cues | hdmv_pgs_subtitle | 814 | — | 63b7e0e712d4231c7b9815a99d51ca4d09814f7c34a9145c2c7fcda522b09865 |
| mpeg2-tff.mkv | Top field first | mpeg2video | 103001 | 2.200000 | 41645dab54c4d3800c82a199fbb35d0d8781c7f42c59132dcd4ec4086ca76cf1 |
| mpeg2-tff.ts | Top field first | mpeg2video | 118440 | 2.200000 | 23ac572017ed6342bde2ddedb455cc80cbe1fe97a904a739b5e24f1c819d3102 |
| styled.ass | Styled ASS | ass | 677 | — | 1e016c383974cbd2fc59a331311e1bd242e6cb928a42e1e62c8e6c1c3c4acd39 |
| styled.mkv | Styled ASS and attached TTF | h264, ass, attachment | 360321 | 2.211000 | 669074336fd44e6002c731715c7aea1047ff069348847dba21dfc2c16d3bcadd |
| truehd.mkv | 5.1 | truehd | 324134 | 2.200000 | dbde935ef6fb35d98f48726ad2fc966df8000836e9d3280b23449d123013c3c7 |
| truehd.ts | 5.1 | truehd | 334264 | 2.180000 | 528deef940b656906c99b6957753388fbb10dafa2bcdf38656c962ee32b25542 |

Both interlaced MKVs have FieldOrder 9. Decoded frames in all four TFF files
report interlaced and top field first. The DTS MKV has one frame per block
(no lacing from this muxer). This build encodes TrueHD and DTS core only,
without Atmos metadata or DTS-HD MA extensions. The PGS signs are written by the script itself.

## Embedded font notice

```
Digitized data copyright (c) 2010 Google Corporation
	with Reserved Font Arimo, Tinos and Cousine.
Copyright (c) 2012 Red Hat, Inc.
	with Reserved Font Name Liberation.

This Font Software is licensed under the SIL Open Font License,
Version 1.1.

This license is copied below, and is also available with a FAQ at:
http://scripts.sil.org/OFL

SIL OPEN FONT LICENSE Version 1.1 - 26 February 2007

PREAMBLE The goals of the Open Font License (OFL) are to stimulate
worldwide development of collaborative font projects, to support the font
creation efforts of academic and linguistic communities, and to provide
a free and open framework in which fonts may be shared and improved in
partnership with others.

The OFL allows the licensed fonts to be used, studied, modified and
redistributed freely as long as they are not sold by themselves.
The fonts, including any derivative works, can be bundled, embedded,
redistributed and/or sold with any software provided that any reserved
names are not used by derivative works.  The fonts and derivatives,
however, cannot be released under any other type of license.  The
requirement for fonts to remain under this license does not apply to
any document created using the fonts or their derivatives.

 

DEFINITIONS
"Font Software" refers to the set of files released by the Copyright
Holder(s) under this license and clearly marked as such.
This may include source files, build scripts and documentation.

"Reserved Font Name" refers to any names specified as such after the
copyright statement(s).

"Original Version" refers to the collection of Font Software components
as distributed by the Copyright Holder(s).

"Modified Version" refers to any derivative made by adding to, deleting,
or substituting ? in part or in whole ?
any of the components of the Original Version, by changing formats or
by porting the Font Software to a new environment.

"Author" refers to any designer, engineer, programmer, technical writer
or other person who contributed to the Font Software.


PERMISSION & CONDITIONS

Permission is hereby granted, free of charge, to any person obtaining a
copy of the Font Software, to use, study, copy, merge, embed, modify,
redistribute, and sell modified and unmodified copies of the Font
Software, subject to the following conditions:

1) Neither the Font Software nor any of its individual components,in
   Original or Modified Versions, may be sold by itself.

2) Original or Modified Versions of the Font Software may be bundled,
   redistributed and/or sold with any software, provided that each copy
   contains the above copyright notice and this license. These can be
   included either as stand-alone text files, human-readable headers or
   in the appropriate machine-readable metadata fields within text or
   binary files as long as those fields can be easily viewed by the user.

3) No Modified Version of the Font Software may use the Reserved Font
   Name(s) unless explicit written permission is granted by the
   corresponding Copyright Holder. This restriction only applies to the
   primary font name as presented to the users.

4) The name(s) of the Copyright Holder(s) or the Author(s) of the Font
   Software shall not be used to promote, endorse or advertise any
   Modified Version, except to acknowledge the contribution(s) of the
   Copyright Holder(s) and the Author(s) or with their explicit written
   permission.

5) The Font Software, modified or unmodified, in part or in whole, must
   be distributed entirely under this license, and must not be distributed
   under any other license. The requirement for fonts to remain under
   this license does not apply to any document created using the Font
   Software.


 
TERMINATION
This license becomes null and void if any of the above conditions are not met.

 

DISCLAIMER
THE FONT SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND,
EXPRESS OR IMPLIED, INCLUDING BUT NOT LIMITED TO ANY WARRANTIES OF
MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT
OF COPYRIGHT, PATENT, TRADEMARK, OR OTHER RIGHT.  IN NO EVENT SHALL THE
COPYRIGHT HOLDER BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY,
INCLUDING ANY GENERAL, SPECIAL, INDIRECT, INCIDENTAL, OR CONSEQUENTIAL
DAMAGES, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING
FROM, OUT OF THE USE OR INABILITY TO USE THE FONT SOFTWARE OR FROM OTHER
DEALINGS IN THE FONT SOFTWARE.

```

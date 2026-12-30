// SPDX-License-Identifier: MPL-2.0
use crate::bits::BitReader;
use huitzil_core::CodecId;
pub(crate) enum FrameMatch {
    NeedMore,
    Complete(FrameInfo),
}

#[cfg_attr(not(feature = "mpegts"), allow(dead_code))]
pub(crate) struct FrameInfo {
    pub(crate) total_len: usize,
    pub(crate) payload_offset: usize,
    pub(crate) sample_rate: u32,
    pub(crate) channels: u16,
    pub(crate) samples: u64,
    pub(crate) keyframe: bool,
    pub(crate) refined_codec: Option<CodecId>,
    pub(crate) extradata: Option<Vec<u8>>,
}

/// AAC / ADTS frame parser (TS-D29 / TS-B29).
#[cfg(feature = "mpegts")]
pub(crate) fn parse_adts_frame(data: &[u8]) -> Option<FrameMatch> {
    parse_adts_frame_mode::<false>(data)
}
pub(crate) fn parse_adts_frame_mode<const HEADER: bool>(data: &[u8]) -> Option<FrameMatch> {
    if data.len() < 7 {
        if data.len() >= 2 && data[0] == 0xFF && (data[1] & 0xF6) == 0xF0 {
            return Some(FrameMatch::NeedMore);
        }
        if data.len() == 1 && data[0] == 0xFF {
            return Some(FrameMatch::NeedMore);
        }
        return None;
    }
    if data[0] != 0xFF || (data[1] & 0xF6) != 0xF0 {
        return None;
    }
    let sf_idx = usize::from((data[2] >> 2) & 0x0F);
    const ADTS_SR: [u32; 13] = [
        96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
    ];
    let sample_rate = *ADTS_SR.get(sf_idx)?;
    let ch_cfg = ((data[2] & 0x01) << 2) | (data[3] >> 6);
    let channels: u16 = match ch_cfg {
        1..=6 => u16::from(ch_cfg),
        7 => 8,
        _ => 2,
    };
    let frame_len = (usize::from(data[3] & 0x03) << 11)
        | (usize::from(data[4]) << 3)
        | usize::from(data[5] >> 5);
    let header_len = if (data[1] & 0x01) == 0 { 9 } else { 7 };
    if frame_len < header_len {
        return None;
    }
    if !HEADER && data.len() < frame_len {
        return Some(FrameMatch::NeedMore);
    }
    let num_blocks = u64::from(data[6] & 0x03) + 1;
    Some(FrameMatch::Complete(FrameInfo {
        total_len: frame_len,
        payload_offset: 0,
        sample_rate,
        channels,
        samples: 1024 * num_blocks,
        keyframe: true,
        refined_codec: None,
        extradata: None,
    }))
}

/// AC-3 / E-AC-3 frame parser (TS-D29 / TS-B29).
#[cfg(feature = "mpegts")]
pub(crate) fn parse_ac3_eac3_frame(data: &[u8]) -> Option<FrameMatch> {
    parse_ac3_eac3_frame_mode::<false>(data)
}
pub(crate) fn parse_ac3_eac3_frame_mode<const HEADER: bool>(data: &[u8]) -> Option<FrameMatch> {
    if data.len() < 6 {
        if data[0] == 0x0B && (data.len() == 1 || data[1] == 0x77) {
            return Some(FrameMatch::NeedMore);
        }
        return None;
    }
    if data[0] != 0x0B || data[1] != 0x77 {
        return None;
    }
    let bsid = data[5] >> 3;
    if bsid > 16 {
        return None;
    }
    if bsid <= 10 {
        // AC-3 (ATSC A/52 §5.4)
        let fscod = usize::from(data[4] >> 6);
        let frmsizecod = usize::from(data[4] & 0x3F);
        if fscod >= 3 || frmsizecod >= 38 {
            return None;
        }
        const AC3_SR: [u32; 3] = [48000, 44100, 32000];
        const AC3_WORDS: [[usize; 3]; 38] = [
            [64, 69, 96],
            [64, 70, 96],
            [80, 87, 120],
            [80, 88, 120],
            [96, 104, 144],
            [96, 105, 144],
            [112, 121, 168],
            [112, 122, 168],
            [128, 139, 192],
            [128, 140, 192],
            [160, 174, 240],
            [160, 175, 240],
            [192, 208, 288],
            [192, 209, 288],
            [224, 243, 336],
            [224, 244, 336],
            [256, 278, 384],
            [256, 279, 384],
            [320, 348, 480],
            [320, 349, 480],
            [384, 417, 576],
            [384, 418, 576],
            [448, 487, 672],
            [448, 488, 672],
            [512, 557, 768],
            [512, 558, 768],
            [640, 696, 960],
            [640, 697, 960],
            [768, 835, 1152],
            [768, 836, 1152],
            [896, 975, 1344],
            [896, 976, 1344],
            [1024, 1114, 1536],
            [1024, 1115, 1536],
            [1152, 1253, 1728],
            [1152, 1254, 1728],
            [1280, 1393, 1920],
            [1280, 1394, 1920],
        ];
        let frame_len = AC3_WORDS[frmsizecod][fscod] * 2;
        if !HEADER && data.len() < frame_len {
            return Some(FrameMatch::NeedMore);
        }
        let acmod = usize::from(*data.get(6)? >> 5);
        const AC3_CH: [u16; 8] = [2, 1, 2, 3, 3, 4, 4, 5];
        // TS-D29 / RAW-D01. lfeon follows zero, one or two 2-bit mix fields.
        let shift = match acmod {
            0 | 1 => 4,
            5 | 7 => 0,
            _ => 2,
        };
        let channels = AC3_CH[acmod] + u16::from((data[6] >> shift) & 1);
        Some(FrameMatch::Complete(FrameInfo {
            total_len: frame_len,
            payload_offset: 0,
            sample_rate: AC3_SR[fscod],
            channels,
            samples: 1536,
            keyframe: true,
            refined_codec: Some(CodecId::Ac3),
            extradata: None,
        }))
    } else {
        // E-AC-3 (ATSC A/52 Annex E)
        let frmsiz = (usize::from(data[2] & 0x07) << 8) | usize::from(data[3]);
        let frame_len = (frmsiz + 1) * 2;
        if !HEADER && data.len() < frame_len {
            return Some(FrameMatch::NeedMore);
        }
        let fscod = data[4] >> 6;
        let (sample_rate, num_blocks) = if fscod == 3 {
            let fscod2 = (data[4] >> 4) & 0x03;
            let sr = match fscod2 {
                0 => 24000,
                1 => 22050,
                2 => 16000,
                _ => return None,
            };
            (sr, 6u64)
        } else {
            let sr = match fscod {
                0 => 48000,
                1 => 44100,
                2 => 32000,
                _ => return None,
            };
            let numblkscod = (data[4] >> 4) & 0x03;
            let blocks = match numblkscod {
                0 => 1,
                1 => 2,
                2 => 3,
                _ => 6,
            };
            (sr, blocks)
        };
        let acmod = usize::from((data[4] >> 1) & 0x07);
        const EAC3_CH: [u16; 8] = [2, 1, 2, 3, 3, 4, 4, 5];
        let lfe = u16::from(data[4] & 0x01);
        Some(FrameMatch::Complete(FrameInfo {
            total_len: frame_len,
            payload_offset: 0,
            sample_rate,
            channels: EAC3_CH[acmod] + lfe,
            samples: num_blocks * 256,
            keyframe: true,
            refined_codec: Some(CodecId::Eac3),
            extradata: None,
        }))
    }
}

/// MPEG-1/2 Audio (MP1/MP2/MP3) frame parser (TS-D29 / TS-B29).
#[cfg(feature = "mpegts")]
pub(crate) fn parse_mpeg_audio_frame(data: &[u8]) -> Option<FrameMatch> {
    parse_mpeg_audio_frame_mode::<false>(data)
}
pub(crate) fn parse_mpeg_audio_frame_mode<const HEADER: bool>(data: &[u8]) -> Option<FrameMatch> {
    if data.len() < 4 {
        if data[0] == 0xFF && (data.len() == 1 || (data[1] & 0xE0) == 0xE0) {
            return Some(FrameMatch::NeedMore);
        }
        return None;
    }
    if data[0] != 0xFF || (data[1] & 0xE0) != 0xE0 {
        return None;
    }
    let version = (data[1] >> 3) & 0x03; // 0=2.5, 1=reserved, 2=2, 3=1
    let layer = (data[1] >> 1) & 0x03; // 1=L3, 2=L2, 3=L1
    let bitrate_idx = usize::from((data[2] >> 4) & 0x0F);
    let sr_idx = usize::from((data[2] >> 2) & 0x03);
    let padding = usize::from((data[2] >> 1) & 0x01);
    let mode = (data[3] >> 6) & 0x03;

    if version == 1 || layer == 0 || bitrate_idx == 0 || bitrate_idx == 15 || sr_idx == 3 {
        return None;
    }

    const SR_TABLE: [[u32; 3]; 3] = [
        [44100, 48000, 32000], // MPEG 1
        [22050, 24000, 16000], // MPEG 2
        [11025, 12000, 8000],  // MPEG 2.5
    ];
    let ver_row = match version {
        3 => 0,
        2 => 1,
        0 => 2,
        _ => return None,
    };
    let sample_rate = SR_TABLE[ver_row][sr_idx];

    const BR_V1_L1: [u32; 15] = [
        0, 32, 64, 96, 128, 160, 192, 224, 256, 288, 320, 352, 384, 416, 448,
    ];
    const BR_V1_L2: [u32; 15] = [
        0, 32, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384,
    ];
    const BR_V1_L3: [u32; 15] = [
        0, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
    ];
    const BR_V2_L1: [u32; 15] = [
        0, 32, 48, 56, 64, 80, 96, 112, 128, 144, 160, 176, 192, 224, 256,
    ];
    const BR_V2_L23: [u32; 15] = [0, 8, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160];

    let bitrate_kbps = match (version == 3, layer) {
        (true, 3) => BR_V1_L1[bitrate_idx],
        (true, 2) => BR_V1_L2[bitrate_idx],
        (true, 1) => BR_V1_L3[bitrate_idx],
        (false, 3) => BR_V2_L1[bitrate_idx],
        (false, 2 | 1) => BR_V2_L23[bitrate_idx],
        _ => return None,
    };
    let bitrate = bitrate_kbps * 1000;

    let (samples, frame_len, refined) = match layer {
        3 => (
            384u64,
            ((12 * bitrate / sample_rate) as usize + padding) * 4,
            CodecId::Mp1,
        ),
        2 => (
            1152u64,
            (144 * bitrate / sample_rate) as usize + padding,
            CodecId::Mp2,
        ),
        1 => {
            let s = if version == 3 { 1152u64 } else { 576u64 };
            let coef = if version == 3 { 144 } else { 72 };
            (
                s,
                (coef * bitrate / sample_rate) as usize + padding,
                CodecId::Mp3,
            )
        }
        _ => return None,
    };

    if frame_len < 4 {
        return None;
    }
    if !HEADER && data.len() < frame_len {
        return Some(FrameMatch::NeedMore);
    }
    let channels = if mode == 3 { 1 } else { 2 };
    Some(FrameMatch::Complete(FrameInfo {
        total_len: frame_len,
        payload_offset: 0,
        sample_rate,
        channels,
        samples,
        keyframe: true,
        refined_codec: Some(refined),
        extradata: None,
    }))
}

/// DTS / DTS-HD frame parser (TS-D29 / TS-B29).
#[cfg(feature = "mpegts")]
pub(crate) fn parse_dts_frame(data: &[u8]) -> Option<FrameMatch> {
    parse_dts_frame_mode::<false>(data)
}
pub(crate) const DTS_EXTENSION_SYNC: [u8; 4] = [0x64, 0x58, 0x20, 0x25];
/// Length of a DTS extension substream from its first ten bytes (ETSI TS 102 114 §7.4.1).
pub(crate) fn dts_extension_len(data: &[u8]) -> Option<usize> {
    let mut b = BitReader::new(data.get(..10)?.strip_prefix(&DTS_EXTENSION_SYNC)?);
    b.skip(10)?; // user byte, index
    let (header, length) = if b.flag()? { (12, 20) } else { (8, 16) };
    b.skip(header)?;
    Some(b.read_bits(length)? as usize + 1)
}
pub(crate) fn parse_dts_frame_mode<const HEADER: bool>(data: &[u8]) -> Option<FrameMatch> {
    if data.len() < 10 {
        if data.starts_with(&[0x7F, 0xFE, 0x80, 0x01][..data.len().min(4)]) {
            return Some(FrameMatch::NeedMore);
        }
        return None;
    }
    if data[0..4] != [0x7F, 0xFE, 0x80, 0x01] {
        return None;
    }
    // ETSI TS 102 114 §5.3:
    // After 32-bit sync: FTYPE(1), SHORT(5), CPF(1), NBLKS(7), FSIZE(14), AMODE(6), SFREQ(4)
    let mut br = BitReader::new(&data[4..]);
    let _ftype = br.read_bits(1)?;
    let _short = br.read_bits(5)?;
    let _cpf = br.read_bits(1)?;
    let nblks = br.read_bits(7)?;
    let fsize = (br.read_bits(14)? as usize) + 1;
    let amode = br.read_bits(6)?;
    let sfreq = br.read_bits(4)? as usize;

    if fsize < 96 {
        return None;
    }
    const DTS_SR: [u32; 16] = [
        0, 8000, 16000, 32000, 0, 0, 11025, 22050, 44100, 0, 0, 12000, 24000, 48000, 0, 0,
    ];
    let sample_rate = *DTS_SR.get(sfreq)?;
    if sample_rate == 0 {
        return None;
    }
    let samples = u64::from(nblks + 1) * 32;
    let channels: u16 = match amode {
        0 => 1,
        1..=4 => 2,
        5..=6 => 3,
        7..=8 => 4,
        9 => 5,
        _ => 6,
    };

    // TS-D29 / RAW-D02. LFF starts at bit 85. A ten-byte probe lacks it.
    let lff = data.get(10).map(|byte| (byte >> 1) & 3);
    let channels = channels + u16::from(matches!(lff, Some(1 | 2)));

    if !HEADER && data.len() < fsize {
        return Some(FrameMatch::NeedMore);
    }

    // Check for immediately following DTS-HD extension substream (0x64582025).
    let mut total_len = fsize;
    if !HEADER && data.len() >= fsize + 10 && data[fsize..].starts_with(&DTS_EXTENSION_SYNC) {
        let ext_len = dts_extension_len(&data[fsize..])?;
        if data.len() < fsize + ext_len {
            return Some(FrameMatch::NeedMore);
        }
        total_len = fsize + ext_len;
    }

    Some(FrameMatch::Complete(FrameInfo {
        total_len,
        payload_offset: 0,
        sample_rate,
        channels,
        samples,
        keyframe: true,
        refined_codec: None,
        extradata: None,
    }))
}

/// Dolby TrueHD access-unit parser (TS-D29 / TS-B29).
#[cfg(feature = "mpegts")]
pub(crate) fn parse_truehd_frame(
    data: &[u8],
    default_rate: u32,
    default_samples: u64,
) -> Option<FrameMatch> {
    parse_truehd_frame_mode::<false>(data, default_rate, default_samples)
}
pub(crate) fn parse_truehd_frame_mode<const HEADER: bool>(
    data: &[u8],
    default_rate: u32,
    default_samples: u64,
) -> Option<FrameMatch> {
    if data.len() < 4 {
        return Some(FrameMatch::NeedMore);
    }
    let au_words = (usize::from(data[0] & 0x0F) << 8) | usize::from(data[1]);
    let frame_len = au_words * 2;
    if frame_len < 8 {
        return None;
    }
    if !HEADER && data.len() < frame_len {
        return Some(FrameMatch::NeedMore);
    }
    let is_major_sync = data.len() >= 12 && data[4..8] == [0xF8, 0x72, 0x6F, 0xBA];
    let (sample_rate, samples, channels) = if is_major_sync {
        let sr_code = data[8] >> 4;
        let (sr, smp) = match sr_code {
            0 => (48_000, 40),
            1 => (96_000, 80),
            2 => (192_000, 160),
            8 => (44_100, 40),
            9 => (88_200, 80),
            10 => (176_400, 160),
            _ => (default_rate, default_samples),
        };
        (sr, smp, 6u16)
    } else {
        (default_rate, default_samples, 0)
    };
    Some(FrameMatch::Complete(FrameInfo {
        total_len: frame_len,
        payload_offset: 0,
        sample_rate,
        channels,
        samples,
        keyframe: is_major_sync,
        refined_codec: None,
        extradata: None,
    }))
}

#[cfg(test)]
mod lfe_tests {
    use super::*;

    #[test]
    fn ac3_lfe_after_optional_mix_fields() {
        for (mode, channels, mask) in [
            (0, 2, 16),
            (1, 1, 16),
            (2, 2, 4),
            (3, 3, 4),
            (4, 3, 4),
            (5, 4, 1),
            (6, 4, 4),
            (7, 5, 1),
        ] {
            for lfe in [0, 1] {
                let header = [0x0b, 0x77, 0, 0, 0, 0x40, (mode << 5) | (mask * lfe)];
                let Some(FrameMatch::Complete(f)) = parse_ac3_eac3_frame_mode::<true>(&header)
                else {
                    panic!("AC-3 mode {mode}");
                };
                assert_eq!(
                    (f.channels, f.total_len, f.samples),
                    (channels + u16::from(lfe), 128, 1536)
                );
            }
        }
    }

    #[test]
    fn dts_lfe_in_core_and_short_headers() {
        let mut frame = [0; 96];
        frame[..9].copy_from_slice(&[0x7f, 0xfe, 0x80, 1, 0xfc, 0x3c, 5, 0xf2, 0x74]);
        for (lff, channels) in [(0, 5), (1, 6), (2, 6), (3, 5)] {
            frame[10] = lff << 1;
            for (parsed, expected) in [
                (parse_dts_frame_mode::<true>(&frame[..10]), 5),
                (parse_dts_frame_mode::<true>(&frame[..11]), channels),
                (parse_dts_frame_mode::<false>(&frame), channels),
            ] {
                let Some(FrameMatch::Complete(f)) = parsed else {
                    panic!("DTS LFF {lff}")
                };
                assert_eq!((f.channels, f.total_len, f.samples), (expected, 96, 512));
            }
        }
    }
}

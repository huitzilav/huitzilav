// SPDX-License-Identifier: MPL-2.0
//! Frame duration derivation (MKV-B26), in-band extradata extraction (MKV-B29),
//! and TrueHD/MLP major-sync detection (MKV-B33).

use huitzil_core::CodecId;

pub(crate) use crate::xiph::{VorbisState, opus_packet_samples};
/// Extracts AAC frame length (960 or 1024 samples) from an `AudioSpecificConfig`.
pub(crate) fn aac_frame_samples_from_asc(asc: &[u8]) -> u32 {
    // AudioSpecificConfig: audioObjectType (5 bits, or 5+6 if 31), samplingFrequencyIndex (4 bits,
    // or 4+24 if 15), channelConfiguration (4 bits), GASpecificConfig.frameLengthFlag (1 bit).
    if asc.len() < 2 {
        return 1024;
    }
    let mut bit = 0usize;
    let aot = read_bits_msb(asc, bit, 5);
    bit += 5;
    if aot == 31 {
        bit += 6;
    }
    let sf_idx = read_bits_msb(asc, bit, 4);
    bit += 4;
    if sf_idx == 15 {
        bit += 24;
    }
    bit += 4; // channelConfiguration
    if bit < asc.len() * 8 && read_bits_msb(asc, bit, 1) == 1 {
        960
    } else {
        1024
    }
}

fn read_bits_msb(data: &[u8], bit_idx: usize, count: usize) -> u32 {
    let mut val = 0u32;
    for i in 0..count {
        let pos = bit_idx + i;
        if pos >= data.len() * 8 {
            break;
        }
        let b = (data[pos / 8] >> (7 - (pos % 8))) & 1;
        val = (val << 1) | u32::from(b);
    }
    val
}

/// Derives audio frame duration in samples for codecs without `BlockDuration`/`DefaultDuration` (MKV-B26).
pub(crate) fn derive_audio_frame_samples(
    codec: CodecId,
    data: &[u8],
    channels: u16,
    aac_frame_samples: u32,
    vorbis: Option<&mut VorbisState>,
) -> Option<u32> {
    match codec {
        CodecId::Opus => opus_packet_samples(data),
        CodecId::Vorbis => vorbis.and_then(|v| v.packet_samples(data)),
        CodecId::Pcm { bits, .. } => {
            let bytes_per_sample = u32::from(bits.div_ceil(8)).max(1);
            let ch = u32::from(channels).max(1);
            let stride = bytes_per_sample * ch;
            Some((data.len() as u32) / stride)
        }
        CodecId::Aac => Some(aac_frame_samples),
        CodecId::Ac3 => Some(1536),
        CodecId::Eac3 => eac3_frame_samples(data),
        CodecId::Dts => dts_core_frame_samples(data),
        CodecId::Mp1 | CodecId::Mp2 | CodecId::Mp3 => mpeg_audio_frame_samples(data),
        _ => None,
    }
}

/// E-AC-3 frame sample count from `fscod`/`numblkscod` (ATSC A/52 Annex E).
fn eac3_frame_samples(data: &[u8]) -> Option<u32> {
    if data.len() < 6 || data[0] != 0x0B || data[1] != 0x77 {
        return Some(1536);
    }
    let fscod = (data[4] >> 6) & 0x03;
    let blocks: u32 = if fscod == 3 {
        6
    } else {
        match (data[4] >> 4) & 0x03 {
            0 => 1,
            1 => 2,
            2 => 3,
            _ => 6,
        }
    };
    Some(blocks * 256)
}

/// DTS core frame sample count: `(NBLKS + 1) * 32` (ETSI TS 102 114 §5.3).
fn dts_core_frame_samples(data: &[u8]) -> Option<u32> {
    if data.len() < 6 {
        return None;
    }
    // 16-bit big-endian core sync: 7F FE 80 01
    if data[0..4] == [0x7F, 0xFE, 0x80, 0x01] {
        // NBLKS is 7 bits starting at bit 39 (byte 4 bit 0 .. byte 5 bits 7..2)
        let nblks = (u32::from(data[4] & 0x01) << 6) | u32::from(data[5] >> 2);
        return Some((nblks + 1) * 32);
    }
    None
}

/// MPEG-1/2 Layer I/II/III frame sample count from the 4-byte frame header.
fn mpeg_audio_frame_samples(data: &[u8]) -> Option<u32> {
    if data.len() < 4 || data[0] != 0xFF || (data[1] & 0xE0) != 0xE0 {
        return None;
    }
    let version = (data[1] >> 3) & 0x03; // 3 = MPEG1, 2 = MPEG2, 0 = MPEG2.5
    let layer = (data[1] >> 1) & 0x03; // 3 = Layer I, 2 = Layer II, 1 = Layer III
    match layer {
        3 => Some(384),
        2 => Some(1152),
        1 => Some(if version == 3 { 1152 } else { 576 }),
        _ => None,
    }
}

/// Extracts in-band extradata for MPEG-4 Part 2 Visual (bytes before first GOV `00 00 01 B3`
/// or VOP `00 00 01 B6`, MKV-B29).
pub(crate) fn extract_mpeg4_visual_extradata(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 4 {
        return None;
    }
    for i in 0..data.len() - 3 {
        if data[i] == 0
            && data[i + 1] == 0
            && data[i + 2] == 1
            && (data[i + 3] == 0xB3 || data[i + 3] == 0xB6)
        {
            if i > 0 {
                return Some(data[..i].to_vec());
            }
            return None;
        }
    }
    None
}

/// Extracts in-band extradata for MPEG-1/2 Video (sequence header `00 00 01 B3` through
/// immediately following extension `00 00 01 B5` up to the next start code, MKV-B29).
pub(crate) fn extract_mpeg12_extradata(data: &[u8]) -> Option<Vec<u8>> {
    if data.len() < 4 {
        return None;
    }
    let seq_start = data
        .windows(4)
        .position(|w| w == [0x00, 0x00, 0x01, 0xB3])?;
    let mut pos = seq_start + 4;
    let mut end = data.len();
    while pos + 3 < data.len() {
        if data[pos] == 0 && data[pos + 1] == 0 && data[pos + 2] == 1 {
            if data[pos + 3] == 0xB5 {
                pos += 4;
                continue;
            }
            end = pos;
            break;
        }
        pos += 1;
    }
    if end > seq_start {
        Some(data[seq_start..end].to_vec())
    } else {
        None
    }
}

/// Extracts width and height from an HDMV PGS Presentation Composition Segment (`0x16`, MKV-B29).
pub(crate) fn parse_pgs_dimensions(data: &[u8]) -> Option<(u16, u16)> {
    if data.len() >= 7 && data[0] == 0x16 {
        let w = u16::from_be_bytes([data[3], data[4]]);
        let h = u16::from_be_bytes([data[5], data[6]]);
        if w > 0 && h > 0 {
            return Some((w, h));
        }
    }
    None
}

/// Returns `true` if `data` starts with a Dolby TrueHD (`0xF8726FBA`) or MLP (`0xF8726FBB`)
/// major sync word at bytes `4..8` (MKV-B33).
#[inline]
pub(crate) fn is_truehd_mlp_major_sync(data: &[u8]) -> bool {
    if data.len() < 8 {
        return false;
    }
    let word = u32::from_be_bytes([data[4], data[5], data[6], data[7]]);
    word == 0xF872_6FBA || word == 0xF872_6FBB
}

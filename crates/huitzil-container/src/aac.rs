// SPDX-License-Identifier: MPL-2.0
//! Sample rates in the configuration of AAC tracks.
const RATES: [u32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];
/// Output rate of a configuration that starts with SBR or PS. The sample entry may hold the core rate instead.
pub fn explicit_sbr_rate(bytes: &[u8]) -> Option<u32> {
    let mut word = [0; 16];
    let n = bytes.len().min(16);
    word[..n].copy_from_slice(&bytes[..n]);
    let word = u128::from_be_bytes(word);
    let mut pos = 0;
    let mut bits = |count: usize| {
        pos += count;
        (pos <= n * 8).then(|| (word >> (128 - pos) & ((1 << count) - 1)) as u32)
    };
    if !matches!(bits(5)?, 5 | 29) {
        return None;
    }
    // Core rate, channels, then the output rate. Index 15 is followed by a 24-bit rate.
    if bits(4)? == 15 {
        bits(24)?;
    }
    bits(4)?;
    match bits(4)? {
        15 => bits(24).filter(|rate| *rate > 0),
        index => RATES.get(index as usize).copied(),
    }
}
/// Rate of a plain AAC-LC configuration.
pub fn lc_rate(bytes: &[u8]) -> Option<u32> {
    let [a, b, ..] = *bytes else { return None };
    if a >> 3 != 2 {
        return None;
    }
    // Index 15 is followed by a 24-bit rate.
    match (a & 7) << 1 | b >> 7 {
        15 => Some(u32::from_be_bytes(bytes.get(1..5)?.try_into().unwrap()) >> 7 & 0xffffff),
        index => RATES.get(usize::from(index)).copied(),
    }
}

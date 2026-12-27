// SPDX-License-Identifier: MPL-2.0
//! Sample rates in the configuration of AAC tracks.
const RATES: [u32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];
/// The first 16 bytes, which hold everything up to the rate of the SBR part.
struct Bits {
    word: u128,
    left: usize,
}
impl Bits {
    fn new(bytes: &[u8]) -> Self {
        let mut word = [0; 16];
        let n = bytes.len().min(16);
        word[..n].copy_from_slice(&bytes[..n]);
        Self {
            word: u128::from_be_bytes(word),
            left: n * 8,
        }
    }
    fn take(&mut self, count: usize) -> Option<u32> {
        self.left = self.left.checked_sub(count)?;
        let value = self.word >> (128 - count);
        self.word <<= count;
        Some(value as u32)
    }
    /// Index 15 is followed by a 24-bit rate.
    fn rate(&mut self) -> Option<u32> {
        match self.take(4)? {
            15 => self.take(24).filter(|rate| *rate > 0),
            index => RATES.get(index as usize).copied(),
        }
    }
}
/// Rate of the decoded sound, if the configuration settles it. The sample entry may hold the core rate instead.
/// AAC-LC at up to 24 kHz can carry SBR without saying so, and then the result is `None`.
pub fn output_rate(bytes: &[u8]) -> Option<u32> {
    let mut bits = Bits::new(bytes);
    match bits.take(5)? {
        // SBR or PS comes first: core rate, channels, then the output rate.
        5 | 29 => {
            bits.rate()?;
            bits.take(4)?;
            bits.rate()
        }
        2 => {
            let core = bits.rate()?;
            rate_after_lc(&mut bits, core).or((core > 24000).then_some(core))
        }
        _ => None,
    }
}
/// AAC-LC can name SBR after its own settings, which older decoders skip.
fn rate_after_lc(bits: &mut Bits, core: u32) -> Option<u32> {
    // With zero channels a list of speakers follows. It isn't read here.
    if bits.take(4)? == 0 {
        return None;
    }
    // Frame length, then a delay of 14 bits if the next bit is set
    bits.take(1)?;
    if bits.take(1)? == 1 {
        bits.take(14)?;
    }
    if bits.take(1)? == 1 || bits.take(11)? != 0x2b7 || bits.take(5)? != 5 {
        return None;
    }
    match bits.take(1)? {
        1 => bits.rate(),
        _ => Some(core),
    }
}
/// Rate of a plain AAC-LC configuration.
pub fn lc_rate(bytes: &[u8]) -> Option<u32> {
    let mut bits = Bits::new(bytes);
    (bits.take(5)? == 2).then(|| bits.rate())?
}

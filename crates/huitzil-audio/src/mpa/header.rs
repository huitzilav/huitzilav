// SPDX-License-Identifier: MPL-2.0 AND CC0-1.0
// Translated from https://github.com/lieff/minimp3 at 43ca0d8, put in the public domain by its authors under CC0.
use super::*;

#[derive(Clone, Copy)]
pub struct Header {
    pub layer: usize,
    pub rate: usize,
    pub channels: usize,
    pub mpeg1: bool,
    pub kbps: usize,
    pub joint: Option<usize>,
    pub samples: usize,
    pub start: usize,
    pub len: usize,
}
impl Header {
    pub fn format(self) -> AudioFormat {
        AudioFormat::new(self.rate as u32, self.channels as u16)
    }
    // When skipping a prefix, prefer a header confirmed by the next boundary.
    // A single complete frame may also have padding or a tag after it.
    pub fn first(data: &[u8]) -> Option<(Self, &[u8])> {
        let mut fallback = None;
        for (i, _) in data.iter().enumerate().filter(|&(_, &byte)| byte == 255) {
            let rest = &data[i..];
            if let Some(h) = Self::parse(rest) {
                if h.kbps == 0 && fallback.is_some() {
                    continue;
                }
                if i == 0 || rest.len() == h.len || Self::parse(&rest[h.len..]).is_some() {
                    return Some((h, rest));
                }
                fallback.get_or_insert((h, rest));
            }
        }
        fallback
    }
    pub fn parse(data: &[u8]) -> Option<Self> {
        let &[sync, flags, code, mode] = data.first_chunk()?;
        let version = flags >> 3 & 3;
        let layer = 4 - ((flags >> 1) & 3) as usize;
        let bitrate = (code >> 4) as usize;
        if sync != 255 || flags & 224 != 224 || version == 1 || layer == 4 || bitrate == 15 {
            return None;
        }
        let mpeg1 = version == 3;
        let rate = [44100, 48000, 32000].get((code >> 2 & 3) as usize)? >> (3 - version).min(2);
        let samples = match layer {
            1 => 384,
            3 if !mpeg1 => 576,
            _ => 1152,
        };
        let kbps = 2 * match (mpeg1, layer) {
            (true, 1) => [
                0, 16, 32, 48, 64, 80, 96, 112, 128, 144, 160, 176, 192, 208, 224,
            ],
            (true, 2) => [
                0, 16, 24, 28, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192,
            ],
            (true, _) => [0, 16, 20, 24, 28, 32, 40, 48, 56, 64, 80, 96, 112, 128, 160],
            (false, 1) => [0, 16, 24, 28, 32, 40, 48, 56, 64, 72, 80, 88, 96, 112, 128],
            _ => [0, 4, 8, 12, 16, 20, 24, 28, 32, 40, 48, 56, 64, 72, 80],
        }[bitrate];
        let slot = if layer == 1 { 4 } else { 1 };
        let padding = usize::from(code & 2 != 0) * slot;
        let len = if kbps == 0 {
            // Free format has no length. Confirm the spacing with a third header or the packet end.
            let matches =
                |h: &[u8]| h[0] == 255 && (h[1] ^ flags) & 254 == 0 && (h[2] ^ code) & 252 == 0;
            (6..=2304.min(data.len().saturating_sub(4)))
                .find(|&n| {
                    let h = &data[n..];
                    if !matches(h) {
                        return false;
                    }
                    let next = 2 * n - padding + usize::from(h[2] & 2 != 0) * slot;
                    next == data.len() || data.get(next..next + 4).is_some_and(matches)
                })
                .unwrap_or(data.len())
        } else {
            samples * kbps * 125 / rate / slot * slot + padding
        };
        let start = if flags & 1 == 0 { 6 } else { 4 };
        if len > data.len() || len <= start || len > 2304 {
            return None;
        }
        Some(Self {
            layer,
            rate,
            channels: if mode >> 6 == 3 { 1 } else { 2 },
            mpeg1,
            kbps,
            joint: (mode >> 6 == 1).then_some((mode >> 4 & 3) as usize),
            samples,
            start,
            len,
        })
    }
}

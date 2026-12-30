// SPDX-License-Identifier: MPL-2.0
//! Audio access unit classification (MKV-D41, MP4-D34, TS-D44).
use huitzil_core::AudioProfile::{self, *};
use huitzil_core::CodecId;

/// Inspect packet data without reading ahead (MKV-D42, MP4-D35, TS-D45).
pub fn audio_profile(codec: CodecId, frame: &[u8]) -> Option<AudioProfile> {
    match codec {
        CodecId::Dts => dts_profile(frame),
        CodecId::TrueHd => truehd_profile(frame),
        CodecId::Eac3 => eac3_profile(frame),
        _ => None,
    }
}

/// Classify the first TrueHD major sync. Minor syncs carry no presentation flag.
pub fn truehd_profile(frame: &[u8]) -> Option<AudioProfile> {
    // Dolby TrueHD High-Level Bitstream Description §§4.2.1–4.2.3.
    let start = frame
        .windows(4)
        .position(|w| w == [0xf8, 0x72, 0x6f, 0xba])?;
    let h = &frame[start..];
    if h.get(8..10)? != [0xb7, 0x52] {
        return None;
    }
    // §§4.3.9–10: include the optional extra words and §4.2.10 CRC.
    let extra = if h.get(25)? & 1 != 0 {
        2 * (1 + usize::from(h.get(26)? >> 4))
    } else {
        0
    };
    h.get(..28 + extra)?;
    // §§4.2.7–9, Table 13: bit 7 signals the 16-channel presentation.
    // All four extended_substream_info mappings include substream 3.
    match (h[16] >> 4, h[17] & 0x80 != 0) {
        (4, true) if extra != 0 => Some(TrueHdAtmos),
        (1..=4, false) => Some(TrueHd),
        _ => None,
    }
}

#[cfg(any(feature = "isobmff", test))]
pub(crate) fn dec3_profile(data: &[u8]) -> Option<AudioProfile> {
    // TS 102 366 F.6: each independent substream has 24 or 32 bits.
    let mut pos = 2;
    for _ in 0..=data.get(1)? & 7 {
        let sub = data.get(pos..pos + 3)?;
        if !(11..=16).contains(&(sub[0] >> 1 & 31)) {
            return None;
        }
        pos += if sub[2] & 0x1e == 0 { 3 } else { 4 };
    }
    // TS 103 420 C.3.1, C.3.2.2–3: extension A flag and complexity.
    match data.get(pos..)? {
        [flags, complexity, ..] if flags & 1 != 0 => (*complexity <= 16).then_some(Eac3Atmos),
        [flags] if flags & 1 != 0 => None,
        _ => Some(Eac3),
    }
}

/// Channels of the main programme from dac3 or dec3 (MP4-D48).
#[cfg_attr(not(any(feature = "matroska", feature = "isobmff")), allow(dead_code))]
pub(crate) fn dolby_channels(data: &[u8], eac3: bool) -> Option<u16> {
    let bsid = data.get(if eac3 { 2 } else { 0 })? >> 1 & 31;
    let (mode, extra) = if eac3 {
        // TS 102 366 F.6, first independent substream.
        let sub = data.get(2..5)?;
        let extra = if sub[2] & 0x1e == 0 {
            0
        } else {
            // Table F.6.1. Bits 0, 1, 4, 5 and 6 stand for two channels each.
            let places = u16::from(sub[2] & 1) << 8 | u16::from(*data.get(5)?);
            places.count_ones() + (places & 0x73).count_ones()
        };
        (sub[1], extra as u16)
    } else {
        // TS 102 366 F.4.
        (data.get(1)? >> 2, 0)
    };
    let known = if eac3 { 11..=16 } else { 0..=10 };
    let channels = [2, 1, 2, 3, 3, 4, 4, 5][usize::from(mode >> 1 & 7)];
    known
        .contains(&bsid)
        .then_some(channels + u16::from(mode & 1) + extra)
}

impl Bits<'_> {
    // TS 102 366 H.2.1.2.1 variable_bits.
    fn variable(&mut self, n: usize) -> Option<usize> {
        let mut value = 0usize;
        loop {
            value = value.checked_add(self.read(n)?)?;
            if !self.flag()? {
                return Some(value);
            }
            value = value.checked_add(1)?.checked_mul(1 << n)?;
        }
    }
    // TS 102 366 H.2.1.3.
    fn payload_config(&mut self) -> Option<()> {
        let offset = self.optional(12)?;
        if self.flag()? {
            self.variable(11)?;
        }
        if self.flag()? {
            self.variable(2)?;
        }
        self.optional(8)?;
        if !self.flag()? && (offset || self.optional(2)?) {
            self.skip(7)?;
        }
        Some(())
    }
    // TS 102 366 H.2.1.1–2, H.2.2.1–2. Bound all payloads by container_length.
    fn joc(mut self) -> Option<bool> {
        let size = self.read(16)?;
        self.end = self
            .pos
            .checked_add(size * 8)
            .filter(|end| *end <= self.end)?;
        if self.read(2)? != 0 {
            return None;
        }
        if self.read(3)? == 7 {
            self.variable(3)?;
        }
        let mut joc = false;
        loop {
            let id = self.read(5)?;
            if id == 0 {
                break;
            }
            if id == 31 {
                self.variable(5)?;
            }
            self.payload_config()?;
            let len = self.variable(8)?;
            self.skip(len.checked_mul(8)?)?;
            // TS 103 420 §8.2 Table 55: OAMD (11) can precede JOC (14).
            joc |= id == 14 && len > 0;
        }
        // TS 102 366 H.2.1.4, H.2.2.4.
        let lengths = [0, 8, 32, 128];
        let primary = lengths[self.read(2)?];
        let secondary = lengths[self.read(2)?];
        self.skip(primary + secondary)?;
        (primary != 0).then_some(joc)
    }
}

/// Inspect complete E-AC-3 syncframes, including dependent substreams.
pub fn eac3_profile(mut frame: &[u8]) -> Option<AudioProfile> {
    let mut profile = None;
    while !frame.is_empty() {
        // TS 102 366 E.1.2.1–2: syncword, strmtyp, frmsiz in words, bsid.
        let h = frame.get(..6)?;
        if h[..2] != [0x0b, 0x77]
            || h[2] >> 6 == 3
            || h[4] >> 4 == 15
            || !(11..=16).contains(&(h[5] >> 3))
        {
            return None;
        }
        let size = 2 * (1 + (usize::from(h[2] & 7) << 8) + usize::from(h[3]));
        if size < 8 {
            return None;
        }
        let (data, rest) = frame.split_at_checked(size)?;
        frame = rest;
        // H.2.2.1.1: search all bit alignments for the EMDF syncword.
        for pos in emdf_syncwords(data, 6) {
            let bits = Bits {
                data,
                pos,
                end: size * 8,
            };
            if bits.joc() == Some(true) {
                return Some(Eac3Atmos);
            }
        }
        profile = Some(Eac3);
    }
    profile
}

/// The bit after each EMDF syncword (5838 hex) in `data[from..]`. TS looks at every frame, and going
/// bit by bit took more time there than everything else. At each alignment another byte lies in
/// the middle of the word, so one look per byte finds the few places worth comparing.
fn emdf_syncwords(data: &[u8], from: usize) -> impl Iterator<Item = usize> {
    const WORD: u32 = 0x5838;
    /// How many bits of the word follow its middle byte, or 8 for a byte that is never there.
    const FOLLOW: [u8; 256] = {
        let mut table = [8; 256];
        let mut n = 0;
        while n < 8 {
            table[(WORD >> n & 0xff) as usize] = n;
            n += 1;
        }
        table
    };
    let middle = data.iter().enumerate().skip(from + 1);
    middle.filter_map(move |(i, &byte)| {
        let follow = u32::from(FOLLOW[usize::from(byte)]);
        if follow == 8 {
            return None;
        }
        let next = match data.get(i + 1) {
            Some(&next) => next,
            None if follow == 0 => 0,
            None => return None,
        };
        let three = u32::from_be_bytes([0, data[i - 1], byte, next]);
        (three >> (8 - follow) & 0xffff == WORD).then_some((i + 1) * 8 + follow as usize)
    })
}

struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    end: usize,
}
impl Bits<'_> {
    fn skip(&mut self, n: usize) -> Option<()> {
        self.pos = self.pos.checked_add(n)?;
        (self.pos <= self.end).then_some(())
    }
    fn read(&mut self, n: usize) -> Option<usize> {
        let start = self.pos;
        self.skip(n)?;
        let mut v = 0;
        for i in start..self.pos {
            v = v << 1 | usize::from(self.data.get(i / 8)? >> (7 - i % 8) & 1);
        }
        Some(v)
    }
    fn flag(&mut self) -> Option<bool> {
        Some(self.read(1)? != 0)
    }
    fn optional(&mut self, n: usize) -> Option<bool> {
        let present = self.flag()?;
        if present {
            self.skip(n)?;
        }
        Some(present)
    }
    fn mask_width(&mut self) -> Option<usize> {
        Some(4 * (1 + self.read(2)?))
    }
    fn speakers(&mut self, width: usize) -> Option<usize> {
        // TS 102 114, speaker activity mask. Paired positions contribute twice.
        let mask = self.read(width)?;
        Some((mask.count_ones() + (mask & 0xae66).count_ones()) as usize)
    }
    fn coefficients(&mut self, width: usize, bits: usize) -> Option<()> {
        let count = self.read(width)?.count_ones() as usize;
        self.skip(count * bits)
    }
}

// TS 102 114 Tables 7-5 through 7-7. Stop at the coding components,
// then advance by the descriptor length, including its padding.
fn asset(r: &mut Bits<'_>, static_fields: bool, mix: &[usize]) -> Option<(usize, u16)> {
    let start = r.pos;
    let end = start + (r.read(9)? + 1) * 8;
    let header_end = r.end;
    if end > header_end {
        return None;
    }
    r.end = end;
    r.skip(3)?;
    let mut channels = 0;
    let mut original = 0;
    let mut stereo = false;
    if static_fields {
        r.optional(4)?;
        r.optional(24)?;
        if r.flag()? {
            let bytes = r.read(10)? + 1;
            r.skip(bytes * 8)?;
        }
        r.skip(9)?;
        channels = r.read(8)? + 1;
        original = channels as u16;
        if r.flag()? {
            stereo = channels > 2 && r.flag()?;
            if channels > 6 && r.flag()? {
                channels += 6;
            }
            if stereo {
                channels += 2;
            }
            let width = if r.flag()? {
                let w = r.mask_width()?;
                r.skip(w)?;
                w
            } else {
                0
            };
            let mut sets = [0; 7];
            let sets = &mut sets[..r.read(3)?];
            for n in sets.iter_mut() {
                *n = r.speakers(width)?;
            }
            for &n in sets.iter() {
                let w = r.read(5)? + 1;
                for _ in 0..n {
                    r.coefficients(w, 5)?;
                }
            }
        } else {
            r.skip(3)?;
        }
    }
    let drc = r.optional(8)?;
    r.optional(5)?;
    if drc && stereo {
        r.skip(8)?;
    }
    if !mix.is_empty() && r.flag()? {
        r.skip(7)?;
        let custom = r.read(2)? == 3;
        r.skip(if custom { 8 } else { 3 })?;
        let per_channel = r.flag()?;
        for &n in mix {
            r.skip(if per_channel { 6 * n } else { 6 })?;
        }
        for &n in mix {
            for _ in 0..channels {
                r.coefficients(n, 6)?;
            }
        }
    }
    let mask = match r.read(2)? {
        0 => r.read(12)?,
        1 => 0x200,
        2 => 0x100,
        _ => 0,
    };
    r.pos = end;
    r.end = header_end;
    Some((mask, original))
}

// TS 102 114 Table 7-2.
pub(crate) fn extension(data: &[u8]) -> Option<(usize, usize, u16)> {
    let mut r = Bits {
        data,
        pos: 40,
        end: data.len().saturating_mul(8),
    };
    let index = r.read(2)?;
    let wide = r.flag()?;
    let width = if wide { 20 } else { 16 };
    let header = r.read(width - 8)? + 1;
    let size = r.read(width)? + 1;
    if size > data.len() || header > size {
        return None;
    }
    r.end = header.checked_sub(2)? * 8; // exclude CRC
    let static_fields = r.flag()?;
    let mut mix = [0; 4];
    let mut configs = 0;
    let mut assets = 1;
    if static_fields {
        r.skip(5)?;
        r.optional(36)?;
        let presentations = r.read(3)? + 1;
        assets = r.read(3)? + 1;
        let mut active = 0;
        for _ in 0..presentations {
            active += r.read(index + 1)?.count_ones() as usize;
        }
        r.skip(8 * active)?;
        if r.flag()? {
            r.skip(2)?;
            let w = r.mask_width()?;
            configs = r.read(2)? + 1;
            for n in &mut mix[..configs] {
                *n = r.speakers(w)?;
            }
        }
    }
    let mut total = header;
    for _ in 0..assets {
        total += r.read(width)? + 1;
    }
    if total > size {
        return None;
    }
    let mut mask = 0;
    let mut channels = 0;
    for _ in 0..assets {
        let (components, count) = asset(&mut r, static_fields, &mix[..configs])?;
        mask |= components;
        channels = channels.max(count);
    }
    Some((size, mask, channels))
}

/// Classify one big-endian DTS access unit without decoding its audio.
#[must_use]
pub fn dts_profile(mut frame: &[u8]) -> Option<AudioProfile> {
    // TS 103 491 §6.4.4.1, sync and non-sync frames.
    if matches!(
        frame.get(..4)?,
        [0x40, 0x41, 0x1b, 0xf2] | [0x71, 0xc4, 0x42, 0xe8]
    ) {
        return Some(DtsUhd);
    }
    let mut core = None;
    if frame.starts_with(&[0x7f, 0xfe, 0x80, 1]) {
        // TS 102 114 §5.3, FSIZE and EXT_AUDIO_ID / EXT_AUDIO.
        let mut r = Bits {
            data: frame,
            pos: 46,
            end: frame.len().saturating_mul(8),
        };
        let size = r.read(14)? + 1;
        if size < 96 {
            return None;
        }
        r.skip(20)?;
        let id = r.read(3)?;
        core = Some(match (r.flag()?, id) {
            (true, 0 | 6) => DtsEs,
            (true, 2) => Dts9624,
            _ => DtsCore,
        });
        frame = frame.get(size..)?;
    }
    let mut mask = 0;
    for _ in 0..4 {
        if frame.is_empty() {
            break;
        }
        if !frame.starts_with(&[0x64, 0x58, 0x20, 0x25]) {
            return None;
        }
        let (size, components, _) = extension(frame)?;
        mask |= components;
        frame = frame.get(size..)?;
    }
    if !frame.is_empty() {
        return None;
    }
    // Table 7-15. XLL alone does not establish a DTS:X presentation.
    if mask & 0x200 != 0 {
        Some(DtsHdMa)
    } else if mask & 0xa0 != 0 {
        Some(DtsHdHra)
    } else if mask == 0x100 && core.is_none() {
        Some(DtsExpress)
    } else if mask & 0x4a != 0 {
        Some(DtsEs)
    } else if mask & 4 != 0 {
        Some(Dts9624)
    } else {
        core.or((mask & 0x11 != 0).then_some(DtsCore))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn dolby_boxes() {
        let mut data = vec![0, 1, 32, 0, 2, 0, 32, 0, 0];
        assert_eq!(dec3_profile(&data), Some(Eac3));
        data.push(1);
        assert_eq!(dec3_profile(&data), None);
        data.push(16);
        assert_eq!(dec3_profile(&data), Some(Eac3Atmos));
        data[9] = 0;
        assert_eq!(dec3_profile(&data), Some(Eac3));
        for n in 0..9 {
            assert_eq!(dec3_profile(&data[..n]), None);
        }
    }

    #[test]
    fn dolby_box_channels() {
        // 5.1 and stereo at 48 kHz, then a reserved bsid.
        assert_eq!(dolby_channels(&[0x10, 0x3d, 0xe0], false), Some(6));
        assert_eq!(dolby_channels(&[0x10, 0x11, 0x40], false), Some(2));
        assert_eq!(dolby_channels(&[0x3e, 0x3d, 0xe0], false), None);
        // 5.1, then 5.1 with a dependent substream for the rear pair, then LFE2.
        assert_eq!(dolby_channels(&[0, 0, 32, 15, 0], true), Some(6));
        assert_eq!(dolby_channels(&[0, 0, 32, 15, 2, 2], true), Some(8));
        assert_eq!(dolby_channels(&[0, 0, 32, 15, 3, 0], true), Some(7));
        for (data, eac3) in [
            (&[0x10, 0x3d][..1], false),
            (&[0, 0, 32, 15], true),
            (&[0, 0, 32, 15, 2], true),
        ] {
            assert_eq!(dolby_channels(data, eac3), None);
        }
    }

    #[test]
    fn emdf_syncword_at_every_bit() {
        let slow = |data: &[u8], from: usize| {
            let bit = |i: usize| u32::from(data[i / 8] >> (7 - i % 8) & 1);
            (from * 8 + 16..=data.len() * 8)
                .filter(|&end| (end - 16..end).fold(0, |word, i| word << 1 | bit(i)) == 0x5838)
                .collect::<Vec<_>>()
        };
        let mut seed = 1u32;
        for at in 0..=96 {
            for fill in [Some(0), Some(0xff), None] {
                let mut data: Vec<u8> = (0..14)
                    .map(|_| {
                        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                        fill.unwrap_or((seed >> 24) as u8)
                    })
                    .collect();
                for i in 0..16 {
                    let (byte, mask) = ((at + i) / 8, 0x80 >> ((at + i) % 8));
                    data[byte] &= !mask;
                    if 0x5838 >> (15 - i) & 1 != 0 {
                        data[byte] |= mask;
                    }
                }
                for from in [0, 6] {
                    let found: Vec<_> = emdf_syncwords(&data, from).collect();
                    assert_eq!(found, slow(&data, from), "{at} {from}");
                    assert_eq!(found.contains(&(at + 16)), at >= from * 8);
                }
            }
        }
        for n in 0..8 {
            assert_eq!(emdf_syncwords(&[0x58; 8][..n], 6).count(), 0);
        }
    }

    #[test]
    fn dolby_packets() {
        let mut major = [0; 32];
        major[..4].copy_from_slice(&[0xf8, 0x72, 0x6f, 0xba]);
        major[8..10].copy_from_slice(&[0xb7, 0x52]);
        major[16] = 0x30;
        assert_eq!(truehd_profile(&major), Some(TrueHd));
        major[16] = 0x40;
        major[17] = 128;
        major[25] = 1;
        major[26] = 0x10;
        assert_eq!(
            truehd_profile(&[&[0; 4][..], &major].concat()),
            Some(TrueHdAtmos)
        );
        for n in 0..major.len() {
            assert_eq!(truehd_profile(&major[..n]), None);
        }
        let mut frame = [0; 24];
        frame[..6].copy_from_slice(&[11, 119, 0, 11, 0x34, 128]);
        assert_eq!(eac3_profile(&frame), Some(Eac3));
        let plain = frame;
        // H.2.1: version/key zero, ID 14, discard flag, one byte,
        // terminating ID 0 and eight primary protection bits.
        frame[8..19].copy_from_slice(&[0x58, 0x38, 0, 7, 3, 130, 2, 0, 2, 0, 0]);
        assert_eq!(eac3_profile(&[plain, frame].concat()), Some(Eac3Atmos));
        for n in 0..frame.len() {
            assert_eq!(eac3_profile(&frame[..n]), None);
        }
        frame[13] = 0xc2; // ID 15
        assert_eq!(eac3_profile(&frame), Some(Eac3));
        for codec in [CodecId::TrueHd, CodecId::Eac3, CodecId::Ac3] {
            assert_eq!(audio_profile(codec, &[255; 128]), None);
        }
    }
    use super::*;
    fn core(extension: u8) -> Vec<u8> {
        let mut frame = vec![0; 96];
        frame[..11]
            .copy_from_slice(&[0x7f, 0xfe, 0x80, 1, 0xfc, 0x3c, 5, 0xf2, 0x74, 0, extension]);
        frame
    }
    fn exss(mode: u8, mask: u16) -> Vec<u8> {
        // Short size fields, no static metadata, one six-byte descriptor.
        let mut frame = vec![0; 32];
        let mut bit = 0;
        for (value, width) in [
            (0x64582025u32, 32),
            (0, 11),
            (18, 8),
            (31, 16),
            (0, 1),
            (12, 16),
            (5, 9),
            (0, 5),
            (mode.into(), 2),
            (mask.into(), 12),
        ] {
            for i in (0..width).rev() {
                frame[bit / 8] |= (((value >> i) & 1) as u8) << (7 - bit % 8);
                bit += 1;
            }
        }
        frame
    }
    #[test]
    fn core_profiles() {
        for (id, expected) in [(0, DtsCore), (0x10, DtsEs), (0xd0, DtsEs), (0x50, Dts9624)] {
            assert_eq!(dts_profile(&core(id)), Some(expected));
        }
    }
    #[test]
    fn coding_components() {
        for (mode, mask, expected) in [
            (0, 0x200, DtsHdMa),
            (0, 0x220, DtsHdMa),
            (1, 0, DtsHdMa),
            (0, 0x20, DtsHdHra),
            (0, 0x80, DtsHdHra),
            (0, 0x100, DtsExpress),
            (2, 0, DtsExpress),
        ] {
            let ext = exss(mode, mask);
            assert_eq!(dts_profile(&ext), Some(expected));
            if expected != DtsExpress {
                assert_eq!(dts_profile(&[core(0x10), ext].concat()), Some(expected));
            }
        }
    }
    #[test]
    fn uhd() {
        for sync in [0x40411bf2u32, 0x71c442e8] {
            assert_eq!(dts_profile(&sync.to_be_bytes()), Some(DtsUhd));
        }
    }
    #[test]
    fn incomplete() {
        for frame in [core(0), exss(1, 0)] {
            for n in 0..frame.len() {
                assert_eq!(dts_profile(&frame[..n]), None);
            }
        }
        assert_eq!(dts_profile(&[0xff; 128]), None);
        let mut malformed = exss(1, 0);
        malformed[11] = 0xff;
        assert_eq!(dts_profile(&malformed), None);
    }
}

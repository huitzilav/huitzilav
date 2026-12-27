// SPDX-License-Identifier: MPL-2.0 AND CC0-1.0
// Translated from https://github.com/lieff/minimp3 at 43ca0d8, put in the public domain by its authors under CC0.
use super::{tables::*, *};

#[derive(Default, Clone, Copy)]
pub struct Granule {
    pub length: usize,
    pub pairs: usize,
    pub gain: i32,
    pub compress: usize,
    pub widths: &'static [u8],
    pub long: usize,
    pub kind: usize,
    pub mixed_bands: usize,
    pub regions: [usize; 2],
    pub books: [usize; 3],
    pub subgain: [usize; 3],
    pub preamp: bool,
    pub shift: usize,
    pub quad: bool,
    pub reuse: usize,
}
impl Granule {
    fn read(bits: &mut Bits, h: Header, reuse: usize) -> Option<Self> {
        let rate = match h.rate {
            8000 => 1,
            22050 => 2,
            24000 => 3,
            16000 => 4,
            44100 => 5,
            48000 => 6,
            32000 => 7,
            _ => 0,
        };
        let mut g = Self {
            length: bits.read(12)?,
            pairs: bits.read(9)?,
            gain: bits.read(8)? as i32 - 214,
            compress: bits.read(if h.mpeg1 { 4 } else { 9 })?,
            widths: &LONG[rate][..22],
            long: 22,
            reuse,
            ..Self::default()
        };
        if g.pairs > 288 {
            return None;
        }
        if h.joint.is_some_and(|m| m & 2 != 0) {
            g.gain -= 2
        }
        if bits.read(1)? != 0 {
            g.kind = bits.read(2)?;
            if g.kind == 0 {
                return None;
            }
            let mixed = bits.read(1)? != 0;
            if mixed {
                g.mixed_bands = if h.rate == 8000 { 4 } else { 2 };
            }
            g.regions = [8, 40];
            if g.kind == 2 {
                g.reuse = 0;
                if mixed {
                    g.long = if h.mpeg1 { 8 } else { 6 };
                    g.widths = &MIXED[rate][..g.long + 30];
                } else {
                    g.regions[0] = 9;
                    g.long = 0;
                    g.widths = &SHORT[rate][..39];
                }
            }
            g.books = [bits.read(5)?, bits.read(5)?, 0];
            g.subgain = [bits.read(3)?, bits.read(3)?, bits.read(3)?];
        } else {
            g.books = [bits.read(5)?, bits.read(5)?, bits.read(5)?];
            let first = bits.read(4)? + 1;
            g.regions = [first, first + bits.read(3)? + 1];
        }
        g.preamp = if h.mpeg1 {
            bits.read(1)? != 0
        } else {
            g.compress >= 500
        };
        g.shift = 1 + bits.read(1)?;
        g.quad = bits.read(1)? != 0;
        Some(g)
    }
}
pub struct State {
    reservoir: [u8; 511 + 2304],
    available: usize,
    overlap: [[[f32; 9]; 32]; 2],
}
impl Default for State {
    fn default() -> Self {
        Self {
            reservoir: [0; 511 + 2304],
            available: 0,
            overlap: [[[0.; 9]; 32]; 2],
        }
    }
}
impl State {
    pub fn decode(
        &mut self,
        h: Header,
        data: &[u8],
        filter: &mut Filter,
        out: &mut [f32],
    ) -> Option<()> {
        let mut side = Bits { data, pos: 0 };
        let back = side.read(if h.mpeg1 { 9 } else { 8 })?;
        let mut reuse = [0; 2];
        if h.mpeg1 {
            side.read(if h.channels == 1 { 5 } else { 3 })?;
            for mask in &mut reuse[..h.channels] {
                *mask = side.read(4)?
            }
        } else {
            side.read(h.channels)?;
        }
        let mut info = [[Granule::default(); 2]; 2];
        let mut total = 0;
        for (i, pair) in info[..h.samples / 576].iter_mut().enumerate() {
            for ch in 0..h.channels {
                pair[ch] = Granule::read(&mut side, h, if i == 0 { 0 } else { reuse[ch] })?;
                total += pair[ch].length;
            }
        }
        let payload = &data[side.pos / 8..];
        if total > (back + payload.len()) * 8 {
            return None;
        }
        let have = back.min(self.available);
        self.reservoir
            .copy_within(self.available - have..self.available, 0);
        let len = have + payload.len();
        self.reservoir[have..len].copy_from_slice(payload);
        let mut bits = Bits {
            data: &self.reservoir[..len],
            pos: 0,
        };
        let mut positions = [[0; 40]; 2];
        for (pair, pcm) in info.iter().zip(out.chunks_exact_mut(576 * h.channels)) {
            let mut bands = [[0.; 576]; 2];
            if have == back {
                for ch in 0..h.channels {
                    let g = &pair[ch];
                    let end = bits.pos + g.length;
                    let scales = spectral::scales(&mut bits, h, g, ch, &mut positions[ch])?;
                    huffman::decode(&mut bits, end, g, &scales, &mut bands[ch])?;
                }
                if let Some(mode) = h.joint {
                    spectral::stereo(&mut bands, pair, &mut positions[1], mode, h.mpeg1)
                }
            }
            // Zero input still lets the previous transform and filter tail play out.
            for ch in 0..h.channels {
                transform::apply(&mut bands[ch], &mut self.overlap[ch], &pair[ch]);
            }
            filter.apply::<18>(&mut bands, h.channels, pcm);
        }
        self.available = (len - bits.pos.div_ceil(8)).min(511);
        self.reservoir.copy_within(len - self.available..len, 0);
        Some(())
    }
}

#[test]
fn missing_history() {
    let data = include_bytes!("../../tests/fixtures/mpa/joint.mp3");
    let mut state = State::default();
    let mut filter = Filter::default();
    let mut pcm = [0.; 2304];
    let mut rest = &data[..];
    for i in 0..3 {
        let h = Header::parse(rest).unwrap();
        if i == 2 {
            state.available = 0;
            assert_ne!(rest[h.start], 0);
        }
        pcm.fill(0.);
        state
            .decode(h, &rest[h.start..h.len], &mut filter, &mut pcm)
            .unwrap();
        rest = &rest[h.len..];
    }
    assert!(pcm[..128].iter().any(|x| x.abs() > 0.01));
    assert!(pcm[2200..].iter().all(|&x| x == 0.));
}

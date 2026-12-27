// SPDX-License-Identifier: MPL-2.0 AND CC0-1.0
// Translated from https://github.com/lieff/minimp3 at 43ca0d8, put in the public domain by its authors under CC0.
use super::{tables::ALLOCATION, *};
#[derive(Clone, Copy, Default)]
struct Band {
    code: usize,
    selection: usize,
    scale: [f32; 3],
}
fn allocation(h: Header) -> (usize, &'static [(usize, usize, usize)]) {
    let rate = if h.kbps == 0 {
        192
    } else {
        h.kbps / h.channels
    };
    if h.layer == 1 {
        (32, &[(76, 4, 32)])
    } else if !h.mpeg1 {
        (30, &[(60, 4, 4), (44, 3, 7), (44, 2, 19)])
    } else if rate < 56 {
        (
            if h.rate == 32000 { 12 } else { 8 },
            &[(44, 4, 2), (44, 3, 10)],
        )
    } else {
        (
            if rate >= 96 && h.rate != 48000 {
                30
            } else {
                27
            },
            &[(0, 4, 3), (16, 4, 8), (32, 3, 12), (40, 2, 7)],
        )
    }
}
fn scales(bits: &mut Bits, h: Header, bands: &mut [[Band; 2]], bound: usize) -> Option<()> {
    let (_, table) = allocation(h);
    let mut index = 0;
    for &(base, width, count) in table {
        for _ in 0..count {
            if let Some(pair) = bands.get_mut(index) {
                pair[0].code = ALLOCATION[base + bits.read(width)?];
                if h.channels == 2 {
                    pair[1].code = if index < bound {
                        ALLOCATION[base + bits.read(width)?]
                    } else {
                        pair[0].code
                    }
                }
            }
            index += 1;
        }
    }
    for b in bands.iter_mut().flatten().filter(|b| b.code != 0) {
        b.selection = if h.layer == 1 { 2 } else { bits.read(2)? };
    }
    for b in bands.iter_mut().flatten().filter(|b| b.code != 0) {
        let levels = if b.code < 17 {
            (1 << b.code) - 1
        } else {
            (2 << (b.code - 17)) + 1
        };
        let mask = 4 | ((19 >> b.selection) & 3);
        let mut scale = 0.;
        for (i, v) in b.scale.iter_mut().enumerate() {
            if mask & (4 >> i) != 0 {
                let s = bits.read(6)?;
                scale =
                    [2., 1.587401, 1.2599211][s % 3] / (levels as f32 * (1u32 << (s / 3)) as f32);
            }
            *v = scale;
        }
    }
    Some(())
}
fn samples<const N: usize>(bits: &mut Bits, code: usize) -> Option<[f32; N]> {
    let mut values = [0.; N];
    if code < 17 {
        let mut word = bits.read_word(code * N)?;
        let half = (1usize << (code - 1)) - 1;
        for v in values.iter_mut().rev() {
            *v = (word & ((1 << code) - 1)) as f32 - half as f32;
            word >>= code;
        }
    } else {
        let levels = (2 << (code - 17)) + 1;
        let mut word = bits.read(levels + 2 - levels / 8)?;
        for v in &mut values {
            *v = (word % levels) as f32 - (levels / 2) as f32;
            word /= levels
        }
    }
    Some(values)
}
fn block<const N: usize>(
    bits: &mut Bits,
    bands: &[[Band; 2]],
    bound: usize,
    part: usize,
    dst: &mut Bands,
) -> Option<()> {
    for group in 0..12 / N {
        for (i, pair) in bands.iter().enumerate() {
            let mut values = [0.; N];
            for (ch, b) in pair.iter().enumerate() {
                if b.code == 0 {
                    continue;
                }
                if ch == 0 || i < bound {
                    values = samples(bits, b.code)?
                }
                let start = i * 18 + group * N;
                for (v, x) in dst[ch][start..start + N].iter_mut().zip(values) {
                    *v = x * b.scale[part]
                }
            }
        }
    }
    Some(())
}
pub fn decode(h: Header, data: &[u8], filter: &mut Filter, out: &mut [f32]) -> Option<()> {
    let mut bits = Bits { data, pos: 0 };
    let mut bands = [[Band::default(); 2]; 32];
    let bands = &mut bands[..allocation(h).0];
    let bound = h.joint.map_or(32, |mode| 4 * (mode + 1));
    scales(&mut bits, h, bands, bound)?;
    for (part, pcm) in out.chunks_exact_mut(384 * h.channels).enumerate() {
        let mut dst = [[0.; 576]; 2];
        if h.layer == 1 {
            block::<1>(&mut bits, bands, bound, part, &mut dst)?
        } else {
            block::<3>(&mut bits, bands, bound, part, &mut dst)?
        }
        filter.apply::<12>(&mut dst, h.channels, pcm);
    }
    Some(())
}

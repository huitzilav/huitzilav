// SPDX-License-Identifier: MPL-2.0 AND CC0-1.0
// Translated from https://github.com/lieff/minimp3 at 43ca0d8, put in the public domain by its authors under CC0.
use super::{Bits, layer3::Granule, tables::*};

fn power(mut x: usize) -> f32 {
    if x <= 128 {
        return POWER[x + 16];
    }
    let mult = if x < 1024 {
        x *= 8;
        16.
    } else {
        256.
    };
    let centre = (x + 32) & !63;
    let frac = (x as f32 - centre as f32) / centre as f32;
    POWER[16 + centre / 64] * (1. + frac * (4. / 3. + frac * (2. / 9.))) * mult
}
// One lookahead covers the longest pair, both extensions and both signs.
#[inline]
fn pair(bits: &mut Bits, book: usize, scale: f32, dst: &mut [f32; 2]) {
    let mut word = bits.peek();
    let base = OFFSETS[book];
    let mut width = 5;
    let mut leaf = PAIRS[base + (word >> 59) as usize];
    while leaf < 0 {
        bits.pos += width;
        word <<= width;
        width = (leaf & 7) as usize;
        leaf = PAIRS[base + ((word >> (64 - width)) as usize) + (-(leaf >> 3)) as usize];
    }
    width = (leaf >> 8) as usize;
    bits.pos += width;
    word <<= width;
    let extra = EXTRA[book];
    for v in dst {
        let mut value = (leaf & 15) as usize;
        leaf >>= 4;
        if value == 15 && extra != 0 {
            value += (word >> (64 - extra)) as usize;
            bits.pos += extra;
            word <<= extra;
        }
        if value != 0 {
            let x = power(value) * scale;
            *v = if word >> 63 != 0 { -x } else { x };
            bits.pos += 1;
            word <<= 1;
        }
    }
}
pub fn decode(
    bits: &mut Bits,
    end: usize,
    g: &Granule,
    scales: &[f32; 40],
    dst: &mut [f32; 576],
) -> Option<()> {
    if bits.pos > end {
        return None;
    }
    let mut index = 0;
    let mut band = 0;
    let mut boundary = 0;
    while index < g.pairs * 2 {
        let book = g.books[usize::from(band >= g.regions[0]) + usize::from(band >= g.regions[1])];
        boundary += g.widths[band] as usize;
        let stop = boundary.min(g.pairs * 2);
        for values in dst[index..stop].as_chunks_mut::<2>().0 {
            pair(bits, book, scales[band], values);
            if bits.pos > end {
                return None;
            }
        }
        index = stop;
        if index == boundary {
            band += 1
        }
    }
    let table: &[usize] = if g.quad { &QUADS_B } else { &QUADS_A };
    if index == boundary && band < g.widths.len() {
        boundary += g.widths[band] as usize
    }
    for group in dst[index..].as_chunks_mut::<4>().0 {
        if bits.pos >= end {
            break;
        }
        let mut word = bits.peek();
        let mut leaf = table[(word >> 60) as usize];
        if leaf & 8 == 0 {
            leaf = table[(leaf >> 3) + ((word << 4) >> (64 - (leaf & 3))) as usize]
        }
        let width = leaf & 7;
        bits.pos += width + (leaf >> 4).count_ones() as usize;
        if bits.pos > end {
            break;
        }
        word <<= width;
        for (i, v) in group.iter_mut().enumerate() {
            if index == boundary {
                band += 1;
                boundary += g.widths[band] as usize
            }
            if leaf & (128 >> i) != 0 {
                *v = if word >> 63 != 0 {
                    -scales[band]
                } else {
                    scales[band]
                };
                word <<= 1
            }
            index += 1;
        }
    }
    bits.pos = end;
    Some(())
}

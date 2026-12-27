// SPDX-License-Identifier: MPL-2.0 AND CC0-1.0
// Translated from https://github.com/lieff/minimp3 at 43ca0d8, put in the public domain by its authors under CC0.
use super::{layer3::Granule, tables::*, *};

// Quarter powers of two. The gain and scalefactor fields bound the exponent.
fn gain(q: i32) -> f32 {
    f32::from_bits(((127 + (q >> 2)) as u32) << 23)
        * [1., 1.1892071, std::f32::consts::SQRT_2, 1.6817929][(q & 3) as usize]
}
fn sizes(g: &Granule, mpeg1: bool, intensity: bool) -> Option<([usize; 4], usize)> {
    if mpeg1 {
        let n = [0, 1, 2, 3, 12, 5, 6, 7, 9, 10, 11, 13, 14, 15, 18, 19][g.compress];
        return Some(([n >> 2, n >> 2, n & 3, n & 3], 0));
    }
    let mut code = g.compress >> usize::from(intensity);
    for (i, row) in RADIX.iter().enumerate().skip(if intensity { 3 } else { 0 }) {
        let count = row.iter().product();
        if code < count {
            let mut sizes = [0; 4];
            for j in (0..4).rev() {
                sizes[j] = code % row[j];
                code /= row[j]
            }
            return Some((sizes, 4 * (i + 1)));
        }
        code -= count;
    }
    None
}
pub fn scales(
    bits: &mut Bits,
    h: Header,
    g: &Granule,
    ch: usize,
    positions: &mut [usize; 40],
) -> Option<[f32; 40]> {
    let intensity = ch == 1 && h.joint.is_some_and(|m| m & 1 != 0);
    let (sizes, start) = sizes(g, h.mpeg1, intensity)?;
    let row = usize::from(g.kind == 2) + usize::from(g.long == 0);
    let mut values = [0usize; 40];
    let mut index = 0;
    for (i, width) in sizes.into_iter().enumerate() {
        for _ in 0..PARTITIONS[row][start + i] {
            if g.reuse & (8 >> i) != 0 {
                values[index] = positions[index]
            } else {
                let v = bits.read(width)?;
                values[index] = v;
                positions[index] = if !h.mpeg1 && width != 0 && v == (1 << width) - 1 {
                    64
                } else {
                    v
                };
            }
            index += 1;
        }
    }
    if g.kind != 2 && g.preamp {
        for (v, extra) in values[11..21]
            .iter_mut()
            .zip([1, 1, 1, 1, 2, 2, 3, 3, 3, 2])
        {
            *v += extra
        }
    }
    let mut scale = [0.; 40];
    for i in 0..g.widths.len() {
        let window = if i < g.long {
            0
        } else {
            8 * g.subgain[(i - g.long) % 3]
        };
        scale[i] = gain(g.gain - ((values[i] << g.shift) + window) as i32);
    }
    Some(scale)
}
fn pan(pos: usize, mpeg1: bool, shift: usize) -> [f32; 2] {
    if mpeg1 {
        return PAN[pos];
    }
    let mut pair = [1.; 2];
    pair[1 - (pos & 1)] = gain(-((pos.div_ceil(2) << shift) as i32));
    pair
}
pub fn stereo(
    [left, right]: &mut Bands,
    pair: &[Granule; 2],
    positions: &mut [usize; 40],
    mode: usize,
    mpeg1: bool,
) {
    let mid = mode & 2 != 0;
    let intensity = mode & 1 != 0;
    let g = &pair[0];
    let mut top = [0; 3];
    if intensity {
        let mut offset = 0;
        for (i, &n) in g.widths.iter().enumerate() {
            let end = offset + n as usize;
            if right[offset..end].iter().any(|&x| x != 0.) {
                top[i % 3] = i + 1
            }
            offset = end;
        }
        if g.long != 0 {
            top = [*top.iter().max().unwrap(); 3]
        }
        let count = if g.kind == 2 { 3 } else { 1 };
        for (i, &top) in top[..count].iter().enumerate() {
            let last = g.widths.len() - count + i;
            let previous = last - count;
            positions[last] = if top > previous {
                if mpeg1 { 3 } else { 0 }
            } else {
                positions[previous]
            };
        }
    }
    let mut offset = 0;
    for (i, &n) in g.widths.iter().enumerate() {
        let end = offset + n as usize;
        let samples = left[offset..end].iter_mut().zip(&mut right[offset..end]);
        if intensity && i >= top[i % 3] && positions[i] < if mpeg1 { 7 } else { 64 } {
            let factor = if mid { std::f32::consts::SQRT_2 } else { 1. };
            let [l, r] = pan(positions[i], mpeg1, pair[1].compress & 1).map(|v| v * factor);
            for (a, b) in samples {
                *b = *a * r;
                *a *= l
            }
        } else if mid {
            for (a, b) in samples {
                (*a, *b) = (*a + *b, *a - *b)
            }
        }
        offset = end;
    }
}

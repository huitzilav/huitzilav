// SPDX-License-Identifier: MPL-2.0 AND CC0-1.0
// Translated from https://github.com/lieff/minimp3 at 43ca0d8, put in the public domain by its authors under CC0.
use super::{layer3::Granule, tables::*};

fn dct9([a, b, c, d, e, f, g, h, i]: [f32; 9]) -> [f32; 9] {
    let base = a + g * 0.5;
    let a = a - g;
    let u = (e + c) * 0.9396926;
    let v = (i + c) * 0.76604444;
    let w = (e - i) * 0.17364818;
    let e = e + (i - c);
    let c = a - e * 0.5;
    let centre = e + a;
    let i = base - v + w;
    let a = base - u + v;
    let e = base + u - w;
    let d = d * 0.8660254;
    let u = (f + b) * 0.9848077;
    let v = (f - h) * 0.34202015;
    let w = (b + h) * 0.64278764;
    let b = (b - f - h) * 0.8660254;
    let f = u - d - w;
    let h = v - d - u;
    let d = v + d - w;
    [
        e - h,
        c + b,
        a - d,
        i + f,
        centre,
        i - f,
        a + d,
        c - b,
        e + h,
    ]
}
fn long(x: &mut [f32; 18], overlap: &mut [f32; 9], window: &[f32; 18]) {
    let mut cos = [0.; 9];
    let mut sin = [0.; 9];
    cos[0] = -x[0];
    sin[0] = x[17];
    for i in 0..4 {
        let p = i * 4;
        sin[8 - 2 * i] = x[p + 1] - x[p + 2];
        cos[1 + 2 * i] = x[p + 1] + x[p + 2];
        sin[7 - 2 * i] = x[p + 4] - x[p + 3];
        cos[2 + 2 * i] = -(x[p + 3] + x[p + 4]);
    }
    let cos = dct9(cos);
    let sin = dct9(sin);
    for i in 0..9 {
        let s = if i % 2 == 0 { sin[i] } else { -sin[i] };
        let sum = cos[i] * TWIDDLE9[9 + i] + s * TWIDDLE9[i];
        let old = overlap[i];
        overlap[i] = cos[i] * TWIDDLE9[i] - s * TWIDDLE9[9 + i];
        x[i] = old * window[i] - sum * window[9 + i];
        x[17 - i] = old * window[9 + i] + sum * window[i];
    }
}
fn dct3(a: f32, b: f32, c: f32) -> [f32; 3] {
    let m = b * 0.8660254;
    let d = a - c * 0.5;
    [d + m, a + c, d - m]
}
fn short(x: &mut [f32; 18], overlap: &mut [f32; 9]) {
    let input = *x;
    x[..6].copy_from_slice(&overlap[..6]);
    for j in 0..3 {
        let s = &input[j..];
        let cos = dct3(-s[0], s[6] + s[3], s[12] + s[9]);
        let mut sin = dct3(s[15], s[12] - s[9], s[6] - s[3]);
        sin[1] = -sin[1];
        let mut dst = [0.; 6];
        for i in 0..3 {
            let old = overlap[6 + i];
            let sum = cos[i] * TWIDDLE3[3 + i] + sin[i] * TWIDDLE3[i];
            overlap[6 + i] = cos[i] * TWIDDLE3[i] - sin[i] * TWIDDLE3[3 + i];
            dst[i] = old * TWIDDLE3[2 - i] - sum * TWIDDLE3[5 - i];
            dst[5 - i] = old * TWIDDLE3[5 - i] + sum * TWIDDLE3[2 - i];
        }
        if j == 2 {
            overlap[..6].copy_from_slice(&dst)
        } else {
            x[6 + j * 6..12 + j * 6].copy_from_slice(&dst)
        }
    }
}
pub fn apply(x: &mut [f32; 576], overlap: &mut [[f32; 9]; 32], g: &Granule) {
    let mut offset = g.widths[..g.long]
        .iter()
        .map(|&n| n as usize)
        .sum::<usize>();
    let long_count = offset / 18;
    let mut scratch = [0.; 198];
    for widths in g.widths[g.long..].as_chunks::<3>().0 {
        let n = widths[0] as usize;
        let band = &mut x[offset..offset + 3 * n];
        scratch[..band.len()].copy_from_slice(band);
        for (i, triple) in band.as_chunks_mut::<3>().0.iter_mut().enumerate() {
            *triple = [scratch[i], scratch[n + i], scratch[2 * n + i]];
        }
        offset += 3 * n;
    }
    for edge in 1..long_count {
        let p = edge * 18;
        for i in 0..8 {
            let (u, d) = (x[p + i], x[p - 1 - i]);
            x[p + i] = u * ALIAS[0][i] - d * ALIAS[1][i];
            x[p - 1 - i] = u * ALIAS[1][i] + d * ALIAS[0][i];
        }
    }
    for (i, (band, history)) in x
        .as_chunks_mut::<18>()
        .0
        .iter_mut()
        .zip(overlap)
        .enumerate()
    {
        if i < long_count {
            long(
                band,
                history,
                &MDCT[usize::from(g.kind == 3 && i >= g.mixed_bands)],
            )
        } else {
            short(band, history)
        }
        if i % 2 != 0 {
            for v in band.iter_mut().skip(1).step_by(2) {
                *v = -*v
            }
        }
    }
}

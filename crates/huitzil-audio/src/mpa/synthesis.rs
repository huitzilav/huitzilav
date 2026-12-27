// SPDX-License-Identifier: MPL-2.0 AND CC0-1.0
// Translated from https://github.com/lieff/minimp3 at 43ca0d8, put in the public domain by its authors under CC0.
use super::{
    Bands,
    tables::{SEC, WINDOW},
};
use std::f32::consts::FRAC_1_SQRT_2 as C;

fn dct8(x: &mut [f32; 8]) {
    let [a, b, c, d, e, f, g, h] = *x;
    let (a, b, c, d, t, g, f, e) = (a + h, b + g, c + f, d + e, a - h, b - g, c - f, d - e);
    let (a, b, c, d) = (a + d, b + c, b - c, a - d);
    let (mut e, f, mut g) = (e + f, (f + g) * C, g + t);
    let c = (c + d) * C;
    e -= g * 0.19891237;
    g += e * 0.38268343;
    e -= g * 0.19891237;
    *x = [
        a + b,
        (t + f + g) * 0.5097956,
        (d + c) * 0.5411961,
        (t - f - e) * 0.6013449,
        (a - b) * C,
        (t - f + e) * 0.8999762,
        (d - c) * 1.306563,
        (t + f - g) * 2.5629156,
    ];
}
fn dct<const SLOTS: usize>(x: &mut [f32; 576]) {
    for k in 0..SLOTS {
        let mut t = [[0.; 8]; 4];
        for (i, [u, v, w]) in SEC.into_iter().enumerate() {
            let (a, b, c, d) = (
                x[k + i * 18],
                x[k + (15 - i) * 18],
                x[k + (16 + i) * 18],
                x[k + (31 - i) * 18],
            );
            let (a, b, c, d) = (a + d, b + c, (b - c) * u, (a - d) * v);
            t[0][i] = a + b;
            t[1][i] = (a - b) * w;
            t[2][i] = d + c;
            t[3][i] = (d - c) * w;
        }
        for row in &mut t {
            dct8(row)
        }
        for i in 0..7 {
            let p = k + i * 72;
            x[p] = t[0][i];
            x[p + 18] = t[2][i] + t[3][i] + t[3][i + 1];
            x[p + 36] = t[1][i] + t[1][i + 1];
            x[p + 54] = t[2][i + 1] + t[3][i] + t[3][i + 1];
        }
        x[k + 504] = t[0][7];
        x[k + 522] = t[2][7] + t[3][7];
        x[k + 540] = t[1][7];
        x[k + 558] = t[3][7];
    }
}
type Row = [[f32; 4]; 16];
pub struct Filter([Row; 33]);
impl Default for Filter {
    fn default() -> Self {
        Self([[[0.; 4]; 16]; 33])
    }
}
impl Filter {
    pub fn apply<const SLOTS: usize>(
        &mut self,
        bands: &mut Bands,
        channels: usize,
        out: &mut [f32],
    ) {
        for plane in &mut bands[..channels] {
            dct::<SLOTS>(plane)
        }
        if channels == 1 {
            self.output::<1, SLOTS>(bands, out)
        } else {
            self.output::<2, SLOTS>(bands, out)
        }
        self.0.copy_within(SLOTS..SLOTS + 15, 0);
    }
    fn output<const CHANNELS: usize, const SLOTS: usize>(
        &mut self,
        bands: &Bands,
        out: &mut [f32],
    ) {
        let (frames, _) = out.as_chunks_mut::<CHANNELS>();
        for (i, pcm) in frames
            .as_chunks_mut::<64>()
            .0
            .iter_mut()
            .take(SLOTS / 2)
            .enumerate()
        {
            let rows = self.0[i * 2..].first_chunk_mut::<17>().unwrap();
            synth(rows, bands, i * 2, pcm)
        }
    }
}
const SCALE: f32 = 1. / 32768.;
fn centre<const N: usize>(rows: &[Row], ch: usize, pcm: &mut [[f32; N]; 64], start: usize) {
    let a = |i: usize| rows[i][15][ch];
    let b = |i: usize| rows[i][15][ch + 2];
    pcm[start][ch] = ((a(14) - a(0)) * 29.
        + (a(1) + a(13)) * 213.
        + (a(12) - a(2)) * 459.
        + (a(3) + a(11)) * 2037.
        + (a(10) - a(4)) * 5153.
        + (a(5) + a(9)) * 6574.
        + (a(8) - a(6)) * 37489.
        + a(7) * 75038.)
        * SCALE;
    pcm[start + 16][ch] =
        (b(14) * 104. + b(12) * 1567. + b(10) * 9727. + b(8) * 64019. - b(6) * 9975. - b(4) * 45.
            + b(2) * 146.
            - b(0) * 5.)
            * SCALE;
}
// Each lane holds one channel of one of two adjacent time slots.
fn synth<const N: usize>(
    rows: &mut [Row; 17],
    [left, right]: &Bands,
    k: usize,
    pcm: &mut [[f32; N]; 64],
) {
    assert!(k <= 16);
    for j in 0..2 {
        let p = k + j;
        rows[15 + j][15] = [left[p + 288], right[p + 288], left[p], right[p]];
        for ch in 0..N {
            centre(&rows[j..], ch, pcm, j * 32)
        }
    }
    for (i, w) in WINDOW.iter().rev().enumerate() {
        let p = k + (31 - i) * 18;
        let q = k + (1 + i) * 18;
        rows[15][i] = [left[p], right[p], left[p + 1], right[p + 1]];
        rows[16][i][0] = left[q + 1];
        rows[16][i][1] = right[q + 1];
        rows[14][i][2] = left[q];
        rows[14][i][3] = right[q];
        let mut a = [0.; 4];
        let mut b = [0.; 4];
        for (j, &[u, v, r, s]) in w.as_chunks::<4>().0.iter().enumerate() {
            let j = j * 2;
            let x = rows[15 - j][i];
            let y = rows[j][i];
            for lane in 0..4 {
                a[lane] += x[lane] * u - y[lane] * v;
                b[lane] += x[lane] * v + y[lane] * u;
                let next = rows[14 - j][i][lane];
                let prev = rows[j + 1][i][lane];
                a[lane] += prev * s - next * r;
                b[lane] += next * s + prev * r;
            }
        }
        for j in 0..2 {
            for ch in 0..N {
                pcm[32 * j + 15 - i][ch] = a[j * 2 + ch] * SCALE;
                pcm[32 * j + 17 + i][ch] = b[j * 2 + ch] * SCALE;
            }
        }
    }
}

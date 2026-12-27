// SPDX-License-Identifier: MPL-2.0 AND BSD-3-Clause
//
// Translated to Rust and modified from libopus 1.6.1 (celt/mdct.c, celt/kiss_fft.c, celt/_kiss_fft_guts.h).
// Copyright (c) 2003-2004, Mark Borgerding
// Copyright (c) 2005-2007, Xiph.Org Foundation
// Copyright (c) 2008, Xiph.Org Foundation, CSIRO
// Copyright (c) 2007-2008 CSIRO
// Copyright (c) 2007-2008 Xiph.Org Foundation
// Licensed under the BSD licence in LICENSES/BSD-3-Clause-Opus.txt.

//! The inverse MDCT, as a complex FFT with a rotation before and after it.
//!
//! The arithmetic is that of libopus operation by operation, so the results are the same to the last bit. Only the order
//! is different: real and imaginary parts are in separate arrays, and everything runs over groups of four so that the
//! compiler can use vector instructions.
use super::lanes::{Complex, Four, Lanes};
use super::tables::{OVERLAP, SHORT, WINDOW, eight_digits};
use std::array::from_fn;
use std::f64::consts::PI;
use std::sync::LazyLock;

/// Complex numbers in the longest transform.
const POINTS: usize = 480;
const HALF_OVERLAP: usize = OVERLAP / 2;

/// The real and imaginary parts, before and after they are sorted.
pub struct Work([[f32; POINTS]; 4]);
impl Work {
    pub fn new() -> Self {
        Self([[0.; POINTS]; 4])
    }
}

/// The transform of one block size.
pub struct Transform {
    points: usize,
    /// For the rotations before and after the FFT, `points` cosines and as many sines.
    cos: Vec<f32>,
    sin: Vec<f32>,
    /// Which group of four the first step writes each result to.
    places: Vec<usize>,
    steps: Vec<Step>,
}

/// One pass over all points, in blocks of `radix` rows.
struct Step {
    radix: usize,
    row: usize,
    /// For each group of four columns, the factors of all rows but the first.
    factors: Vec<[Complex<4>; 4]>,
}

/// e^(−2πi · n / 480)
fn rotation(n: usize) -> (f32, f32) {
    let (sin, cos) = ((-2. * PI / POINTS as f64) * (n % POINTS) as f64).sin_cos();
    (eight_digits(cos), eight_digits(sin))
}

/// For blocks of 120, 240, 480 and 960 samples.
pub static TRANSFORMS: LazyLock<[Transform; 4]> =
    LazyLock::new(|| from_fn(|log| Transform::new(SHORT << log)));

impl Transform {
    fn new(size: usize) -> Self {
        let points = size / 2;
        let angle = |i: usize| 2. * PI * (i as f64 + 0.125) / (2 * size) as f64;
        // The radices after the first step, from the last one to the first.
        let radices: &[usize] = match points {
            60 => &[5, 3],
            120 => &[5, 3, 2],
            240 => &[5, 3, 4],
            _ => &[5, 3, 4, 2],
        };
        // Which input goes where: take the digits of its number in reverse.
        let place = |mut i: usize| {
            let (mut row, mut place) = (points, 0);
            for &radix in radices {
                row /= radix;
                place += i % radix * row;
                i /= radix;
            }
            place / 4
        };
        let mut row = 4;
        let steps = radices.iter().rev().map(|&radix| {
            let stride = POINTS / (radix * row);
            let factor = |at: usize, r: usize| {
                let turn = |i: usize| {
                    if r + 1 < radix {
                        rotation((at + i) * (r + 1) * stride)
                    } else {
                        (0., 0.)
                    }
                };
                Complex {
                    re: Lanes(from_fn(|i| turn(i).0)),
                    im: Lanes(from_fn(|i| turn(i).1)),
                }
            };
            let step = Step {
                radix,
                row,
                factors: (0..row)
                    .step_by(4)
                    .map(|at| from_fn(|r| factor(at, r)))
                    .collect(),
            };
            row *= radix;
            step
        });
        Self {
            points,
            cos: (0..points).map(|i| eight_digits(angle(i).cos())).collect(),
            sin: (points..size)
                .map(|i| eight_digits(angle(i).cos()))
                .collect(),
            places: (0..points / 4).map(place).collect(),
            steps: steps.collect(),
        }
    }

    /// Turns every `stride`th coefficient into a block that starts at `out[0]`. The first 60 samples of `out` are what the
    /// last block has left there. The last 60 of the 120 beyond the block are not written.
    pub fn run(&self, work: &mut Work, freq: &[f32], stride: usize, out: &mut [f32]) {
        let [re, im, to_re, to_im] = work.0.each_mut().map(|x| &mut x[..self.points]);
        gather(freq, stride, re, im);
        self.turn_in(re, im);
        self.first_step(re, im, to_re, to_im);
        for step in &self.steps {
            step.run(to_re, to_im);
        }
        self.turn_out(to_re, to_im, &mut out[HALF_OVERLAP..][..2 * self.points]);
        overlap(out);
    }

    fn turn_in(&self, re: &mut [f32], im: &mut [f32]) {
        for (((x, y), &cos), &sin) in re.iter_mut().zip(im).zip(&self.cos).zip(&self.sin) {
            (*x, *y) = (*x * cos - *y * sin, *y * cos + *x * sin);
        }
    }

    /// Radix 4 without factors, which also sorts the input into the order that the other steps need.
    fn first_step(&self, re: &[f32], im: &[f32], to_re: &mut [f32], to_im: &mut [f32]) {
        let quarter = self.points / 4;
        let re: [&[f32]; 4] = from_fn(|j| &re[j * quarter..][..quarter]);
        let im: [&[f32]; 4] = from_fn(|j| &im[j * quarter..][..quarter]);
        let to_re = to_re.as_chunks_mut::<4>().0;
        let to_im = to_im.as_chunks_mut::<4>().0;
        let (groups, rest) = self.places.as_chunks::<4>();
        for (g, places) in groups.iter().enumerate() {
            let z = first_butterfly(from_fn(|j| Complex {
                re: Four::read(re[j], g),
                im: Four::read(im[j], g),
            }));
            for (i, &place) in places.iter().enumerate() {
                to_re[place] = from_fn(|j| z[j].re.0[i]);
                to_im[place] = from_fn(|j| z[j].im.0[i]);
            }
        }
        for (i, &place) in rest.iter().enumerate() {
            let i = i + 4 * groups.len();
            let z = first_butterfly(from_fn(|j| Complex {
                re: Lanes([re[j][i]]),
                im: Lanes([im[j][i]]),
            }));
            to_re[place] = z.map(|z| z.re.0[0]);
            to_im[place] = z.map(|z| z.im.0[0]);
        }
    }

    fn turn_out(&self, re: &mut [f32], im: &mut [f32], out: &mut [f32]) {
        for (((x, y), &cos), &sin) in re
            .iter_mut()
            .zip(im.iter_mut())
            .zip(&self.cos)
            .zip(&self.sin)
        {
            // Real and imaginary parts are swapped, which turns the FFT into an inverse one.
            (*x, *y) = (*y * cos + *x * sin, *y * sin - *x * cos);
        }
        let front = re.as_chunks::<4>().0.iter();
        let back = im.as_chunks::<4>().0.iter().rev();
        for ((out, a), b) in out.as_chunks_mut::<8>().0.iter_mut().zip(front).zip(back) {
            *out = [a[0], b[3], a[1], b[2], a[2], b[1], a[3], b[0]];
        }
    }
}

/// Every second coefficient from the front goes to `re`, every second one from the back to `im`.
#[inline(always)]
fn gather(freq: &[f32], stride: usize, re: &mut [f32], im: &mut [f32]) {
    if stride == 1 {
        let front = freq[..2 * re.len()].as_chunks::<8>().0;
        for ((a, b), (re, im)) in front.iter().zip(front.iter().rev()).zip(
            re.as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(im.as_chunks_mut::<4>().0),
        ) {
            *re = [a[0], a[2], a[4], a[6]];
            *im = [b[7], b[5], b[3], b[1]];
        }
        return;
    }
    for (x, re) in freq.iter().step_by(2 * stride).zip(re.iter_mut()) {
        *re = *x;
    }
    for (x, im) in freq
        .iter()
        .skip(stride)
        .step_by(2 * stride)
        .zip(im.iter_mut().rev())
    {
        *im = *x;
    }
}

/// Mirrors both sides so that the errors of two blocks cancel each other.
fn overlap(out: &mut [f32]) {
    let window: &[f32; OVERLAP] = &WINDOW;
    let (old, new) = out[..OVERLAP].split_at_mut(HALF_OVERLAP);
    let (rise, high) = window.split_at(HALF_OVERLAP);
    for (((a, b), low), high) in old
        .iter_mut()
        .zip(new.iter_mut().rev())
        .zip(rise)
        .zip(high.iter().rev())
    {
        (*a, *b) = (*a * high - *b * low, *a * low + *b * high);
    }
}

#[inline(always)]
fn first_butterfly<const N: usize>([a, b, c, d]: [Complex<N>; 4]) -> [Complex<N>; 4] {
    let (a_c, a) = (a - c, a + c);
    let (sum, b_d) = (b + d, b - d);
    [
        a + sum,
        Complex {
            re: a_c.re + b_d.im,
            im: a_c.im - b_d.re,
        },
        a - sum,
        Complex {
            re: a_c.re - b_d.im,
            im: a_c.im + b_d.re,
        },
    ]
}

impl Step {
    fn run(&self, re: &mut [f32], im: &mut [f32]) {
        let size = self.radix * self.row;
        for (re, im) in re.chunks_exact_mut(size).zip(im.chunks_exact_mut(size)) {
            match self.radix {
                2 => radix2(re, im),
                3 => self.columns(re, im, radix3),
                4 => self.columns(re, im, radix4),
                _ => self.columns(re, im, radix5),
            }
        }
    }

    #[inline(always)]
    fn columns<const R: usize>(
        &self,
        re: &mut [f32],
        im: &mut [f32],
        butterfly: impl Fn([Complex<4>; R]) -> [Complex<4>; R],
    ) {
        let re = rows_mut::<R>(re, self.row);
        let im = rows_mut::<R>(im, self.row);
        for (i, factors) in self.factors[..self.row / 4].iter().enumerate() {
            let z: [Complex<4>; R] = from_fn(|r| {
                let z = Complex {
                    re: Lanes(re[r][i]),
                    im: Lanes(im[r][i]),
                };
                if r == 0 { z } else { z * factors[r - 1] }
            });
            let z = butterfly(z);
            for r in 0..R {
                re[r][i] = z[r].re.0;
                im[r][i] = z[r].im.0;
            }
        }
    }
}

/// The block as rows of groups of four.
#[inline(always)]
fn rows_mut<const R: usize>(block: &mut [f32], row: usize) -> [&mut [[f32; 4]]; R] {
    let mut rows = block.as_chunks_mut::<4>().0.chunks_exact_mut(row / 4);
    from_fn(|_| rows.next().unwrap_or_default())
}

/// Radix 2 on rows of four, with the factors 1, (1 − i)/√2, −i and (−1 − i)/√2.
fn radix2(re: &mut [f32], im: &mut [f32]) {
    const HALF: f32 = std::f32::consts::FRAC_1_SQRT_2;
    let (Some((re, [])), Some((im, []))) = (
        re.split_first_chunk_mut::<8>(),
        im.split_first_chunk_mut::<8>(),
    ) else {
        return;
    };
    let [a0, a1, a2, a3, x0, x1, x2, x3] = *re;
    let [b0, b1, b2, b3, y0, y1, y2, y3] = *im;
    let a = Complex {
        re: Lanes([a0, a1, a2, a3]),
        im: Lanes([b0, b1, b2, b3]),
    };
    let t = Complex {
        re: Lanes([x0, (x1 + y1) * HALF, y2, (y3 - x3) * HALF]),
        im: Lanes([y0, (y1 - x1) * HALF, -x2, -(y3 + x3) * HALF]),
    };
    let (sum, difference) = (a + t, a - t);
    let join = |a: Four, b: Four| from_fn(|i| if i < 4 { a.0[i] } else { b.0[i - 4] });
    *re = join(sum.re, difference.re);
    *im = join(sum.im, difference.im);
}

/// cos and sin of −2π/5, then of −4π/5, and the sin of −2π/3, with the eight digits of libopus.
const FIFTH: (f32, f32) = (0.309_017, -0.951_056_54);
const TWO_FIFTHS: (f32, f32) = (-0.809_017, -0.587_785_24);
const THIRD: f32 = -0.866_025_4;

#[inline(always)]
fn radix3([a, b, c]: [Complex<4>; 3]) -> [Complex<4>; 3] {
    let (sum, difference) = (b + c, (b - c).scaled(THIRD));
    let half = a - sum.scaled(0.5);
    [
        a + sum,
        Complex {
            re: half.re - difference.im,
            im: half.im + difference.re,
        },
        Complex {
            re: half.re + difference.im,
            im: half.im - difference.re,
        },
    ]
}

#[inline(always)]
fn radix4([a, b, c, d]: [Complex<4>; 4]) -> [Complex<4>; 4] {
    first_butterfly([a, b, c, d])
}

#[inline(always)]
fn radix5([a, b, c, d, e]: [Complex<4>; 5]) -> [Complex<4>; 5] {
    let (be, b_e) = (b + e, b - e);
    let (cd, c_d) = (c + d, c - d);
    let near = a + (be.scaled(FIFTH.0) + cd.scaled(TWO_FIFTHS.0));
    let far = a + (be.scaled(TWO_FIFTHS.0) + cd.scaled(FIFTH.0));
    let near_turn = Complex {
        re: b_e.im.scaled(FIFTH.1) + c_d.im.scaled(TWO_FIFTHS.1),
        im: -(b_e.re.scaled(FIFTH.1) + c_d.re.scaled(TWO_FIFTHS.1)),
    };
    let far_turn = Complex {
        re: c_d.im.scaled(FIFTH.1) - b_e.im.scaled(TWO_FIFTHS.1),
        im: b_e.re.scaled(TWO_FIFTHS.1) - c_d.re.scaled(FIFTH.1),
    };
    [
        a + (be + cd),
        near - near_turn,
        far + far_turn,
        far - far_turn,
        near + near_turn,
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// libopus has these numbers in celt/static_modes_float.h.
    #[test]
    fn has_the_tables_of_libopus() {
        let sum = |x: &mut dyn Iterator<Item = &f32>| {
            x.fold(0u32, |sum, x| {
                sum.wrapping_mul(31).wrapping_add(x.to_bits())
            })
        };
        assert_eq!(sum(&mut WINDOW.iter()), 3_496_771_990);
        let mut turns = TRANSFORMS
            .iter()
            .rev()
            .flat_map(|t| t.cos.iter().chain(&t.sin));
        assert_eq!(sum(&mut turns), 2_973_953_008);
    }

    /// Between the overlaps it is a DCT-IV, negative and backwards.
    #[test]
    fn follows_the_definition() {
        for (log, transform) in TRANSFORMS.iter().enumerate() {
            let size = SHORT << log;
            let freq: Vec<f32> = (0..size).map(|i| (i * i % 97) as f32 - 48.).collect();
            let mut out = vec![0.; size + OVERLAP];
            transform.run(&mut Work::new(), &freq, 1, &mut out);
            for i in (OVERLAP..size).step_by(7) {
                let time = (2 * (size + HALF_OVERLAP - i) - 1) as f64;
                let angle = |k: usize| PI / (4 * size) as f64 * time * (2 * k + 1) as f64;
                let sum: f64 = (0..size).map(|k| f64::from(freq[k]) * angle(k).cos()).sum();
                assert!((f64::from(out[i]) + sum).abs() < 0.02, "{i}");
            }
        }
    }
}

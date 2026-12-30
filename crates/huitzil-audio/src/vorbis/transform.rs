// SPDX-License-Identifier: MPL-2.0
//! The inverse MDCT of Vorbis I §4.3.7.
//!
//! For a block of 2n samples it is y[i] = Σ x[k] cos(π/4n (2i + 1 + n)(2k + 1)). Those 2n values are the n values of
//! t[j] = Σ x[k] cos(π/4n (2j + 1)(2k + 1)), a DCT-IV, put side by side with mirrored copies:
//! y = t[n/2..n], −t[n/2..n] reversed, −t[0..n/2] reversed, −t[0..n/2].
//! So only t is worked out here, and the overlap (`overlap.rs`) uses the symmetry.
//!
//! The DCT-IV is a complex FFT of n/2 points with a rotation before and after it, which is textbook mathematics.
//! The FFT is the self-sorting one by Stockham with radix 4. Real and imaginary parts are in separate arrays,
//! and everything runs over groups of four so that the compiler can use vector instructions.
use super::four::Four;
use std::array::from_fn;
use std::f64::consts::PI;

/// Four complex numbers.
#[derive(Clone, Copy)]
struct Complex {
    re: Four,
    im: Four,
}
impl Complex {
    #[inline(always)]
    fn plus(self, o: Self) -> Self {
        Self {
            re: self.re + o.re,
            im: self.im + o.im,
        }
    }
    #[inline(always)]
    fn minus(self, o: Self) -> Self {
        Self {
            re: self.re - o.re,
            im: self.im - o.im,
        }
    }
    #[inline(always)]
    fn times(self, o: Self) -> Self {
        Self {
            re: (-self.im).times_plus(o.im, self.re * o.re),
            im: self.im.times_plus(o.re, self.re * o.im),
        }
    }
    #[inline(always)]
    fn times_i(self) -> Self {
        Self {
            re: -self.im,
            im: self.re,
        }
    }
    fn splat((re, im): (f32, f32)) -> Self {
        Self {
            re: Four([re; 4]),
            im: Four([im; 4]),
        }
    }
}

/// The 4-point transform of a, b, c, d.
#[inline(always)]
fn butterfly([a, b, c, d]: [Complex; 4]) -> [Complex; 4] {
    let (ac, a_c) = (a.plus(c), a.minus(c));
    let (bd, b_d) = (b.plus(d), b.minus(d).times_i());
    [ac.plus(bd), a_c.minus(b_d), ac.minus(bd), a_c.plus(b_d)]
}

/// e^(−2πi · turns)
fn rotation(turns: f64) -> (f32, f32) {
    let (sin, cos) = (-2. * PI * turns).sin_cos();
    (cos as f32, sin as f32)
}

/// One array of real and one of imaginary parts.
struct Points {
    re: Vec<f32>,
    im: Vec<f32>,
}
impl Points {
    fn new(n: usize) -> Self {
        Self {
            re: vec![0.; n],
            im: vec![0.; n],
        }
    }
    #[inline(always)]
    fn groups(&self) -> (&[[f32; 4]], &[[f32; 4]]) {
        (self.re.as_chunks().0, self.im.as_chunks().0)
    }
    #[inline(always)]
    fn groups_mut(&mut self) -> (&mut [[f32; 4]], &mut [[f32; 4]]) {
        (self.re.as_chunks_mut().0, self.im.as_chunks_mut().0)
    }
}

pub(super) struct Transform {
    /// e^(−2πi (8k + 1) / 16n), in groups of four.
    turn: Vec<Complex>,
    /// Factors of the first step, in groups of four.
    first: Vec<[Complex; 3]>,
    /// Factors of the following radix 4 steps, the same for a whole row.
    steps: Vec<Vec<[Complex; 3]>>,
    from: Points,
    to: Points,
}

impl Transform {
    /// For `n` values, a power of two and at least 32.
    pub fn new(n: usize) -> Self {
        let points = n / 2;
        let angle = |k: usize| rotation((8 * k + 1) as f64 / (16 * n) as f64);
        let four = |f: &dyn Fn(usize) -> (f32, f32), at: usize| Complex {
            re: Four(from_fn(|i| f(at + i).0)),
            im: Four(from_fn(|i| f(at + i).1)),
        };
        let first = (0..points / 4)
            .step_by(4)
            .map(|p| from_fn(|j| four(&|p| rotation(((j + 1) * p) as f64 / points as f64), p)));
        let mut steps = Vec::new();
        let mut left = points / 4;
        while left >= 4 {
            let row = |p: usize| {
                from_fn(|j| Complex::splat(rotation(((j + 1) * p) as f64 / left as f64)))
            };
            steps.push((0..left / 4).map(row).collect());
            left /= 4;
        }
        Self {
            turn: (0..points).step_by(4).map(|k| four(&angle, k)).collect(),
            first: first.collect(),
            steps,
            from: Points::new(points),
            to: Points::new(points),
        }
    }

    /// Puts t into `out`. Both slices have n elements.
    pub fn run(&mut self, x: &[f32], out: &mut [f32]) {
        self.turn_in(x);
        self.first_step();
        std::mem::swap(&mut self.from, &mut self.to);
        let mut width = 1;
        for step in &self.steps {
            radix4(step, &self.from, &mut self.to, width);
            std::mem::swap(&mut self.from, &mut self.to);
            width *= 4;
        }
        if width * 4 < self.from.re.len() {
            radix2(&self.from, &mut self.to);
            std::mem::swap(&mut self.from, &mut self.to);
        }
        self.turn_out(out);
    }

    /// z[k] = (x[2k] + i x[n−1−2k]) · turn[k]
    fn turn_in(&mut self, x: &[f32]) {
        let front = x.as_chunks::<8>().0;
        let (re, im) = self.from.groups_mut();
        let out = re.iter_mut().zip(im);
        for (((re, im), turn), (a, b)) in out
            .zip(&self.turn)
            .zip(front.iter().zip(front.iter().rev()))
        {
            let z = Complex {
                re: Four([a[0], a[2], a[4], a[6]]),
                im: Four([b[7], b[5], b[3], b[1]]),
            }
            .times(*turn);
            (*re, *im) = (z.re.0, z.im.0);
        }
    }

    /// Radix 4 with rows of one element, where the four results have to be sorted in. That is a loop of its own,
    /// because the compiler doesn't use vector instructions for the arithmetic otherwise.
    fn first_step(&mut self) {
        let quarter = self.first.len();
        let (re, im) = self.from.groups_mut();
        let [a, b, c, d] = quarters_mut(re, quarter);
        let [e, f, g, h] = quarters_mut(im, quarter);
        for (i, w) in self.first.iter().enumerate() {
            let z = butterfly(
                [(a[i], e[i]), (b[i], f[i]), (c[i], g[i]), (d[i], h[i])].map(|(re, im)| Complex {
                    re: Four(re),
                    im: Four(im),
                }),
            );
            let z = [z[0], z[1].times(w[0]), z[2].times(w[1]), z[3].times(w[2])];
            (a[i], b[i], c[i], d[i]) = (z[0].re.0, z[1].re.0, z[2].re.0, z[3].re.0);
            (e[i], f[i], g[i], h[i]) = (z[0].im.0, z[1].im.0, z[2].im.0, z[3].im.0);
        }
        transpose(&self.from.re, &mut self.to.re);
        transpose(&self.from.im, &mut self.to.im);
    }

    /// t[2m] = Re y[m] and t[n−1−2m] = −Im y[m], where y[m] = z[m] · turn[m]
    fn turn_out(&self, out: &mut [f32]) {
        let (re, im) = self.from.groups();
        let z = |i: usize| {
            Complex {
                re: Four(re[i]),
                im: Four(im[i]),
            }
            .times(self.turn[i])
        };
        // Each pair of groups gives the start and the end of the result at once.
        let half = out.len() / 2;
        let (front, back) = out.split_at_mut(half);
        let back = back.as_chunks_mut::<8>().0.iter_mut().rev();
        for (i, (front, back)) in front
            .as_chunks_mut::<8>()
            .0
            .iter_mut()
            .zip(back)
            .enumerate()
        {
            let (a, b) = (z(i), z(re.len() - 1 - i));
            *front = weave(a.re, b.im);
            *back = weave(b.re, a.im);
        }
    }
}

/// a[0], −b[3], a[1], −b[2], …
#[inline(always)]
fn weave(a: Four, b: Four) -> [f32; 8] {
    let (a, b) = (a.0, (-b).0);
    [a[0], b[3], a[1], b[2], a[2], b[1], a[3], b[0]]
}

/// Four rows become groups of four.
fn transpose(from: &[f32], to: &mut [f32]) {
    let rows = quarters(from.as_chunks().0, from.len() / 16);
    for (i, out) in to.as_chunks_mut::<16>().0.iter_mut().enumerate() {
        let [a, b, c, d] = rows.map(|row| row[i]);
        *out = [
            a[0], b[0], c[0], d[0], a[1], b[1], c[1], d[1], //
            a[2], b[2], c[2], d[2], a[3], b[3], c[3], d[3],
        ];
    }
}

fn quarters_mut(x: &mut [[f32; 4]], n: usize) -> [&mut [[f32; 4]]; 4] {
    let (a, x) = x.split_at_mut(n);
    let (b, x) = x.split_at_mut(n);
    let (c, x) = x.split_at_mut(n);
    [a, b, c, &mut x[..n]]
}

#[inline(always)]
fn quarters(x: &[[f32; 4]], n: usize) -> [&[[f32; 4]]; 4] {
    from_fn(|j| &x[j * n..][..n])
}

/// One step on rows of `4 · width` elements each.
fn radix4(factors: &[[Complex; 3]], from: &Points, to: &mut Points, width: usize) {
    let (re, im) = from.groups();
    let (out_re, out_im) = to.groups_mut();
    let [re, im] = [re, im].map(|x| quarters(x, factors.len() * width));
    let rows = out_re
        .chunks_exact_mut(4 * width)
        .zip(out_im.chunks_exact_mut(4 * width));
    for (p, ((out_re, out_im), w)) in rows.zip(factors).enumerate() {
        let re = re.map(|x| &x[p * width..][..width]);
        let im = im.map(|x| &x[p * width..][..width]);
        if p == 0 {
            row(re, im, out_re, out_im, |z| z);
        } else {
            row(re, im, out_re, out_im, |z| {
                [z[0], z[1].times(w[0]), z[2].times(w[1]), z[3].times(w[2])]
            });
        }
    }
}

#[inline(always)]
fn row(
    re: [&[[f32; 4]]; 4],
    im: [&[[f32; 4]]; 4],
    out_re: &mut [[f32; 4]],
    out_im: &mut [[f32; 4]],
    turn: impl Fn([Complex; 4]) -> [Complex; 4],
) {
    let width = re[0].len();
    let [re, im] = [re, im].map(|x| x.map(|x| &x[..width]));
    let [a, b, c, d] = quarters_mut(out_re, width);
    let [e, f, g, h] = quarters_mut(out_im, width);
    for i in 0..width {
        let z = turn(butterfly(from_fn(|j| Complex {
            re: Four(re[j][i]),
            im: Four(im[j][i]),
        })));
        (a[i], b[i], c[i], d[i]) = (z[0].re.0, z[1].re.0, z[2].re.0, z[3].re.0);
        (e[i], f[i], g[i], h[i]) = (z[0].im.0, z[1].im.0, z[2].im.0, z[3].im.0);
    }
}

/// The last step if the number of points is not a power of four.
fn radix2(from: &Points, to: &mut Points) {
    for (x, out) in [(&from.re, &mut to.re), (&from.im, &mut to.im)] {
        let (a, b) = x.split_at(x.len() / 2);
        let (sum, difference) = out.split_at_mut(x.len() / 2);
        for (((a, b), s), d) in a.iter().zip(b).zip(sum).zip(difference) {
            *s = a + b;
            *d = a - b;
        }
    }
}

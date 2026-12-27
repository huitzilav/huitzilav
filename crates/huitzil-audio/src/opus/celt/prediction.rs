// SPDX-License-Identifier: MPL-2.0 AND BSD-3-Clause
//
// Translated to Rust and modified from libopus 1.6.1 (celt/pitch.c, celt/pitch.h, celt/celt_lpc.c).
// Copyright (c) 2007-2008 CSIRO
// Copyright (c) 2007-2010 Xiph.Org Foundation
// Licensed under the BSD licence in LICENSES/BSD-3-Clause-Opus.txt.

//! Correlation, linear prediction and the search for the pitch, for frames that were lost.
//!
//! All sums run in the order of libopus. A different rounding could lead to a different pitch now and then.
use super::memory::{Memory, PAST};

/// Values of the linear prediction for a whole frame.
pub const ORDER: usize = 24;
/// The pitch is searched for between 480 and 66.7 Hz.
const SHORTEST: usize = 100;
pub const LONGEST: usize = 720;
/// The search runs on every second sample.
const HALF_PAST: usize = PAST / 2;

/// Sums of the products of `x` with `y`, for N places in `y` side by side.
#[inline(always)]
fn correlate<const N: usize>(x: &[f32], y: &[f32], mut sums: [f32; N]) -> [f32; N] {
    for (x, y) in x.iter().zip(y.windows(N)) {
        let y: &[f32; N] = y.first_chunk().unwrap_or(&[0.; N]);
        for (sum, y) in sums.iter_mut().zip(y) {
            *sum += x * y;
        }
    }
    sums
}

/// The same for as many places as `out` has. `y` is longer than `x` by that number, minus 1.
fn correlate_all(x: &[f32], y: &[f32], out: &mut [f32]) {
    let (groups, rest) = out.as_chunks_mut::<4>();
    let done = 4 * groups.len();
    for (i, group) in groups.iter_mut().enumerate() {
        *group = correlate(x, &y[4 * i..], [0.; 4]);
    }
    for (i, sum) in rest.iter_mut().enumerate() {
        [*sum] = correlate(x, &y[done + i..], [0.]);
    }
}

fn autocorrelation(x: &[f32], out: &mut [f32]) {
    let whole = x.len() + 1 - out.len();
    correlate_all(&x[..whole], x, out);
    for (k, sum) in out.iter_mut().enumerate() {
        let [rest] = correlate(&x[whole + k..], &x[whole..], [0.]);
        *sum += rest;
    }
}

/// Adds a little noise and widens the peaks, so that the prediction stays stable.
fn soften(correlation: &mut [f32], widen: impl Fn(f32, f32) -> f32) {
    correlation[0] *= 1.0001;
    for (i, x) in correlation.iter_mut().enumerate().skip(1) {
        *x -= widen(*x, i as f32);
    }
}

/// The recursion by Levinson and Durbin.
fn predict(correlation: &[f32], out: &mut [f32]) {
    out.fill(0.);
    let mut error = correlation[0];
    if error <= 1e-10 {
        return;
    }
    for i in 0..out.len() {
        let known = out[..i].iter().zip(correlation[1..=i].iter().rev());
        let sum = known.fold(0., |sum, (a, b)| sum + a * b) + correlation[i + 1];
        let r = -(sum / error);
        out[i] = r;
        for j in 0..i.div_ceil(2) {
            let (a, b) = (out[j], out[i - 1 - j]);
            out[j] = a + r * b;
            out[i - 1 - j] = b + r * a;
        }
        error -= r * r * error;
        if error <= 0.001 * correlation[0] {
            break;
        }
    }
}

/// The linear prediction of `x`, which gets `window` at both ends.
pub fn prediction(x: &[f32; HALF_PAST], window: &[f32]) -> [f32; ORDER] {
    let mut windowed = *x;
    for (x, w) in windowed.iter_mut().zip(window) {
        *x *= w;
    }
    for (x, w) in windowed.iter_mut().rev().zip(window) {
        *x *= w;
    }
    let mut correlation = [0.; ORDER + 1];
    autocorrelation(&windowed, &mut correlation);
    soften(&mut correlation, |x, i| x * (0.008 * 0.008) * i * i);
    let mut out = [0.; ORDER];
    predict(&correlation, &mut out);
    out
}

/// What is left of `x` after its first 24 samples if the prediction is taken away.
pub fn residual(x: &[f32], prediction: &[f32; ORDER], out: &mut [f32]) {
    let mut reversed = *prediction;
    reversed.reverse();
    let now = &x[ORDER..];
    let (groups, rest) = out.as_chunks_mut::<4>();
    let done = 4 * groups.len();
    for (i, (group, now)) in groups.iter_mut().zip(now.as_chunks::<4>().0).enumerate() {
        *group = correlate(&reversed, &x[4 * i..], *now);
    }
    for (i, out) in rest.iter_mut().enumerate() {
        [*out] = correlate(&reversed, &x[done + i..], [now[done + i]]);
    }
}

/// The reverse: `x` starts with 24 samples of the past, followed by what [`residual`] would give.
pub fn resynthesise(x: &mut [f32], prediction: &[f32; ORDER]) {
    let mut reversed = prediction.map(|p| -p);
    reversed.reverse();
    let [p0, p1, p2, ..] = *prediction;
    for i in (0..x.len() - ORDER).step_by(4) {
        let (past, now) = x[i..].split_at_mut(ORDER);
        let Some(now) = now.first_chunk_mut::<4>() else {
            return;
        };
        // Four at a time with what is known of the past, then each with those of the four before it.
        let mut known = [0.; ORDER + 3];
        known[..ORDER].copy_from_slice(past);
        let [a, mut b, mut c, mut d] = correlate(&reversed, &known, *now);
        b -= a * p0;
        c -= b * p0;
        c -= a * p1;
        d -= c * p0;
        d -= b * p1;
        d -= a * p2;
        *now = [a, b, c, d];
    }
}

/// The pitch at the end of the memory as a period in samples.
pub fn find_period(memory: &[Memory]) -> usize {
    let mut x = [0.; HALF_PAST];
    halve(memory, &mut x);
    const RANGE: usize = LONGEST - SHORTEST;
    LONGEST - best_shift(&x[LONGEST / 2..], &x, PAST - LONGEST, RANGE)
}

/// Adds the channels, leaves out every second sample and flattens the spectrum.
fn halve(memory: &[Memory], out: &mut [f32; HALF_PAST]) {
    for Memory(x) in memory {
        out[0] += 0.25 * x[1] + 0.5 * x[0];
        for (out, x) in out[1..]
            .iter_mut()
            .zip(x[1..PAST].array_windows().step_by(2))
        {
            let [before, at, after] = *x;
            *out += 0.25 * before + 0.25 * after + 0.5 * at;
        }
    }
    let mut correlation = [0.; 5];
    autocorrelation(out, &mut correlation);
    soften(&mut correlation, |x, i| x * (0.008 * i) * (0.008 * i));
    let mut p = [0.; 4];
    predict(&correlation, &mut p);
    let mut fade = 1.;
    for p in &mut p {
        fade *= 0.9;
        *p *= fade;
    }
    let [a, b, c, d] = p;
    let filter = [a + 0.8, b + 0.8 * a, c + 0.8 * b, d + 0.8 * c, 0.8 * d];
    let mut past = [0.; 5];
    for x in out {
        let sum = filter.iter().zip(&past).fold(*x, |sum, (f, p)| sum + f * p);
        past.copy_within(..4, 1);
        past[0] = *x;
        *x = sum;
    }
}

/// How far `x` has to be shifted to look most like `y`, up to `range`. Both have every second sample of `len`.
fn best_shift(x: &[f32], y: &[f32], len: usize, range: usize) -> usize {
    let mut x4 = [0.; (PAST - LONGEST) / 4];
    let mut y4 = [0.; PAST / 4];
    let y4 = &mut y4[..(len + range) / 4];
    for (to, from) in [(&mut x4[..], x), (&mut *y4, y)] {
        for (to, from) in to.iter_mut().zip(from.iter().step_by(2)) {
            *to = *from;
        }
    }
    // First with every fourth sample, then with every second one around the two best places.
    let mut sums = [0.; LONGEST / 2];
    correlate_all(&x4, y4, &mut sums[..range / 4]);
    let best = two_best(&sums[..range / 4], y4, len / 4);
    let sums = &mut sums[..range / 2];
    for (i, sum) in sums.iter_mut().enumerate() {
        *sum = if best.iter().any(|b| i.abs_diff(2 * b) <= 2) {
            let [sum] = correlate(&x[..len / 2], &y[i..], [0.]);
            sum.max(-1.)
        } else {
            0.
        };
    }
    let [best, _] = two_best(sums, y, len / 2);
    if best == 0 || best + 1 >= sums.len() {
        return 2 * best;
    }
    // The neighbours say whether the best place is between two samples.
    let (a, b, c) = (sums[best - 1], sums[best], sums[best + 1]);
    if c - a > 0.7 * (b - a) {
        2 * best - 1
    } else if a - c > 0.7 * (b - c) {
        2 * best + 1
    } else {
        2 * best
    }
}

/// The two places with the highest correlation for the energy of `y` there.
fn two_best(sums: &[f32], y: &[f32], len: usize) -> [usize; 2] {
    let mut energy = y[..len].iter().fold(1., |sum, y| sum + y * y);
    let mut best = [(-1f32, 0f32, 0), (-1., 0., 1)];
    for (i, &sum) in sums.iter().enumerate() {
        if sum > 0. {
            // Squared, this stays within the range of f32.
            let sum = sum * 1e-12;
            let score = sum * sum;
            let better =
                |(other, its_energy, _): (f32, f32, usize)| score * its_energy > other * energy;
            if better(best[1]) {
                best[1] = (score, energy, i);
                if better(best[0]) {
                    best.swap(0, 1);
                }
            }
        }
        energy += y[i + len] * y[i + len] - y[i] * y[i];
        energy = energy.max(1.);
    }
    best.map(|(_, _, i)| i)
}

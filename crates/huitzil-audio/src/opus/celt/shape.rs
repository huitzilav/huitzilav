// SPDX-License-Identifier: MPL-2.0 AND BSD-3-Clause
//
// Translated to Rust and modified from libopus 1.6.1 (celt/vq.c, celt/cwrs.c, celt/mathops.c).
// Copyright (c) 2007-2008 CSIRO
// Copyright (c) 2007-2009 Xiph.Org Foundation
// Copyright (c) 2007-2009 Timothy B. Terriberry
// Copyright (c) 2002-2008 Jean-Marc Valin
// Licensed under the BSD licence in LICENSES/BSD-3-Clause-Opus.txt.

//! The shape of a band as a number of pulses, and what is done to make it sound less sparse.
use super::tables::{PULSE_COUNTS, WIDEST};
use crate::opus::range::RangeDecoder;
use std::cell::Cell;

/// How much the pulses are spread out over the band.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Spread {
    None,
    Light,
    Normal,
    Aggressive,
}

/// Reads `pulses` pulses, at least one, into `x`, which has at least two elements and gets the length `gain`. `blocks` is
/// how many short blocks `x` consists of. Returns a bit for each of those that isn't empty.
pub fn read_shape(
    range: &mut RangeDecoder,
    x: &mut [f32],
    pulses: usize,
    spread: Spread,
    blocks: usize,
    gain: f32,
) -> u32 {
    let mut counts = [0; WIDEST];
    let counts = &mut counts[..x.len()];
    let energy = read_pulses(range, counts, pulses);
    let gain = 1. / energy.sqrt() * gain;
    for (x, &n) in x.iter_mut().zip(counts.iter()) {
        *x = n as f32 * gain;
    }
    spread_out(x, blocks, pulses, spread);
    if blocks <= 1 {
        return 1;
    }
    counts
        .chunks_exact(x.len() / blocks)
        .enumerate()
        .fold(0, |mask, (i, block)| {
            mask | u32::from(block.iter().fold(0, |any, &n| any | n) != 0) << i
        })
}

/// U(n, k), see [`PULSE_COUNTS`].
#[inline]
fn count(n: usize, k: usize) -> u32 {
    PULSE_COUNTS[n.min(k)][n.max(k)]
}

/// Reads which of all the possible ways to place `k` pulses it is. Returns the sum of the squares.
fn read_pulses(range: &mut RangeDecoder, out: &mut [i32], mut k: usize) -> f32 {
    let n = out.len();
    let mut at = range.number(count(n, k).wrapping_add(count(n, k + 1)));
    let mut energy = 0;
    let (front, last) = out.split_at_mut(n - 2);
    for (out, n) in front.iter_mut().zip((3..=n).rev()) {
        let before = k;
        let negative;
        if k >= n {
            let row = &PULSE_COUNTS[n];
            negative = at >= row[k + 1];
            if negative {
                at -= row[k + 1];
            }
            if row[n] > at {
                k = n - 1;
                while PULSE_COUNTS[k][n] > at {
                    k -= 1;
                }
                at -= PULSE_COUNTS[k][n];
            } else {
                while row[k] > at {
                    k -= 1;
                }
                at -= row[k];
            }
        } else {
            let (same, more) = (PULSE_COUNTS[k][n], PULSE_COUNTS[k + 1][n]);
            if same <= at && at < more {
                at -= same;
                *out = 0;
                continue;
            }
            negative = at >= more;
            if negative {
                at -= more;
            }
            k -= 1;
            while PULSE_COUNTS[k][n] > at {
                k -= 1;
            }
            at -= PULSE_COUNTS[k][n];
        }
        let value = (before - k) as i32;
        energy += value * value;
        *out = if negative { -value } else { value };
    }
    // Two dimensions, then one.
    let before = k;
    let more = 2 * k as u32 + 1;
    let negative = at >= more;
    if negative {
        at -= more;
    }
    k = at.div_ceil(2) as usize;
    if k > 0 {
        at -= 2 * k as u32 - 1;
    }
    let value = (before - k) as i32;
    last[0] = if negative { -value } else { value };
    last[1] = if at > 0 { -(k as i32) } else { k as i32 };
    energy += value * value + (k * k) as i32;
    energy as f32
}

/// Rotates neighbours into each other, forwards and backwards, first those far apart and then those side by side.
fn spread_out(x: &mut [f32], blocks: usize, pulses: usize, spread: Spread) {
    let factor = match spread {
        Spread::None => return,
        Spread::Light => 15,
        Spread::Normal => 10,
        Spread::Aggressive => 5,
    };
    let len = x.len();
    if 2 * pulses >= len {
        return;
    }
    let gain = len as f32 / (len + factor * pulses) as f32;
    let turn = 0.5 * (gain * gain);
    let cos = quarter_cos(turn);
    let sin = quarter_cos(1. - turn);
    let mut far = 0;
    if len >= 8 * blocks {
        // The rounded square root of the block's length.
        far = 1;
        while (far * far + far) * blocks + (blocks >> 2) < len {
            far += 1;
        }
    }
    for x in x.chunks_exact_mut(len / blocks) {
        if far > 0 {
            rotate(x, far, sin, cos);
        }
        rotate_next(x, cos, sin);
    }
}

/// cos(π/2 · x)
fn quarter_cos(x: f32) -> f32 {
    (0.5 * std::f64::consts::PI * f64::from(x)).cos() as f32
}

fn rotate(x: &mut [f32], stride: usize, cos: f32, sin: f32) {
    let turn = |(a, b): (&Cell<f32>, &Cell<f32>)| {
        let (x1, x2) = (a.get(), b.get());
        b.set(cos * x2 + sin * x1);
        a.set(cos * x1 - sin * x2);
    };
    let x = Cell::from_mut(x).as_slice_of_cells();
    let Some(further) = x.get(stride..) else {
        return;
    };
    x.iter().zip(further).for_each(turn);
    let back = further.len().saturating_sub(stride);
    x[..back].iter().zip(&further[..back]).rev().for_each(turn);
}

/// The same for a stride of 1, where one of the two values is the one just worked out.
fn rotate_next(x: &mut [f32], cos: f32, sin: f32) {
    let x = Cell::from_mut(x).as_slice_of_cells();
    let [first, rest @ ..] = x else { return };
    let mut x1 = first.get();
    for (a, b) in x.iter().zip(rest) {
        let x2 = b.get();
        a.set(cos * x1 - sin * x2);
        x1 = cos * x2 + sin * x1;
    }
    let [.., last] = x else { return };
    last.set(x1);
    let back = rest.len().saturating_sub(1);
    let mut x2 = x[back].get();
    for (a, b) in x[..back].iter().zip(rest).rev() {
        let x1 = a.get();
        b.set(cos * x2 + sin * x1);
        x2 = cos * x1 - sin * x2;
    }
    x[0].set(if back > 0 { x2 } else { x[0].get() });
}

/// Gives `x` the length `gain`.
pub fn normalise(x: &mut [f32], gain: f32) {
    let energy = 1e-15 + x.iter().fold(0., |sum, x| sum + x * x);
    let gain = 1. / energy.sqrt() * gain;
    x.iter_mut().for_each(|x| *x *= gain);
}

/// The random numbers of CELT.
#[inline]
pub fn next_random(seed: &mut u32) -> u32 {
    *seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
    *seed
}

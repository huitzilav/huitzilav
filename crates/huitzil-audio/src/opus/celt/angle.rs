// SPDX-License-Identifier: MPL-2.0 AND BSD-3-Clause
//
// Translated to Rust and modified from libopus 1.6.1 (celt/bands.c, celt/mathops.c, celt/mathops.h).
// Copyright (c) 2007-2008 CSIRO
// Copyright (c) 2007-2009 Xiph.Org Foundation
// Copyright (c) 2008-2009 Gregory Maxwell
// Copyright (c) 2002-2008 Jean-Marc Valin
// Copyright (c) 2024 Arm Limited
// Licensed under the BSD licence in LICENSES/BSD-3-Clause-Opus.txt.

//! The angle that says how the energy of a band is split between two halves, or between middle and side.
//!
//! The bits for both sides follow from it, so everything here is in whole numbers.
use super::allocation::BIT;
use super::bands::Shapes;
use super::tables::LOG_WIDTH;

/// A quarter turn: all energy is in the second part.
pub const QUARTER: i32 = 16384;

pub struct Angle {
    /// From 0 to [`QUARTER`].
    pub angle: i32,
    /// The gains of both parts.
    pub first: f32,
    pub second: f32,
    /// How many more eighths of bits the first part gets than the second.
    pub lead: i32,
    /// Eighths of bits that the angle took.
    pub used: i32,
    /// Whether one channel has the opposite sign, if both have the same shape.
    pub opposite: bool,
}

/// What is divided.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Between {
    Channels,
    /// Two halves of a band with one long or several short blocks.
    Halves {
        short: bool,
    },
}

impl Shapes<'_, '_> {
    /// Reads the angle for parts of `n` coefficients in `blocks` blocks each, and takes its bits from `bits`. `fill` has a
    /// bit for each block with something to fold, first those of the first part. Those of an empty part are cleared.
    pub fn read_angle(
        &mut self,
        between: Between,
        n: usize,
        blocks: usize,
        log: i32,
        bits: &mut i32,
        fill: &mut u32,
    ) -> Angle {
        let stereo = between == Between::Channels;
        let most = LOG_WIDTH[self.band] + log * BIT;
        let offset = (most >> 1) - if stereo && n == 2 { 16 } else { 4 };
        let steps = if stereo && self.band >= self.intensity {
            1
        } else {
            step_count(n as i32, *bits, offset, most, stereo)
        };
        let before = self.range.tell_eighths();
        let mut angle = 0;
        let mut opposite = false;
        if steps != 1 {
            angle = match between {
                Between::Channels if n > 2 => self.read_step(steps),
                Between::Halves { short: false } => self.read_triangular(steps),
                _ => self.range.number(steps as u32 + 1) as i32,
            } * QUARTER
                / steps;
        } else if stereo && *bits > 2 * BIT && self.left > 2 * BIT {
            // The bit is read even if it isn't used.
            opposite = self.range.bit(2) && !self.mono_out;
        }
        let used = self.range.tell_eighths() - before;
        *bits -= used;
        let (first, second, lead) = match angle {
            0 => {
                *fill &= (1 << blocks) - 1;
                (32767, 0, -QUARTER)
            }
            QUARTER => {
                *fill &= ((1 << blocks) - 1) << blocks;
                (0, 32767, QUARTER)
            }
            _ => {
                let (first, second) = (exact_cos(angle), exact_cos(QUARTER - angle));
                let lead = multiply((n as i32 - 1) << 7, log_tan(second, first));
                (first, second, lead)
            }
        };
        Angle {
            angle,
            first: first as f32 * (1. / 32768.),
            second: second as f32 * (1. / 32768.),
            lead,
            used,
            opposite,
        }
    }

    /// Up to the middle all steps are three times as likely as after it.
    fn read_step(&mut self, steps: i32) -> i32 {
        let half = steps as u32 / 2;
        let wide = 3 * (half + 1);
        let total = wide + half;
        let at = self.range.look(total);
        if at < wide {
            let x = at / 3;
            self.range.take(3 * x, 3 * x + 3, total);
            x as i32
        } else {
            self.range.take(at, at + 1, total);
            (half + 1 + at - wide) as i32
        }
    }

    /// The middle is the most likely.
    fn read_triangular(&mut self, steps: i32) -> i32 {
        let steps = steps as u32;
        let half = steps / 2;
        let total = (half + 1) * (half + 1);
        let at = self.range.look(total);
        let (x, low, size);
        if at < half * (half + 1) / 2 {
            x = ((8 * at + 1).isqrt() - 1) / 2;
            size = x + 1;
            low = x * (x + 1) / 2;
        } else {
            x = (2 * (steps + 1) - (8 * (total - at - 1) + 1).isqrt()) / 2;
            size = steps + 1 - x;
            low = total - (steps + 1 - x) * (steps + 2 - x) / 2;
        }
        self.range.take(low, low + size, total);
        x as i32
    }
}

/// How many steps the angle has, depending on the bits there are.
fn step_count(n: i32, bits: i32, offset: i32, most: i32, stereo: bool) -> i32 {
    /// 2^14 · 2^(i/8)
    const POWERS: [i32; 8] = [16384, 17866, 19483, 21247, 23170, 25267, 27554, 30048];
    let numbers = 2 * n - 1 - i32::from(stereo && n == 2);
    // The second limit leaves enough for at least one pulse in a side that has all the energy.
    let share = ((bits + numbers * offset) / numbers)
        .min(bits - most - 4 * BIT)
        .min(8 * BIT);
    if share < BIT / 2 {
        1
    } else {
        ((POWERS[(share & 7) as usize] >> (14 - (share >> 3))) + 1) >> 1 << 1
    }
}

/// The rounded product of two numbers of 16 bits, as a fraction of 2^15.
fn multiply(a: i32, b: i32) -> i32 {
    (16384 + i32::from(a as i16) * i32::from(b as i16)) >> 15
}

/// A cosine that is the same on all machines.
fn exact_cos(x: i32) -> i32 {
    let x = (4096 + x * x) >> 13;
    1 + 32767 - x + multiply(x, -7651 + multiply(x, 8277 + multiply(-626, x)))
}

/// The logarithm of sin / cos in 1/2048, the same on all machines.
fn log_tan(sin: i32, cos: i32) -> i32 {
    let log = |x: i32| 32 - x.leading_zeros() as i32;
    let (log_sin, log_cos) = (log(sin), log(cos));
    let rest = |x: i32| multiply(x, multiply(x, -2597) + 7932);
    (log_sin - log_cos) * 2048 + rest(sin << (15 - log_sin)) - rest(cos << (15 - log_cos))
}

// SPDX-License-Identifier: MPL-2.0 AND BSD-3-Clause
//
// Translated to Rust and modified from libopus 1.6.1 (celt/bands.c).
// Copyright (c) 2007-2008 CSIRO
// Copyright (c) 2007-2009 Xiph.Org Foundation
// Copyright (c) 2008-2009 Gregory Maxwell
// Licensed under the BSD licence in LICENSES/BSD-3-Clause-Opus.txt.

//! The shapes of all bands: pulses where there are bits for them, otherwise noise or a copy of lower bands.
use super::allocation::{Allocation, BIT, PulseBits, pulses};
use super::angle::{Between, QUARTER};
use super::resolution::{deinterleave, haar, interleave};
use super::shape::{Spread, next_random, normalise, read_shape};
use super::tables::{BANDS, EDGES, WIDEST};
use crate::opus::range::RangeDecoder;
use std::ops::Range;

/// The longest frame.
pub const LONGEST: usize = 960;
/// Bands can be copied from everything below the last one.
const COPIED: usize = EDGES_BEFORE_LAST * 8;
const EDGES_BEFORE_LAST: usize = 78;

/// One bit for each short block of a band that has anything in it, for both channels.
pub type Filled = [[u8; 2]; BANDS];

/// The shapes read so far, for bands to be copied from.
pub struct Lower([[f32; COPIED]; 2]);
impl Lower {
    pub fn new() -> Self {
        Self([[0.; COPIED]; 2])
    }

    /// The first band of a hybrid frame can be narrower than the second one. Repeat its end, so that the second one can be
    /// copied from it.
    fn stretch(&mut self, start: usize, log: usize, dual: bool) {
        let first = (EDGES[start + 1] - EDGES[start]) << log;
        let second = (EDGES[start + 2] - EDGES[start + 1]) << log;
        for x in &mut self.0[..1 + usize::from(dual)] {
            x.copy_within(2 * first - second..first, first);
        }
    }
}

/// What the header of the frame says about the shapes.
pub struct Settings<'a> {
    pub bands: Range<usize>,
    /// Logarithm of the frame size in shortest blocks.
    pub log: usize,
    pub transient: bool,
    pub spread: Spread,
    pub resolution: &'a [i8; BANDS],
    pub allocation: &'a Allocation,
    /// Eighths of bits for everything up to the end of the shapes.
    pub total: i32,
    /// Don't use opposite signs, because both channels will be added.
    pub mono_out: bool,
}

/// The state while the shapes are read.
pub struct Shapes<'a, 'b> {
    pub range: &'a mut RangeDecoder<'b>,
    pub band: usize,
    pub intensity: usize,
    pub mono_out: bool,
    /// Eighths of bits left in the frame.
    pub left: i32,
    spread: Spread,
    resolution: i32,
    seed: u32,
}

/// Reads all bands into `x`, for one or two channels. `seed` is for the noise.
pub fn read_shapes(
    range: &mut RangeDecoder,
    s: &Settings,
    x: [&mut [f32]; 2],
    channels: usize,
    lower: &mut Lower,
    seed: &mut u32,
) -> Filled {
    let a = s.allocation;
    let log = s.log;
    let start = s.bands.start;
    let blocks = if s.transient { 1 << log } else { 1 };
    let all_blocks = (1u32 << blocks) - 1;
    let [x, y] = x;
    let mut filled = [[0; 2]; BANDS];
    let mut balance = a.balance;
    let mut dual = a.dual;
    // The band above those that can be copied, or `start` if there are none yet.
    let mut top = 0;
    let mut raise_top = true;
    let base = EDGES[start] << log;
    let mut state = Shapes {
        range,
        band: start,
        intensity: a.intensity,
        mono_out: s.mono_out,
        left: 0,
        spread: s.spread,
        resolution: 0,
        seed: *seed,
    };
    for i in s.bands.clone() {
        let at = EDGES[i] << log..EDGES[i + 1] << log;
        let n = at.len();
        let used = state.range.tell_eighths();
        if i != start {
            balance -= used;
        }
        state.band = i;
        state.left = s.total - used - 1;
        state.resolution = s.resolution[i].into();
        let bits = if i < a.coded_end {
            let share = balance / (a.coded_end - i).min(3) as i32;
            (a.shape[i] + share).min(state.left + 1).clamp(0, 16383)
        } else {
            0
        };
        if (at.start >= base + n || i == start + 1) && (raise_top || top == 0) {
            top = i;
        }
        if i == start + 1 {
            lower.stretch(start, log, dual);
        }
        // Where the band is copied from, and which blocks have anything there.
        let mut from = None;
        let mut fill = [all_blocks; 2];
        if top != 0 && (s.spread != Spread::Aggressive || blocks > 1 || state.resolution < 0) {
            let low = (EDGES[top] << log).saturating_sub(base + n);
            from = Some(low);
            fill = blocks_between(&filled, low + base..low + base + n, top, i, log);
        }
        if dual && i == a.intensity {
            dual = false;
            let [left, right] = &mut lower.0;
            for (l, r) in left[..at.start - base].iter_mut().zip(right) {
                *l = 0.5 * (*l + *r);
            }
        }
        // The last band is never copied.
        let keep = (i + 1 < s.bands.end).then_some(at.start - base);
        let x = &mut x[at.clone()];
        let masks = if channels == 1 {
            let mask = fill[0] | fill[1];
            [state.band(x, bits, blocks, &mut lower.0[0], from, keep, log, 1., mask); 2]
        } else {
            let y = &mut y[at.clone()];
            let [left, right] = &mut lower.0;
            if dual {
                [
                    state.band(x, bits / 2, blocks, left, from, keep, log, 1., fill[0]),
                    state.band(y, bits / 2, blocks, right, from, keep, log, 1., fill[1]),
                ]
            } else {
                let mask = fill[0] | fill[1];
                [state.stereo(x, y, bits, blocks, left, from, keep, log, mask); 2]
            }
        };
        filled[i] = masks.map(|mask| mask as u8);
        balance += a.shape[i] + used;
        // Only bands with more than a bit per coefficient are worth copying.
        raise_top = bits > (n as i32) * BIT;
    }
    *seed = state.seed;
    filled
}

/// What the bands that cover `from` have in their blocks.
fn blocks_between(
    filled: &Filled,
    from: Range<usize>,
    top: usize,
    band: usize,
    log: usize,
) -> [u32; 2] {
    let mut first = top - 1;
    while EDGES[first] << log > from.start {
        first -= 1;
    }
    let mut end = top;
    while end < band && EDGES[end] << log < from.end {
        end += 1;
    }
    filled[first..end].iter().fold([0; 2], |all, f| {
        [all[0] | u32::from(f[0]), all[1] | u32::from(f[1])]
    })
}

impl Shapes<'_, '_> {
    /// One sample is nothing but a sign.
    fn sign(&mut self) -> f32 {
        if self.left >= BIT {
            self.left -= BIT;
            if self.range.plain_bits(1) != 0 {
                return -1.;
            }
        }
        1.
    }

    /// A band of one channel. `from` is where to copy from in `lower` if there are no bits, `keep` where to put the result
    /// for higher bands.
    #[allow(clippy::too_many_arguments)]
    fn band(
        &mut self,
        x: &mut [f32],
        bits: i32,
        blocks: usize,
        lower: &mut [f32; COPIED],
        from: Option<usize>,
        keep: Option<usize>,
        log: usize,
        gain: f32,
        fill: u32,
    ) -> u32 {
        let n = x.len();
        if n == 1 {
            x[0] = self.sign();
            if let Some(keep) = keep {
                lower[keep] = x[0];
            }
            return 1;
        }
        let mut copy = [0.; WIDEST];
        let copy = from.map(|from| {
            let copy = &mut copy[..n];
            copy.copy_from_slice(&lower[from..][..n]);
            copy
        });
        let mask = self.resolved(x, bits, blocks, copy, log, gain, fill);
        if let Some(keep) = keep {
            let scale = (n as f32).sqrt();
            for (to, x) in lower[keep..][..n].iter_mut().zip(x) {
                *to = scale * *x;
            }
        }
        mask
    }

    /// Reads the band with the resolution that was chosen for it, and undoes that.
    #[allow(clippy::too_many_arguments)]
    fn resolved(
        &mut self,
        x: &mut [f32],
        bits: i32,
        blocks: usize,
        mut copy: Option<&mut [f32]>,
        log: usize,
        gain: f32,
        mut fill: u32,
    ) -> u32 {
        /// Two blocks become one that has anything if one of them has.
        const JOINED: [u32; 16] = [0, 1, 1, 1, 2, 3, 3, 3, 2, 3, 3, 3, 2, 3, 3, 3];
        const PARTED: [u32; 16] = [
            0x00, 0x03, 0x0c, 0x0f, 0x30, 0x33, 0x3c, 0x3f, 0xc0, 0xc3, 0xcc, 0xcf, 0xf0, 0xf3,
            0xfc, 0xff,
        ];
        let long = blocks == 1;
        let mut blocks = blocks;
        let mut len = x.len() / blocks;
        let joins = self.resolution.max(0) as usize;
        for k in 0..joins {
            if let Some(copy) = &mut copy {
                haar(copy, 1 << k);
            }
            fill = JOINED[(fill & 15) as usize] | JOINED[(fill >> 4 & 15) as usize] << 2;
        }
        blocks >>= joins;
        len <<= joins;
        let mut parts = 0;
        while len & 1 == 0 && self.resolution + parts < 0 {
            if let Some(copy) = &mut copy {
                haar(copy, blocks);
            }
            fill |= fill << blocks;
            blocks <<= 1;
            len >>= 1;
            parts += 1;
        }
        if blocks > 1
            && let Some(copy) = &mut copy
        {
            deinterleave(copy, blocks << joins, long);
        }
        let mut mask = self.part(x, bits, blocks, copy.as_deref(), log as i32, gain, fill);
        if blocks > 1 {
            interleave(x, blocks << joins, long);
        }
        for _ in 0..parts {
            blocks >>= 1;
            mask |= mask >> blocks;
            haar(x, blocks);
        }
        for k in 0..joins {
            mask = PARTED[(mask & 15) as usize];
            haar(x, 1 << k);
        }
        mask & ((1 << (blocks << joins)) - 1)
    }

    /// Cuts the band in two as long as there are more bits than a number of 32 bits can hold.
    #[allow(clippy::too_many_arguments)]
    fn part(
        &mut self,
        x: &mut [f32],
        bits: i32,
        blocks: usize,
        copy: Option<&[f32]>,
        log: i32,
        gain: f32,
        fill: u32,
    ) -> u32 {
        let cost = PulseBits::new(self.band, log);
        if log == -1 || bits <= cost.most() + 12 || x.len() <= 2 {
            return self.leaf(x, bits, blocks, copy, cost, gain, fill);
        }
        let n = x.len() / 2;
        let log = log - 1;
        let short = blocks > 1;
        let half_blocks = blocks.div_ceil(2);
        let mut bits = bits;
        let mut fill = if short { fill } else { fill & 1 | fill << 1 };
        let between = Between::Halves { short };
        let a = self.read_angle(between, n, half_blocks, log, &mut bits, &mut fill);
        let mut lead = a.lead;
        if short && a.angle & 0x3fff != 0 {
            // More for the quieter half, as sounds are masked for longer after a loud one than before it.
            if a.angle > 8192 {
                lead -= lead >> (4 - log);
            } else {
                lead = (lead + ((n as i32) << 3 >> (5 - log))).min(0);
            }
        }
        let mut first = ((bits - lead) / 2).min(bits).max(0);
        let mut second = bits - first;
        self.left -= a.used;
        let before = self.left;
        let (x, y) = x.split_at_mut(n);
        let (copy_x, copy_y) = copy.map(|c| c.split_at(n)).unzip();
        let shift = blocks >> 1;
        // What the first of the two leaves over goes to the other one.
        let spare = |given: i32, left: i32| (given - (before - left) - 3 * BIT).max(0);
        let (gain_x, gain_y) = (gain * a.first, gain * a.second);
        let fill_y = fill >> half_blocks;
        if first >= second {
            let mask = self.part(x, first, half_blocks, copy_x, log, gain_x, fill);
            if a.angle != 0 {
                second += spare(first, self.left);
            }
            mask | self.part(y, second, half_blocks, copy_y, log, gain_y, fill_y) << shift
        } else {
            let mask = self.part(y, second, half_blocks, copy_y, log, gain_y, fill_y) << shift;
            if a.angle != QUARTER {
                first += spare(second, self.left);
            }
            mask | self.part(x, first, half_blocks, copy_x, log, gain_x, fill)
        }
    }

    /// Pulses, or if there are no bits for them a copy or noise.
    #[allow(clippy::too_many_arguments)]
    fn leaf(
        &mut self,
        x: &mut [f32],
        bits: i32,
        blocks: usize,
        copy: Option<&[f32]>,
        cost: PulseBits,
        gain: f32,
        fill: u32,
    ) -> u32 {
        let mut step = cost.closest(bits);
        self.left -= cost.bits(step);
        while self.left < 0 && step > 0 {
            self.left += cost.bits(step);
            step -= 1;
            self.left -= cost.bits(step);
        }
        if step != 0 {
            return read_shape(self.range, x, pulses(step), self.spread, blocks, gain);
        }
        let all = (1 << blocks) - 1;
        let fill = fill & all;
        if fill == 0 {
            x.fill(0.);
            return 0;
        }
        let mask = if let Some(copy) = copy {
            for (x, copy) in x.iter_mut().zip(copy) {
                // A little noise, so that it can't be all zeros.
                let up = next_random(&mut self.seed) & 0x8000 != 0;
                *x = copy + if up { 1. / 256. } else { -1. / 256. };
            }
            fill
        } else {
            for x in x.iter_mut() {
                *x = (next_random(&mut self.seed) as i32 >> 20) as f32;
            }
            all
        };
        normalise(x, gain);
        mask
    }

    /// A band of both channels as middle and side.
    #[allow(clippy::too_many_arguments)]
    fn stereo(
        &mut self,
        x: &mut [f32],
        y: &mut [f32],
        mut bits: i32,
        blocks: usize,
        lower: &mut [f32; COPIED],
        from: Option<usize>,
        keep: Option<usize>,
        log: usize,
        mut fill: u32,
    ) -> u32 {
        let n = x.len();
        if n == 1 {
            x[0] = self.sign();
            y[0] = self.sign();
            if let Some(keep) = keep {
                lower[keep] = x[0];
            }
            return 1;
        }
        let whole_fill = fill;
        let between = Between::Channels;
        let a = self.read_angle(between, n, blocks, log as i32, &mut bits, &mut fill);
        self.left -= a.used;
        let mask;
        if n == 2 {
            // The side is at a right angle to the middle, so all it needs is a sign.
            let for_sign = if a.angle != 0 && a.angle != QUARTER {
                BIT
            } else {
                0
            };
            self.left -= for_sign;
            let minus = for_sign != 0 && self.range.plain_bits(1) != 0;
            let (one, other) = if a.angle > 8192 {
                (&mut *y, &mut *x)
            } else {
                (&mut *x, &mut *y)
            };
            let bits = bits - for_sign;
            mask = self.band(one, bits, blocks, lower, from, keep, log, 1., whole_fill);
            let sign = if minus { -1. } else { 1. };
            other[0] = -sign * one[1];
            other[1] = sign * one[0];
            for (x, y) in x.iter_mut().zip(y.iter_mut()) {
                let (middle, side) = (a.first * *x, a.second * *y);
                (*x, *y) = (middle - side, middle + side);
            }
        } else {
            let mut first = ((bits - a.lead) / 2).min(bits).max(0);
            let mut second = bits - first;
            let before = self.left;
            let spare = |given: i32, left: i32| (given - (before - left) - 3 * BIT).max(0);
            // The side is never copied from other bands, because its high bits of `fill` are always clear. The middle
            // keeps the length 1, for the bands that are copied from it.
            let log_side = log;
            let side_fill = fill >> blocks;
            if first >= second {
                let m = self.band(x, first, blocks, lower, from, keep, log, 1., fill);
                if a.angle != 0 {
                    second += spare(first, self.left);
                }
                mask = m | self.resolved(y, second, blocks, None, log_side, a.second, side_fill);
            } else {
                let m = self.resolved(y, second, blocks, None, log_side, a.second, side_fill);
                if a.angle != QUARTER {
                    first += spare(second, self.left);
                }
                mask = m | self.band(x, first, blocks, lower, from, keep, log, 1., fill);
            }
            to_left_and_right(x, y, a.first);
        }
        if a.opposite {
            y.iter_mut().for_each(|y| *y = -*y);
        }
        mask
    }
}

/// From a middle of length 1, to be scaled with `gain`, and a side to left and right of length 1.
fn to_left_and_right(x: &mut [f32], y: &mut [f32], gain: f32) {
    let (mut both, mut side) = (0., 0.);
    for (x, y) in x.iter().zip(y.iter()) {
        both += y * x;
        side += y * y;
    }
    let both = gain * both;
    let left = gain * gain + side - 2. * both;
    let right = gain * gain + side + 2. * both;
    if right < 6e-4 || left < 6e-4 {
        y.copy_from_slice(x);
        return;
    }
    let (left, right) = (1. / left.sqrt(), 1. / right.sqrt());
    for (x, y) in x.iter_mut().zip(y) {
        let (middle, side) = (gain * *x, *y);
        (*x, *y) = (left * (middle - side), right * (middle + side));
    }
}

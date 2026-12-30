// SPDX-License-Identifier: MPL-2.0 AND BSD-3-Clause
//
// Translated to Rust and modified from libopus 1.6.1 (celt/bands.c).
// Copyright (c) 2007-2008 CSIRO
// Copyright (c) 2007-2009 Xiph.Org Foundation
// Copyright (c) 2008-2009 Gregory Maxwell
// Licensed under the BSD licence in LICENSES/BSD-3-Clause-Opus.txt.

//! The shapes of all bands: pulses where there are bits for them, otherwise noise or a copy of lower bands.
use super::allocation::{Allocation, BIT, PulseBits, pulses};
use super::angle::{Angle, Between, QUARTER};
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

/// What a band, or a part of it, is read with.
#[derive(Clone, Copy)]
struct Share {
    /// Eighths of bits.
    bits: i32,
    /// Short blocks, or 1.
    blocks: usize,
    /// Logarithm of the size in shortest blocks, −1 for half of one.
    log: i32,
    /// The length of the result.
    gain: f32,
    /// A bit for each block that has something to copy.
    fill: u32,
}

/// Where in the lower bands to copy from if there are no bits, and where to put the result for higher bands.
#[derive(Clone, Copy)]
struct Places {
    from: Option<usize>,
    keep: Option<usize>,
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
    /// Room for the pulses of one shape. Clearing it for each one took 5 % of the time on a small core.
    counts: [i32; WIDEST],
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
        counts: [0; WIDEST],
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
        let places = Places { from, keep };
        let x = &mut x[at.clone()];
        let both = Share {
            bits,
            blocks,
            log: log as i32,
            gain: 1.,
            fill: fill[0] | fill[1],
        };
        let [left, right] = &mut lower.0;
        let masks = if channels == 1 {
            [state.band(x, both, left, places); 2]
        } else if dual {
            let [one, other] = fill.map(|fill| Share {
                bits: bits / 2,
                fill,
                ..both
            });
            let y = &mut y[at.clone()];
            [
                state.band(x, one, left, places),
                state.band(y, other, right, places),
            ]
        } else {
            [state.stereo(x, &mut y[at.clone()], both, left, places); 2]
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

    /// A band of one channel.
    fn band(
        &mut self,
        x: &mut [f32],
        share: Share,
        lower: &mut [f32; COPIED],
        places: Places,
    ) -> u32 {
        let n = x.len();
        if n == 1 {
            x[0] = self.sign();
            if let Some(keep) = places.keep {
                lower[keep] = x[0];
            }
            return 1;
        }
        let mut copy = [0.; WIDEST];
        let copy = places.from.map(|from| {
            let copy = &mut copy[..n];
            copy.copy_from_slice(&lower[from..][..n]);
            copy
        });
        let mask = self.resolved(x, share, copy);
        if let Some(keep) = places.keep {
            let scale = (n as f32).sqrt();
            for (to, x) in lower[keep..][..n].iter_mut().zip(x) {
                *to = scale * *x;
            }
        }
        mask
    }

    /// Reads the band with the resolution that was chosen for it, and undoes that.
    fn resolved(&mut self, x: &mut [f32], share: Share, mut copy: Option<&mut [f32]>) -> u32 {
        /// Two blocks become one that has anything if one of them has.
        const JOINED: [u32; 16] = [0, 1, 1, 1, 2, 3, 3, 3, 2, 3, 3, 3, 2, 3, 3, 3];
        const PARTED: [u32; 16] = [
            0x00, 0x03, 0x0c, 0x0f, 0x30, 0x33, 0x3c, 0x3f, 0xc0, 0xc3, 0xcc, 0xcf, 0xf0, 0xf3,
            0xfc, 0xff,
        ];
        let Share {
            mut blocks,
            mut fill,
            ..
        } = share;
        let long = blocks == 1;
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
        let share = Share {
            blocks,
            fill,
            ..share
        };
        let mut mask = self.part(x, share, copy.as_deref());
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
    fn part(&mut self, x: &mut [f32], share: Share, copy: Option<&[f32]>) -> u32 {
        let cost = PulseBits::new(self.band, share.log);
        if share.log == -1 || share.bits <= cost.most() + 12 || x.len() <= 2 {
            return self.leaf(x, share, copy, cost);
        }
        let n = x.len() / 2;
        let log = share.log - 1;
        let short = share.blocks > 1;
        let blocks = share.blocks.div_ceil(2);
        let Share {
            mut bits, mut fill, ..
        } = share;
        if !short {
            fill = fill & 1 | fill << 1;
        }
        let a = self.read_angle(
            Between::Halves { short },
            n,
            blocks,
            log,
            &mut bits,
            &mut fill,
        );
        let mut lead = a.lead;
        if short && a.angle & 0x3fff != 0 {
            // More for the quieter half, as sounds are masked for longer after a loud one than before it.
            if a.angle > 8192 {
                lead -= lead >> (4 - log);
            } else {
                lead = (lead + ((n as i32) << 3 >> (5 - log))).min(0);
            }
        }
        let half = |bits, gain, fill| Share {
            bits,
            blocks,
            log,
            gain: share.gain * gain,
            fill,
        };
        let mut first = half(((bits - lead) / 2).min(bits).max(0), a.first, fill);
        let mut second = half(bits - first.bits, a.second, fill >> blocks);
        self.left -= a.used;
        let before = self.left;
        let (x, y) = x.split_at_mut(n);
        let (copy_x, copy_y) = copy.map(|c| c.split_at(n)).unzip();
        let shift = share.blocks >> 1;
        if first.bits >= second.bits {
            let mask = self.part(x, first, copy_x);
            if a.angle != 0 {
                second.bits += self.spare(first.bits, before);
            }
            mask | self.part(y, second, copy_y) << shift
        } else {
            let mask = self.part(y, second, copy_y) << shift;
            if a.angle != QUARTER {
                first.bits += self.spare(second.bits, before);
            }
            mask | self.part(x, first, copy_x)
        }
    }

    /// What the first of two parts leaves over for the other one, except for three bits. `before` is what was left in the
    /// frame before it.
    fn spare(&self, given: i32, before: i32) -> i32 {
        (given - (before - self.left) - 3 * BIT).max(0)
    }

    /// Pulses, or if there are no bits for them a copy or noise.
    fn leaf(&mut self, x: &mut [f32], share: Share, copy: Option<&[f32]>, cost: PulseBits) -> u32 {
        let Share { blocks, gain, .. } = share;
        let mut step = cost.closest(share.bits);
        self.left -= cost.bits(step);
        while self.left < 0 && step > 0 {
            self.left += cost.bits(step);
            step -= 1;
            self.left -= cost.bits(step);
        }
        if step != 0 {
            return read_shape(
                self.range,
                x,
                pulses(step),
                self.spread,
                blocks,
                gain,
                &mut self.counts,
            );
        }
        let all = (1 << blocks) - 1;
        let fill = share.fill & all;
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
    fn stereo(
        &mut self,
        x: &mut [f32],
        y: &mut [f32],
        share: Share,
        lower: &mut [f32; COPIED],
        places: Places,
    ) -> u32 {
        let n = x.len();
        if n == 1 {
            x[0] = self.sign();
            y[0] = self.sign();
            if let Some(keep) = places.keep {
                lower[keep] = x[0];
            }
            return 1;
        }
        let Share {
            mut bits,
            blocks,
            log,
            mut fill,
            ..
        } = share;
        let a = self.read_angle(Between::Channels, n, blocks, log, &mut bits, &mut fill);
        self.left -= a.used;
        let mask;
        if n == 2 {
            mask = self.pair(x, y, &a, Share { bits, ..share }, lower, places);
        } else {
            // The side is never copied from other bands, because its high bits of `fill` are always clear. The middle
            // keeps the length 1, for the bands that are copied from it.
            let mut middle = Share {
                bits: ((bits - a.lead) / 2).min(bits).max(0),
                fill,
                ..share
            };
            let mut side = Share {
                bits: bits - middle.bits,
                fill: fill >> blocks,
                gain: a.second,
                ..share
            };
            let before = self.left;
            if middle.bits >= side.bits {
                let m = self.band(x, middle, lower, places);
                if a.angle != 0 {
                    side.bits += self.spare(middle.bits, before);
                }
                mask = m | self.resolved(y, side, None);
            } else {
                let m = self.resolved(y, side, None);
                if a.angle != QUARTER {
                    middle.bits += self.spare(side.bits, before);
                }
                mask = m | self.band(x, middle, lower, places);
            }
            to_left_and_right(x, y, a.first);
        }
        if a.opposite {
            y.iter_mut().for_each(|y| *y = -*y);
        }
        mask
    }

    /// Two coefficients of both channels. The side is at a right angle to the middle, so all it needs is a sign.
    fn pair(
        &mut self,
        x: &mut [f32],
        y: &mut [f32],
        a: &Angle,
        share: Share,
        lower: &mut [f32; COPIED],
        places: Places,
    ) -> u32 {
        let has_sign = a.angle != 0 && a.angle != QUARTER;
        let bits = if has_sign { BIT } else { 0 };
        self.left -= bits;
        let minus = has_sign && self.range.plain_bits(1) != 0;
        let (one, other) = if a.angle > 8192 {
            (&mut *y, &mut *x)
        } else {
            (&mut *x, &mut *y)
        };
        let share = Share {
            bits: share.bits - bits,
            ..share
        };
        let mask = self.band(one, share, lower, places);
        let sign = if minus { -1. } else { 1. };
        other[0] = -sign * one[1];
        other[1] = sign * one[0];
        for (x, y) in x.iter_mut().zip(y) {
            let (middle, side) = (a.first * *x, a.second * *y);
            (*x, *y) = (middle - side, middle + side);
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

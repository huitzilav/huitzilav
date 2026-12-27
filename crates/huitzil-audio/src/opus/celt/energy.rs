// SPDX-License-Identifier: MPL-2.0 AND BSD-3-Clause
//
// Translated to Rust and modified from libopus 1.6.1 (celt/quant_bands.c, celt/laplace.c, celt/celt_decoder.c).
// Copyright (c) 2007-2010 CSIRO
// Copyright (c) 2007-2010 Xiph.Org Foundation
// Copyright (c) 2008 Gregory Maxwell
// Licensed under the BSD licence in LICENSES/BSD-3-Clause-Opus.txt.

//! The level of each band: predicted, then corrected in three steps from coarse to fine. Levels are powers of two.
use super::allocation::{Allocation, MOST_FINE_BITS};
use super::tables::{BANDS, LEVEL_ODDS};
use crate::opus::range::RangeDecoder;
use std::ops::Range;

/// The levels of both channels.
pub type Levels = [[f32; BANDS]; 2];
/// The level of a band without sound.
pub const SILENT: f32 = -28.;

/// What is kept of the last frames.
pub struct History {
    pub now: Levels,
    pub last: Levels,
    pub before_last: Levels,
    /// A slowly rising floor, for the noise after lost frames.
    pub background: Levels,
}
impl History {
    pub fn new() -> Self {
        Self {
            now: [[0.; BANDS]; 2],
            last: [[SILENT; BANDS]; 2],
            before_last: [[SILENT; BANDS]; 2],
            background: [[0.; BANDS]; 2],
        }
    }

    /// After lost frames the prediction could start too high, which would be loud. `missing` is their length in blocks of
    /// this frame's size, whose logarithm is `log`.
    pub fn play_safe(&mut self, bands: Range<usize>, missing: u32, log: usize) {
        let safety = [1.5, 0.5, 0., 0.][log];
        for c in 0..2 {
            for i in bands.clone() {
                let (now, last, before) = (self.now[c][i], self.last[c][i], self.before_last[c][i]);
                let level = if now < last.max(before) {
                    // It is getting quieter: go on like that.
                    let slope = (last - now).max(0.5 * (before - now)).min(2.);
                    (now - ((1 + missing) as f32 * slope).max(0.)).max(-20.)
                } else {
                    now.min(last).min(before)
                };
                self.now[c][i] = level - safety;
            }
        }
    }

    /// Goes on to the next frame. `blocks` is the time since the last good frame in shortest blocks.
    pub fn finish(&mut self, bands: Range<usize>, transient: bool, blocks: u32) {
        if transient {
            for (last, now) in self.last.iter_mut().zip(&self.now) {
                for (last, now) in last.iter_mut().zip(now) {
                    *last = last.min(*now);
                }
            }
        } else {
            self.before_last = self.last;
            self.last = self.now;
        }
        let rise = blocks.min(160) as f32 * 0.001;
        for (floor, now) in self.background.iter_mut().zip(&self.now) {
            for (floor, now) in floor.iter_mut().zip(now) {
                *floor = (*floor + rise).min(*now);
            }
        }
        for i in (0..bands.start).chain(bands.end..BANDS) {
            for c in 0..2 {
                self.now[c][i] = 0.;
                self.last[c][i] = SILENT;
                self.before_last[c][i] = SILENT;
            }
        }
    }
}

/// Reads whole steps of 6 dB. `intra` predicts from the bands below only, not from the last frame.
pub fn read_coarse(
    range: &mut RangeDecoder,
    levels: &mut Levels,
    bands: Range<usize>,
    channels: usize,
    log: usize,
    intra: bool,
) {
    let (from_last, from_below) = if intra {
        (0., 4915. / 32768.)
    } else {
        [
            (29440. / 32768., 30147. / 32768.),
            (26112. / 32768., 22282. / 32768.),
            (21248. / 32768., 12124. / 32768.),
            (16384. / 32768., 6554. / 32768.),
        ][log]
    };
    let odds = &LEVEL_ODDS[log][usize::from(intra)];
    let total = 8 * range.len() as i32;
    let mut below = [0f32; 2];
    for i in bands {
        for (levels, below) in levels[..channels].iter_mut().zip(&mut below) {
            let step = match total - range.tell() {
                15.. => read_step(range, odds[i]),
                2.. => [0, -1, 1][range.symbol(&[2u8, 1, 0], 2)],
                1 => -i32::from(range.bit(1)),
                _ => -1,
            } as f32;
            levels[i] = from_last * levels[i].max(-9.) + *below + step;
            *below = *below + step - from_below * step;
        }
    }
}

/// A number that gets less likely with its distance from zero. The odds of zero are in 1/256, and so is what is left of
/// them with each step away from it.
fn read_step(range: &mut RangeDecoder, (zero, decay): (u8, u8)) -> i32 {
    const TOTAL: u32 = 1 << 15;
    let decay = u32::from(decay) << 6;
    let mut odds = u32::from(zero) << 7;
    let at = range.look_bits(15);
    let (mut value, mut low) = (0, 0);
    if at >= odds {
        value = 1;
        low = odds;
        // 16 steps in each direction can always be coded, so 32 parts are kept for them.
        odds = (((TOTAL - 32 - odds) * (16384 - decay)) >> 15) + 1;
        while odds > 1 && at >= low + 2 * odds {
            odds *= 2;
            low += odds;
            odds = (((odds - 2) * decay) >> 15) + 1;
            value += 1;
        }
        if odds <= 1 {
            let more = (at - low) >> 1;
            value += more as i32;
            low += 2 * more;
        }
        if at < low + odds {
            value = -value;
        } else {
            low += odds;
        }
    }
    range.take(low, (low + odds).min(TOTAL), TOTAL);
    value
}

/// Reads the bits that the allocation gave to each level.
pub fn read_fine(
    range: &mut RangeDecoder,
    levels: &mut Levels,
    bands: Range<usize>,
    channels: usize,
    fine: &[i32; BANDS],
) {
    for i in bands {
        let bits = fine[i];
        if bits <= 0 || range.tell() + channels as i32 * bits > 8 * range.len() as i32 {
            continue;
        }
        for levels in &mut levels[..channels] {
            let n = range.plain_bits(bits as u32) as f32;
            levels[i] += (n + 0.5) * (1 << (14 - bits)) as f32 * (1. / 16384.) - 0.5;
        }
    }
}

/// Uses up the bits that are left for one more bit per level.
pub fn read_rest(
    range: &mut RangeDecoder,
    levels: &mut Levels,
    bands: Range<usize>,
    channels: usize,
    allocation: &Allocation,
) {
    let mut left = 8 * range.len() as i32 - range.tell();
    for second in [false, true] {
        for i in bands.clone() {
            if left < channels as i32 {
                break;
            }
            let bits = allocation.fine[i];
            if bits >= MOST_FINE_BITS || allocation.fine_later[i] != second {
                continue;
            }
            for levels in &mut levels[..channels] {
                let n = range.plain_bits(1) as f32;
                levels[i] += (n - 0.5) * (1 << (14 - bits - 1)) as f32 * (1. / 16384.);
                left -= 1;
            }
        }
    }
}

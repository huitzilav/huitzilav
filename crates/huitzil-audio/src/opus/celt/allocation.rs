// SPDX-License-Identifier: MPL-2.0 AND BSD-3-Clause
//
// Translated to Rust and modified from libopus 1.6.1 (celt/rate.c, celt/rate.h, celt/celt.c, celt/celt_decoder.c).
// Copyright (c) 2007-2010 CSIRO
// Copyright (c) 2007-2010 Xiph.Org Foundation
// Copyright (c) 2008 Gregory Maxwell
// Licensed under the BSD licence in LICENSES/BSD-3-Clause-Opus.txt.

//! How many bits each band gets. Encoder and decoder work it out alike, so most of it isn't in the data.
//! Bits are counted in eighths here.
use super::tables::{ALLOCATION, BANDS, CAPS, EDGES, LOG_WIDTH, PULSE_BITS, PULSE_ROWS};
use crate::opus::range::RangeDecoder;
use std::ops::Range;

/// One bit.
pub const BIT: i32 = 8;
pub const MOST_FINE_BITS: i32 = 8;

/// Eighths of bits for a number with 0, 1, … other values, rounded up.
const NUMBER_BITS: [i32; 24] = [
    0, 8, 13, 16, 19, 21, 23, 24, 26, 27, 28, 29, 30, 31, 32, 32, 33, 34, 34, 35, 36, 36, 37, 37,
];

pub struct Allocation {
    /// For the shape of each band.
    pub shape: [i32; BANDS],
    /// Whole bits for the level of each band and channel.
    pub fine: [i32; BANDS],
    /// Whether a level gets one of the bits left over at the end only after the others.
    pub fine_later: [bool; BANDS],
    /// Bands from here on have no shape in the data.
    pub coded_end: usize,
    /// Bands from here on have the same shape in both channels.
    pub intensity: usize,
    /// Whether left and right are coded instead of middle and side.
    pub dual: bool,
    /// Left over, to be spent while the shapes are read.
    pub balance: i32,
}

/// What the allocation depends on.
pub struct Frame {
    pub bands: Range<usize>,
    pub channels: usize,
    /// Logarithm of the frame size in shortest blocks.
    pub log: usize,
}

fn width(band: usize) -> i32 {
    (EDGES[band + 1] - EDGES[band]) as i32
}

impl Frame {
    pub fn caps(&self) -> [i32; BANDS] {
        let row = &CAPS[2 * self.log + self.channels - 1];
        std::array::from_fn(|i| {
            ((i32::from(row[i]) + 64) * self.channels as i32 * (width(i) << self.log)) >> 2
        })
    }

    /// Bits for a band at one of the qualities of the table.
    fn wanted(&self, quality: usize, band: usize) -> i32 {
        (self.channels as i32 * width(band) * i32::from(ALLOCATION[quality][band])) << self.log >> 2
    }

    /// Shares out `total`. `extra` is what the encoder has given to single bands on top, `trim` tilts the curve.
    pub fn allocate(
        &self,
        range: &mut RangeDecoder,
        extra: &[i32; BANDS],
        caps: &[i32; BANDS],
        trim: i32,
        total: i32,
    ) -> Allocation {
        let channels = self.channels as i32;
        let floor = channels * BIT;
        let mut total = total.max(0);
        let for_skip = if total >= BIT { BIT } else { 0 };
        total -= for_skip;
        let (mut for_intensity, mut for_dual) = (0, 0);
        if channels == 2 {
            for_intensity = NUMBER_BITS[self.bands.len()];
            if for_intensity > total {
                for_intensity = 0;
            } else {
                total -= for_intensity;
                for_dual = if total >= BIT { BIT } else { 0 };
                total -= for_dual;
            }
        }
        // Below this a band gets no shape.
        let mut least = [0; BANDS];
        let mut tilt = [0; BANDS];
        for i in self.bands.clone() {
            least[i] = floor.max((3 * width(i)) << self.log << 3 >> 4);
            let after = (self.bands.end - i - 1) as i32;
            tilt[i] =
                (channels * width(i) * (trim - 5 - self.log as i32) * after * (BIT << self.log))
                    >> 6;
            if width(i) << self.log == 1 {
                tilt[i] -= floor;
            }
        }
        let tilted = |bits: i32, i: usize| {
            if bits > 0 {
                (bits + tilt[i]).max(0)
            } else {
                bits
            }
        };

        // The best quality of the table that fits, and the one above it.
        let (mut low, mut high) = (1, ALLOCATION.len() - 1);
        while low <= high {
            let middle = (low + high) / 2;
            let sum = self.sum(&least, caps, |i| {
                tilted(self.wanted(middle, i), i) + extra[i]
            });
            if sum > total {
                high = middle - 1;
            } else {
                low = middle + 1;
            }
        }
        let (low, high) = (low - 1, low);
        let mut never_skip = self.bands.start;
        let mut base = [0; BANDS];
        let mut more = [0; BANDS];
        for i in self.bands.clone() {
            base[i] = tilted(self.wanted(low, i), i);
            let above = if high < ALLOCATION.len() {
                self.wanted(high, i)
            } else {
                caps[i]
            };
            let above = tilted(above, i) + extra[i];
            if low > 0 {
                base[i] += extra[i];
            }
            if extra[i] > 0 {
                never_skip = i;
            }
            more[i] = (above - base[i]).max(0);
        }

        // Between those two in steps of 1/64.
        let (mut low, mut high) = (0, 64);
        for _ in 0..6 {
            let middle = (low + high) / 2;
            if self.sum(&least, caps, |i| base[i] + ((middle * more[i]) >> 6)) > total {
                high = middle;
            } else {
                low = middle;
            }
        }
        let mut shape = [0; BANDS];
        let mut sum = 0;
        let mut enough = false;
        for i in self.bands.clone().rev() {
            let bits = base[i] + ((low * more[i]) >> 6);
            enough |= bits >= least[i];
            let bits = if enough {
                bits
            } else if bits >= floor {
                floor
            } else {
                0
            };
            shape[i] = bits.min(caps[i]);
            sum += shape[i];
        }

        let mut a = Allocation {
            shape,
            fine: [0; BANDS],
            fine_later: [false; BANDS],
            coded_end: self.bands.end,
            intensity: 0,
            dual: false,
            balance: 0,
        };
        // Bands at the end can be left out. That is in the data only where there were bits for them.
        let start = self.bands.start;
        loop {
            let last = a.coded_end - 1;
            if last <= never_skip {
                total += for_skip;
                break;
            }
            let left = total - sum;
            let coded = (EDGES[a.coded_end] - EDGES[start]) as i32;
            let each = left / coded;
            let rest = (left - coded * each - (EDGES[last] - EDGES[start]) as i32).max(0);
            let mut bits = a.shape[last] + each * width(last) + rest;
            if bits >= least[last].max(floor + BIT) {
                if range.bit(1) {
                    break;
                }
                sum += BIT;
                bits -= BIT;
            }
            sum -= a.shape[last] + for_intensity;
            if for_intensity > 0 {
                for_intensity = NUMBER_BITS[last - start];
            }
            sum += for_intensity;
            a.shape[last] = if bits >= floor { floor } else { 0 };
            sum += a.shape[last];
            a.coded_end = last;
        }

        if for_intensity > 0 {
            a.intensity = start + range.number((a.coded_end + 1 - start) as u32) as usize;
        }
        if a.intensity <= start {
            total += for_dual;
        } else if for_dual > 0 {
            a.dual = range.bit(1);
        }
        self.share_rest(&mut a, total - sum);
        self.split_off_fine(&mut a, caps);
        a
    }

    fn sum(&self, least: &[i32; BANDS], caps: &[i32; BANDS], wanted: impl Fn(usize) -> i32) -> i32 {
        let floor = self.channels as i32 * BIT;
        let mut enough = false;
        let mut sum = 0;
        for i in self.bands.clone().rev() {
            let bits = wanted(i);
            enough |= bits >= least[i];
            if enough {
                sum += bits.min(caps[i]);
            } else if bits >= floor {
                sum += floor;
            }
        }
        sum
    }

    fn share_rest(&self, a: &mut Allocation, left: i32) {
        let coded = self.bands.start..a.coded_end;
        let all = (EDGES[coded.end] - EDGES[coded.start]) as i32;
        let each = left / all;
        let mut left = left - all * each;
        for i in coded {
            let one = left.min(width(i));
            a.shape[i] += each * width(i) + one;
            left -= one;
        }
    }

    /// Takes the bits for the levels out of those for the shapes.
    fn split_off_fine(&self, a: &mut Allocation, caps: &[i32; BANDS]) {
        let channels = self.channels as i32;
        let stereo = u32::from(channels == 2);
        let mut balance = 0;
        for i in self.bands.start..a.coded_end {
            let n = width(i) << self.log;
            let bits = a.shape[i] + balance;
            let mut excess;
            if n > 1 {
                excess = (bits - caps[i]).max(0);
                let bits = bits - excess;
                // The angle between the channels is one more number to code.
                let angle = channels == 2 && n > 2 && !a.dual && i < a.intensity;
                let numbers = channels * n + i32::from(angle);
                let log_width = numbers * (LOG_WIDTH[i] + BIT * self.log as i32);
                let mut offset = (log_width >> 1) - numbers * 21;
                if n == 2 {
                    offset += (numbers * BIT) >> 2;
                }
                if bits + offset < numbers * 2 * BIT {
                    offset += log_width >> 2;
                } else if bits + offset < numbers * 3 * BIT {
                    offset += log_width >> 3;
                }
                let mut fine = (bits + offset + numbers * (BIT / 2)).max(0) / numbers / BIT;
                if channels * fine > bits / BIT {
                    fine = bits >> stereo >> 3;
                }
                fine = fine.min(MOST_FINE_BITS);
                a.fine[i] = fine;
                // If this was rounded down, the level is first in line for the bits left over at the end.
                a.fine_later[i] = fine * numbers * BIT >= bits + offset;
                a.shape[i] = bits - channels * fine * BIT;
            } else {
                // All that such a shape needs is a sign.
                excess = (bits - channels * BIT).max(0);
                a.shape[i] = bits - excess;
                a.fine[i] = 0;
                a.fine_later[i] = true;
            }
            if excess > 0 {
                let fine = (excess >> (stereo + 3)).min(MOST_FINE_BITS - a.fine[i]);
                a.fine[i] += fine;
                let used = fine * channels * BIT;
                a.fine_later[i] = used >= excess - balance;
                excess -= used;
            }
            balance = excess;
        }
        a.balance = balance;
        for i in a.coded_end..self.bands.end {
            a.fine[i] = a.shape[i] >> stereo >> 3;
            a.shape[i] = 0;
            a.fine_later[i] = a.fine[i] < 1;
        }
    }
}

/// The bits for each number of pulses in a band of one block size.
#[derive(Clone, Copy)]
pub struct PulseBits(&'static [u8]);
impl PulseBits {
    /// `log` is −1 for half of the shortest block.
    #[inline]
    pub fn new(band: usize, log: i32) -> Self {
        let row = &PULSE_BITS[PULSE_ROWS[(log + 1) as usize][band].into()..];
        Self(&row[..=usize::from(row[0])])
    }

    /// More than this can't be used without cutting the band in two.
    #[inline]
    pub fn most(self) -> i32 {
        self.0.last().map_or(0, |&b| b.into())
    }

    /// The step of pulses whose bits are closest to `bits`.
    #[inline]
    pub fn closest(self, bits: i32) -> usize {
        let bits = bits - 1;
        let (mut low, mut high) = (0, self.0.len() - 1);
        for _ in 0..6 {
            let middle = (low + high).div_ceil(2);
            if i32::from(self.0[middle]) >= bits {
                high = middle;
            } else {
                low = middle;
            }
        }
        let below = if low == 0 { -1 } else { self.0[low].into() };
        if bits - below <= i32::from(self.0[high]) - bits {
            low
        } else {
            high
        }
    }

    #[inline]
    pub fn bits(self, step: usize) -> i32 {
        if step == 0 {
            0
        } else {
            i32::from(self.0[step]) + 1
        }
    }
}

/// Above eight pulses the steps get wider.
pub fn pulses(step: usize) -> usize {
    if step < 8 {
        step
    } else {
        (8 + (step & 7)) << ((step >> 3) - 1)
    }
}

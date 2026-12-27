// SPDX-License-Identifier: MPL-2.0 AND BSD-3-Clause
//
// Translated to Rust and modified from libopus 1.6.1 (silk/decode_pulses.c, silk/shell_coder.c, silk/code_signs.c).
// Copyright (c) 2006-2011 Skype Limited
// Licensed under the BSD licence in LICENSES/BSD-3-Clause-Opus.txt.

//! The pulses that excite the filters.
use super::{indices::Signal, tables::*};
use crate::opus::range::RangeDecoder;

const BLOCK: usize = 16;
/// Stands for one more bit per sample.
const MORE: usize = 17;

/// Reads the pulses of a frame of `length` samples. The buffer has room for whole blocks of 16.
pub fn read(
    range: &mut RangeDecoder,
    signal: Signal,
    rounding: usize,
    length: usize,
    out: &mut [i16],
) {
    let blocks = &mut out.as_chunks_mut::<BLOCK>().0[..length.div_ceil(BLOCK)];
    let mut counts = [0usize; 20];
    let mut low_bits = [0u32; 20];
    let level = range.symbol(&RATE_LEVEL[usize::from(signal == Signal::Voiced)], 8);
    for (count, bits) in counts.iter_mut().zip(&mut low_bits).take(blocks.len()) {
        *count = range.symbol(&PULSES[level], 8);
        while *count == MORE {
            *bits += 1;
            // After ten bits the table starts one later, so that `MORE` can't come again.
            *count = range.symbol(&PULSES[9][usize::from(*bits == 10)..], 8);
        }
    }
    for (block, &count) in blocks.iter_mut().zip(&counts) {
        if count > 0 {
            spread(range, count, block);
        } else {
            block.fill(0);
        }
    }
    for (block, &bits) in blocks.iter_mut().zip(&low_bits) {
        if bits > 0 {
            for pulse in block {
                for _ in 0..bits {
                    *pulse = *pulse << 1 | range.symbol(&LAST_BIT, 8) as i16;
                }
            }
        }
    }
    let signs = &SIGNS[7 * (2 * signal as usize + rounding)..][..7];
    for ((block, &count), &bits) in blocks.iter_mut().zip(&counts).zip(&low_bits) {
        if count > 0 || bits > 0 {
            let table = [signs[count.min(6)], 0];
            for pulse in block.iter_mut().filter(|p| **p > 0) {
                if range.symbol(&table, 8) == 0 {
                    *pulse = -*pulse;
                }
            }
        }
    }
}

/// How many of `count` pulses are in the first half, and how many in the second.
#[inline]
fn split(range: &mut RangeDecoder, table: &[u8; 152], count: usize) -> [usize; 2] {
    if count == 0 {
        return [0; 2];
    }
    let first = range.symbol(&table[usize::from(SPLIT_ROWS[count])..], 8);
    [first, count - first]
}

/// Spreads the pulses of a block over its samples by splitting it in half again and again.
fn spread(range: &mut RangeDecoder, count: usize, block: &mut [i16; BLOCK]) {
    let halves = split(range, &SPLIT_16, count);
    for (half, count) in block.as_chunks_mut::<8>().0.iter_mut().zip(halves) {
        let quarters = split(range, &SPLIT_8, count);
        for (quarter, count) in half.as_chunks_mut::<4>().0.iter_mut().zip(quarters) {
            let pairs = split(range, &SPLIT_4, count);
            for (pair, count) in quarter.as_chunks_mut::<2>().0.iter_mut().zip(pairs) {
                let [a, b] = split(range, &SPLIT_2, count);
                pair[0] = a as i16;
                pair[1] = b as i16;
            }
        }
    }
}

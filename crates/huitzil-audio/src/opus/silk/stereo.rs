// SPDX-License-Identifier: MPL-2.0 AND BSD-3-Clause
//
// Translated to Rust and modified from libopus 1.6.1 (silk/stereo_decode_pred.c, silk/stereo_MS_to_LR.c).
// Copyright (c) 2006-2011 Skype Limited
// Licensed under the BSD licence in LICENSES/BSD-3-Clause-Opus.txt.

//! Two channels from the middle and what is left of the side.
use super::{math::*, tables::*};
use crate::opus::range::RangeDecoder;

/// How much of the middle is in the side: of its low part, and of all of it, with 13 bits after the point.
pub type Weights = [i32; 2];

pub fn read_weights(range: &mut RangeDecoder) -> Weights {
    let joint = range.symbol(&STEREO_JOINT, 8);
    let [a, b] = [joint / 5, joint % 5].map(|high| {
        let at = 3 * high + range.symbol(&UNIFORM_3, 8);
        let fifth = range.symbol(&UNIFORM_5, 8) as i32;
        let from = i32::from(STEREO_WEIGHTS_Q13[at]);
        let tenth = mul16(i32::from(STEREO_WEIGHTS_Q13[at + 1]) - from, 6554);
        from + tenth * (2 * fifth + 1)
    });
    [a - b, b]
}

/// Whether the side is missing from this frame.
pub fn read_mid_only(range: &mut RangeDecoder) -> bool {
    range.symbol(&MID_ONLY, 8) == 1
}

/// Frames are kept with the two samples before them in front.
#[derive(Clone, Default)]
pub struct Stereo {
    pub weights: Weights,
    pub middle: [i16; 2],
    pub side: [i16; 2],
}

impl Stereo {
    /// Puts the end of the last frame in front of a frame of the middle.
    pub fn join_middle(&mut self, middle: &mut [i16]) {
        join(&mut self.middle, middle);
    }

    /// Turns middle and side into left and right. Their first and last sample are not finished.
    pub fn separate(&mut self, weights: Weights, khz: usize, middle: &mut [i16], side: &mut [i16]) {
        join(&mut self.middle, middle);
        join(&mut self.side, side);
        // The weights change over 8 ms.
        let slow = 8 * khz;
        let part = (1 << 16) / slow as i32;
        let step: [i32; 2] = std::array::from_fn(|i| {
            round_shift(i32::from((weights[i] - self.weights[i]) as i16) * part, 16)
        });
        let mut w = self.weights;
        let (side_slow, side_fast) = side[1..].split_at_mut(slow);
        for (m, s) in middle.windows(3).zip(side_slow) {
            w[0] += step[0];
            w[1] += step[1];
            *s = add_middle(m, *s, w);
        }
        for (m, s) in middle[slow..].windows(3).zip(side_fast) {
            *s = add_middle(m, *s, weights);
        }
        self.weights = weights;
        for (m, s) in middle[1..].iter_mut().zip(&mut side[1..]) {
            (*m, *s) = (m.saturating_add(*s), m.saturating_sub(*s));
        }
    }
}

fn join(end: &mut [i16; 2], frame: &mut [i16]) {
    frame[..2].copy_from_slice(end);
    end.copy_from_slice(&frame[frame.len() - 2..]);
}

#[inline(always)]
fn add_middle(m: &[i16], s: i16, w: Weights) -> i16 {
    let [a, b, c] = [m[0], m[1], m[2]].map(i32::from);
    let low = (a + 2 * b + c) << 9;
    let sum = (i32::from(s) << 8) + mul16(low, w[0] as i16) + mul16(b << 11, w[1] as i16);
    clip16(round_shift(sum, 8))
}

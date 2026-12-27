// SPDX-License-Identifier: MPL-2.0 AND BSD-3-Clause
//
// Translated to Rust and modified from libopus 1.6.1 (silk/CNG.c).
// Copyright (c) 2006-2011 Skype Limited
// Licensed under the BSD licence in LICENSES/BSD-3-Clause-Opus.txt.

//! Comfort noise: goes on in the background while frames are missing, so that a pause doesn't sound dead.
use super::{
    channel::{LONGEST, Shape},
    filter::{self, Memory},
    math::*,
    spectrum,
};

#[derive(Clone)]
pub struct Comfort {
    khz: usize,
    excitation_q14: [i32; LONGEST],
    lines_q15: [i16; 16],
    memory_q14: Memory,
    gain_q16: i32,
    seed: i32,
}
impl Default for Comfort {
    fn default() -> Self {
        Self {
            khz: 0,
            excitation_q14: [0; LONGEST],
            lines_q15: [0; 16],
            memory_q14: [0; 16],
            gain_q16: 0,
            seed: 0,
        }
    }
}

impl Comfort {
    pub fn set_rate(&mut self, shape: Shape) {
        if self.khz != shape.khz {
            self.khz = shape.khz;
            // Evenly spaced lines are a flat spectrum.
            let step = i16::MAX / (shape.order() as i16 + 1);
            for (i, line) in (1..).zip(&mut self.lines_q15[..shape.order()]) {
                *line = i * step;
            }
            self.gain_q16 = 0;
            self.seed = 3_176_576;
        }
    }

    /// Follows the background while nobody speaks.
    pub fn learn(
        &mut self,
        shape: Shape,
        lines_q15: &[i16; 16],
        gains_q16: &[i32; 4],
        excitation_q14: &[i32; LONGEST],
    ) {
        for (mine, &line) in self.lines_q15.iter_mut().zip(lines_q15).take(shape.order()) {
            *mine += mul16(i32::from(line) - i32::from(*mine), 16348) as i16;
        }
        let gains = &gains_q16[..shape.parts];
        let mut loudest = 0;
        for (k, &gain) in gains.iter().enumerate() {
            if gain > gains[loudest] {
                loudest = k;
            }
        }
        let part = shape.part();
        self.excitation_q14
            .copy_within(..(shape.parts - 1) * part, part);
        self.excitation_q14[..part].copy_from_slice(&excitation_q14[loudest * part..][..part]);
        for &gain in gains {
            self.gain_q16 += mul16(gain - self.gain_q16, 4634);
            // More than 3 dB too loud: follow at once.
            if mul32(self.gain_q16, 46396) > gain {
                self.gain_q16 = gain;
            }
        }
    }

    /// After a frame that arrived. With 10 coefficients libopus leaves the newest six samples.
    pub fn rest(&mut self, shape: Shape) {
        self.memory_q14[..shape.order()].fill(0);
    }

    /// Adds noise to a made up frame that already has noise of its own.
    pub fn add(&mut self, shape: Shape, own_gain_q16: i32, frame: &mut [i16]) {
        let gain_q10 = self.missing_gain(own_gain_q16) >> 6;
        let mut mask = 255;
        while mask > frame.len() {
            mask >>= 1;
        }
        let mut excitation = [0; LONGEST];
        let excitation = &mut excitation[..frame.len()];
        for e in excitation.iter_mut() {
            self.seed = next_random(self.seed);
            *e = self.excitation_q14[(self.seed >> 24) as usize & mask];
        }
        let mut noise = [0; LONGEST];
        let noise = &mut noise[..frame.len()];
        if shape.order() == 10 {
            self.synthesize::<10>(excitation, gain_q10, noise);
        } else {
            self.synthesize::<16>(excitation, gain_q10, noise);
        }
        for (x, &n) in frame.iter_mut().zip(&*noise) {
            *x = x.saturating_add(n);
        }
    }

    fn synthesize<const N: usize>(&mut self, excitation: &[i32], gain_q10: i32, out: &mut [i16]) {
        let lines = self.lines_q15.first_chunk::<N>().expect("16 lines");
        let filter = spectrum::to_filter(lines);
        filter::synthesize(&filter, &mut self.memory_q14, excitation, gain_q10, out);
    }

    /// What is missing from noise of the gain `own` to the background, as energies add up.
    fn missing_gain(&self, own: i32) -> i32 {
        let missing = |square: fn(i32) -> i32| square(self.gain_q16).wrapping_sub(square(own) << 5);
        if own >= 1 << 21 || self.gain_q16 > 1 << 23 {
            root(missing(|g| (g >> 16) * (g >> 16))) << 16
        } else {
            root(missing(|g| mul32(g, g))) << 8
        }
    }
}

// SPDX-License-Identifier: MPL-2.0 AND BSD-3-Clause
//
// Translated to Rust and modified from libopus 1.6.1 (silk/init_decoder.c, silk/decoder_set_fs.c,
// silk/decode_frame.c, silk/decode_parameters.c, silk/gain_quant.c, silk/decode_pitch.c, silk/structs.h, silk/define.h).
// Copyright (c) 2006-2011 Skype Limited
// Licensed under the BSD licence in LICENSES/BSD-3-Clause-Opus.txt.

//! One channel: its state, and how a frame goes through the stages.
use super::{
    books::{Book, NARROW, WIDE},
    comfort::Comfort,
    conceal::Concealment,
    filter::Memory,
    indices::{self, Before, Coding, Indices, Pitch, Signal},
    math::*,
    pulses, spectrum,
    tables::*,
};
use crate::opus::range::RangeDecoder;

/// The most samples in a frame: 20 ms at 16 kHz.
pub const LONGEST: usize = 320;

/// Sample rate and length of the frames.
#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub struct Shape {
    pub khz: usize,
    /// Parts of 5 ms, 2 or 4.
    pub parts: usize,
}
impl Shape {
    pub fn part(self) -> usize {
        5 * self.khz
    }
    pub fn frame(self) -> usize {
        self.parts * self.part()
    }
    /// How much of the output the long-term filter can reach.
    pub fn history(self) -> usize {
        20 * self.khz
    }
    /// Coefficients of the short-term filter.
    pub fn order(self) -> usize {
        if self.khz == 16 { 16 } else { 10 }
    }
    pub fn shortest_lag(self) -> usize {
        2 * self.khz
    }
    pub fn longest_lag(self) -> usize {
        18 * self.khz
    }
}

/// What the filters need for one frame.
pub struct Parameters {
    pub signal: Signal,
    pub rounding: usize,
    pub seed: i32,
    pub gains_q16: [i32; 4],
    /// For the first and the second half of the frame.
    pub filters_q12: [[i16; 16]; 2],
    pub interpolated: bool,
    /// One per part, 0 if the frame isn't voiced.
    pub lags: [usize; 4],
    pub taps_q14: [[i16; 5]; 4],
    pub scale_q14: i16,
}

/// What the header of the packet says about its frames.
#[derive(Clone, Default)]
pub struct Flags {
    pub active: [bool; 3],
    pub redundant: [bool; 3],
}

#[derive(Clone)]
pub struct Channel {
    pub shape: Shape,
    pub flags: Flags,
    before: Before,
    /// Index of the last gain, up to 63.
    pub last_gain: i32,
    pub last_lag: usize,
    pub last_signal: Signal,
    /// No frame has been decoded since the start or a change of rate.
    pub fresh: bool,
    pub gain_q16: i32,
    lines_q15: [i16; 16],
    pub excitation_q14: [i32; LONGEST],
    pub memory_q14: Memory,
    /// The last 20 ms before comfort noise. The rest is room for the frame being decoded.
    pub output: [i16; LONGEST + LONGEST / 2],
    /// Lost frames in a row.
    pub losses: usize,
    pub concealment: Concealment,
    comfort: Comfort,
}

impl Channel {
    pub fn new() -> Self {
        Self {
            shape: Shape::default(),
            flags: Flags::default(),
            before: Before::default(),
            last_gain: 0,
            last_lag: 0,
            last_signal: Signal::Quiet,
            fresh: true,
            gain_q16: 1 << 16,
            lines_q15: [0; 16],
            excitation_q14: [0; LONGEST],
            memory_q14: [0; 16],
            output: [0; LONGEST + LONGEST / 2],
            losses: 0,
            concealment: Concealment::default(),
            comfort: Comfort::default(),
        }
    }

    /// Prepares for frames of another shape. Returns whether the sample rate has changed.
    pub fn set_shape(&mut self, shape: Shape) -> bool {
        let changed = shape.khz != self.shape.khz;
        self.shape = shape;
        if changed {
            self.forget();
        }
        changed
    }

    /// Forgets the output so far, but not how loud it was.
    pub fn forget(&mut self) {
        self.fresh = true;
        self.last_lag = 100;
        self.last_gain = 10;
        self.last_signal = Signal::Quiet;
        self.output.fill(0);
        self.memory_q14.fill(0);
    }

    /// Reads the redundant copy of a frame and drops it.
    pub fn skip(&mut self, range: &mut RangeDecoder, coding: Coding) {
        let indices = indices::read(range, self.shape, true, coding, &mut self.before);
        let mut pulses = [0; LONGEST];
        pulses::read(
            range,
            indices.signal,
            indices.rounding,
            self.shape.frame(),
            &mut pulses,
        );
    }

    /// Reads a frame. `out` is one frame long.
    pub fn decode(
        &mut self,
        range: &mut RangeDecoder,
        active: bool,
        coding: Coding,
        out: &mut [i16],
    ) {
        let indices = indices::read(range, self.shape, active, coding, &mut self.before);
        let mut pulses = [0; LONGEST];
        pulses::read(
            range,
            indices.signal,
            indices.rounding,
            self.shape.frame(),
            &mut pulses,
        );
        let mut parameters = self.parameters(&indices, coding);
        self.synthesize(&mut parameters, &pulses, out);
        self.remember(out);
        self.concealment.learn(self.shape, &parameters);
        self.losses = 0;
        self.last_signal = parameters.signal;
        self.fresh = false;
        self.last_lag = parameters.lags[self.shape.parts - 1];
        let quiet = parameters.signal == Signal::Quiet;
        self.comfort.set_rate(self.shape);
        if quiet {
            self.comfort.learn(
                self.shape,
                &self.lines_q15,
                &parameters.gains_q16,
                &self.excitation_q14,
            );
        }
        self.comfort.rest(self.shape);
        self.concealment.fade_in(out);
    }

    /// Makes up a frame in place of a lost one.
    pub fn conceal(&mut self, out: &mut [i16]) {
        self.last_lag = self.extrapolate(out);
        self.losses += 1;
        self.remember(out);
        self.comfort.set_rate(self.shape);
        self.comfort
            .add(self.shape, self.concealment.noise_gain(), out);
        self.concealment.measure(out);
    }

    fn remember(&mut self, frame: &[i16]) {
        let history = self.shape.history();
        self.output.copy_within(frame.len()..history, 0);
        self.output[history - frame.len()..history].copy_from_slice(frame);
    }

    fn parameters(&mut self, indices: &Indices, coding: Coding) -> Parameters {
        let gains_q16 = self.gains(&indices.gains, coding);
        let mut interpolation = indices.interpolation;
        if self.fresh {
            interpolation = 4;
        }
        let mut filters_q12 = [[0; 16]; 2];
        if self.shape.order() == 10 {
            self.filters(&NARROW, indices, interpolation, &mut filters_q12);
        } else {
            self.filters(&WIDE, indices, interpolation, &mut filters_q12);
        }
        if self.losses > 0 {
            for filter in &mut filters_q12 {
                spectrum::damp(&mut filter[..self.shape.order()], 63570);
            }
        }
        let mut p = Parameters {
            signal: indices.signal,
            rounding: indices.rounding,
            seed: indices.seed,
            gains_q16,
            filters_q12,
            interpolated: interpolation < 4,
            lags: [0; 4],
            taps_q14: [[0; 5]; 4],
            scale_q14: 0,
        };
        if let Some(pitch) = &indices.pitch {
            p.lags = lags(self.shape, pitch);
            for (taps, &index) in p.taps_q14.iter_mut().zip(&pitch.taps[..self.shape.parts]) {
                *taps = TAPS_Q7[pitch.book][index].map(|t| i16::from(t) << 7);
            }
            p.scale_q14 = LTP_SCALES_Q14[pitch.scale];
        }
        p
    }

    fn gains(&mut self, indices: &[i32; 4], coding: Coding) -> [i32; 4] {
        /// The levels are spread evenly over these decibels, here 128 to an octave.
        const LOWEST_Q7: i32 = 2 * 128 / 6 + 16 * 128;
        const STEP_Q16: i32 = 65536 * ((88 - 2) * 128 / 6) / 63;
        let mut gains = [0; 4];
        for (k, (gain, &index)) in gains
            .iter_mut()
            .zip(indices)
            .take(self.shape.parts)
            .enumerate()
        {
            let last = self.last_gain;
            let level = if k == 0 && coding != Coding::Conditional {
                index.max(last - 16)
            } else {
                // Large steps up count twice, so that every level can be reached.
                let step = index - 4;
                let double = 8 + last;
                last + if step > double {
                    2 * step - double
                } else {
                    step
                }
            };
            self.last_gain = level.clamp(0, 63);
            *gain = power(mul16(STEP_Q16, self.last_gain as i16) + LOWEST_Q7);
        }
        gains
    }

    fn filters<const N: usize>(
        &mut self,
        book: &Book<N>,
        indices: &Indices,
        interpolation: i32,
        filters: &mut [[i16; 16]; 2],
    ) {
        let lines = spectrum::lines(book, indices.coarse_spectrum, &indices.fine_spectrum);
        let filter = spectrum::to_filter(&lines);
        filters[1][..N].copy_from_slice(&filter);
        let first = if interpolation < 4 {
            spectrum::to_filter(&spectrum::between(&self.lines_q15, &lines, interpolation))
        } else {
            filter
        };
        filters[0][..N].copy_from_slice(&first);
        self.lines_q15[..N].copy_from_slice(&lines);
    }
}

fn lags(shape: Shape, pitch: &Pitch) -> [usize; 4] {
    let mut lags = [0; 4];
    for (k, lag) in lags.iter_mut().enumerate().take(shape.parts) {
        let change = match (shape.khz, shape.parts) {
            (8, 4) => LAGS_NARROW_20[k][pitch.contour],
            (8, _) => LAGS_NARROW_10[k][pitch.contour],
            (_, 4) => LAGS_20[k][pitch.contour],
            _ => LAGS_10[k][pitch.contour],
        };
        let shortest = shape.shortest_lag() as i32;
        *lag = (shortest + i32::from(pitch.lag) + i32::from(change))
            .clamp(shortest, shape.longest_lag() as i32) as usize;
    }
    lags
}

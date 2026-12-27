// SPDX-License-Identifier: MPL-2.0 AND BSD-3-Clause
//
// Translated to Rust and modified from libopus 1.6.1 (celt/celt_decoder.c).
// Copyright (c) 2007-2008 CSIRO
// Copyright (c) 2007-2010 Xiph.Org Foundation
// Copyright (c) 2008 Gregory Maxwell
// Licensed under the BSD licence in LICENSES/BSD-3-Clause-Opus.txt.

//! Sound for frames that were lost: first the last pitch goes on, later it becomes noise.
use super::Celt;
use super::memory::{Memory, PAST};
use super::prediction::{LONGEST, ORDER, find_period, prediction, residual, resynthesise};
use super::shape::{next_random, normalise};
use super::synthesis::Layout;
use super::tables::{EDGES, OVERLAP, SHORT, WINDOW};
use std::ops::Range;

/// How much of the memory is looked at.
const LOOK_BACK: usize = 1024;
/// After 100 ms there is only noise.
const PITCH_LASTS: u32 = 40;

/// What is kept between lost frames.
pub struct Loss {
    /// Since the last good frame, in shortest blocks.
    pub duration: u32,
    /// Whether the last frame was made up from the pitch.
    repeats: bool,
    /// Not before two good frames in a row.
    no_pitch: bool,
    /// The memory ends with an overlap that wasn't transformed.
    pub plain_overlap: bool,
    period: usize,
    prediction: [[f32; ORDER]; 2],
}
impl Loss {
    pub fn new() -> Self {
        Self {
            duration: 0,
            repeats: false,
            no_pitch: true,
            plain_overlap: false,
            period: 0,
            prediction: [[0.; ORDER]; 2],
        }
    }

    /// A frame has arrived.
    pub fn found(&mut self) {
        if self.duration == 0 {
            self.no_pitch = false;
        }
    }

    /// It has been decoded.
    pub fn over(&mut self) {
        self.duration = 0;
        self.repeats = false;
        self.plain_overlap = false;
    }
}

impl Celt {
    /// Makes up a frame at the end of the memory.
    pub(super) fn conceal(&mut self, bands: Range<usize>, log: usize) {
        let loss = &self.loss;
        self.loss.repeats = if loss.duration >= PITCH_LASTS || bands.start != 0 || loss.no_pitch {
            self.go_on_with_noise(bands, log);
            false
        } else {
            self.go_on_with_pitch(SHORT << log);
            true
        };
        self.loss.duration = (self.loss.duration + (1 << log)).min(10000);
    }

    fn go_on_with_noise(&mut self, bands: Range<usize>, log: usize) {
        let size = SHORT << log;
        for memory in &mut self.memory {
            memory.advance(size);
        }
        if self.loss.plain_overlap {
            self.pitches.prepare_overlap(&mut self.memory, size);
        }
        let fall = if self.loss.duration == 0 { 1.5 } else { 0.5 };
        let channels = self.memory.len();
        for c in 0..channels {
            for i in bands.clone() {
                let level = &mut self.history.now[c][i];
                *level = self.history.background[c][i].max(*level - fall);
                let x = &mut self.shapes[c * size..][EDGES[i] << log..EDGES[i + 1] << log];
                for x in x.iter_mut() {
                    *x = (next_random(&mut self.seed) as i32 >> 20) as f32;
                }
                normalise(x, 1.);
            }
        }
        let layout = Layout {
            bands,
            coded_channels: channels,
            log,
            transient: false,
        };
        self.spectrum.synthesise(
            &mut self.memory,
            &self.shapes[..channels * size],
            &self.history.now,
            &layout,
            false,
        );
        self.pitches
            .filter(&mut self.memory, size, self.pitches.now);
        self.loss.plain_overlap = false;
        self.loss.no_pitch = true;
    }

    fn go_on_with_pitch(&mut self, size: usize) {
        let again = self.loss.repeats;
        if !again {
            self.loss.period = find_period(&self.memory);
        }
        for (memory, p) in self.memory.iter_mut().zip(&mut self.loss.prediction) {
            if !again {
                let mut x = [0.; LOOK_BACK];
                x.copy_from_slice(&memory.0[PAST - LOOK_BACK..PAST]);
                *p = prediction(&x, &WINDOW[..]);
            }
            let fade = if again { 0.8 } else { 1. };
            repeat(memory, size, self.loss.period, p, fade);
        }
        self.loss.plain_overlap = true;
    }
}

/// Repeats the last period of what the prediction leaves over, and runs that through the prediction again.
fn repeat(memory: &mut Memory, size: usize, period: usize, p: &[f32; ORDER], fade: f32) {
    let x = &mut memory.0;
    let mut rest = [0.; LOOK_BACK];
    let two_periods = (2 * period).min(LOOK_BACK);
    let rest = &mut rest[..two_periods];
    residual(&x[PAST - two_periods - ORDER..PAST], p, rest);
    let decay = decay(rest);
    let mut before = [0.; LONGEST];
    let before = &mut before[..period];
    before.copy_from_slice(&x[PAST - period..PAST]);

    x.copy_within(size..PAST, 0);
    let start = PAST - size;
    let new = &mut x[start..][..size + OVERLAP];
    let last = &rest[two_periods - period..];
    let mut gain = fade * decay;
    let mut expected = 0.;
    for (i, new) in new.chunks_mut(period).enumerate() {
        if i > 0 {
            gain *= decay;
        }
        for ((new, last), before) in new.iter_mut().zip(last).zip(before.iter()) {
            *new = gain * last;
            expected += before * before;
        }
    }
    resynthesise(&mut x[start - ORDER..][..ORDER + size + OVERLAP], p);
    limit(&mut x[start..][..size + OVERLAP], expected);
}

/// Whether the sound is getting quieter from one half to the other, so that this can go on.
fn decay(x: &[f32]) -> f32 {
    let half = x.len() / 2;
    let (mut old, mut new) = (1., 1.);
    for (a, b) in x[..half].iter().zip(&x[half..]) {
        old += a * a;
        new += b * b;
    }
    (new.min(old) / old).sqrt()
}

/// The prediction can make it louder than it was.
fn limit(x: &mut [f32], expected: f32) {
    let energy = x.iter().fold(0., |sum, x| sum + x * x);
    if expected > 0.2 * energy {
        if expected < energy {
            let ratio = ((expected + 1.) / (energy + 1.)).sqrt();
            let (start, rest) = x.split_at_mut(OVERLAP);
            for (x, w) in start.iter_mut().zip(WINDOW.iter()) {
                *x *= 1. - w * (1. - ratio);
            }
            rest.iter_mut().for_each(|x| *x *= ratio);
        }
    } else {
        // Much louder, or not a number any more.
        x.fill(0.);
    }
}

// SPDX-License-Identifier: MPL-2.0 AND BSD-3-Clause
//
// Translated to Rust and modified from libopus 1.6.1 (celt/celt.c, celt/celt.h, celt/celt_decoder.c).
// Copyright (c) 2007-2008 CSIRO
// Copyright (c) 2007-2010 Xiph.Org Foundation
// Copyright (c) 2008 Gregory Maxwell
// Licensed under the BSD licence in LICENSES/BSD-3-Clause-Opus.txt.

//! The last samples of each channel, and the two filters at the end: one that brings out the pitch, which looks back into
//! those samples, and one that undoes the encoder's emphasis of high frequencies.
use super::tables::{OVERLAP, SHORT, WINDOW};

/// How many samples are kept. The current frame is at the end of them.
pub const PAST: usize = 2048;
/// The pitch filter reads two samples to both sides.
const SHORTEST_PERIOD: usize = 15;

/// The samples of a channel, followed by half of the next overlap.
pub struct Memory(pub [f32; PAST + OVERLAP]);
impl Memory {
    pub fn new() -> Self {
        Self([0.; PAST + OVERLAP])
    }

    /// Makes room for a frame.
    pub fn advance(&mut self, size: usize) {
        self.0.copy_within(size.., 0);
    }
}

/// Settings of the pitch filter: each sample gets some of those one period before it.
#[derive(Clone, Copy)]
pub struct Pitch {
    pub period: usize,
    pub gain: f32,
    /// How much the filter takes from neighbours.
    pub taps: usize,
}
impl Pitch {
    pub const NONE: Self = Self {
        period: 0,
        gain: 0.,
        taps: 0,
    };

    /// The period that is used, and factors for the sample one period ago, those beside it and the next ones.
    fn filter(self) -> (usize, [f32; 3]) {
        const TAPS: [[f32; 3]; 3] = [
            [0.306_640_63, 0.217_041_02, 0.129_638_67],
            [0.463_867_2, 0.268_066_4, 0.],
            [0.799_804_7, 0.100_097_656, 0.],
        ];
        (
            self.period.max(SHORTEST_PERIOD),
            TAPS[self.taps].map(|t| self.gain * t),
        )
    }
}

/// The filters of the frame before the last change, of the last frame, and of this one.
pub struct Pitches {
    pub old: Pitch,
    pub now: Pitch,
}
impl Pitches {
    /// Filters a new frame. Its first 120 samples still have the last filter.
    pub fn filter(&mut self, memory: &mut [Memory], size: usize, next: Pitch) {
        for memory in memory {
            let start = PAST - size;
            add_pitch(&mut memory.0, start, SHORT, self.old, self.now);
            if size > SHORT {
                add_pitch(&mut memory.0, start + SHORT, size - SHORT, self.now, next);
            }
        }
        self.old = if size > SHORT { next } else { self.now };
        self.now = next;
    }

    /// Takes the filter off the overlap with the next frame, which will be filtered again, and mirrors it like the
    /// transform does. For the first frame after one that was made up from the last pitch. The memory has already
    /// advanced by the next frame's `size`.
    pub fn prepare_overlap(&self, memory: &mut [Memory], size: usize) {
        let window: &[f32; OVERLAP] = &WINDOW;
        for memory in memory {
            let start = PAST - size;
            let x = without_pitch(&memory.0, start, self.now);
            let half = OVERLAP / 2;
            for (i, to) in memory.0[start..][..half].iter_mut().enumerate() {
                *to = window[i] * x[OVERLAP - 1 - i] + window[OVERLAP - 1 - i] * x[i];
            }
        }
    }
}

/// 120 samples from `start` without what the filter has added to them.
fn without_pitch(x: &[f32], start: usize, pitch: Pitch) -> [f32; OVERLAP] {
    let mut out = [0.; OVERLAP];
    out.copy_from_slice(&x[start..][..OVERLAP]);
    if pitch.gain != 0. {
        let (period, factors) = pitch.filter();
        let factors = factors.map(|f| -f);
        filter_group(&mut out, &x[start - period - 2..], factors);
    }
    out
}

/// Filters `len` samples from `start` in place, going from one filter to another over the first 120.
fn add_pitch(x: &mut [f32], start: usize, len: usize, from: Pitch, to: Pitch) {
    if from.gain == 0. && to.gain == 0. {
        return;
    }
    let (period, new) = to.filter();
    let mut done = 0;
    if (from.filter().0, from.gain, from.taps) != (period, to.gain, to.taps) {
        done = OVERLAP;
        cross_fade(x, start, from, to);
    }
    if to.gain == 0. {
        return;
    }
    // Groups no longer than a period only look at results that are finished.
    let longest = period - 2;
    while done < len {
        let n = longest.min(len - done);
        let (past, now) = x.split_at_mut(start + done);
        let past = &past[past.len() - period - 2..];
        filter_group(&mut now[..n], past, new);
        done += n;
    }
}

#[inline(always)]
fn filter_group(now: &mut [f32], past: &[f32], [near, beside, next]: [f32; 3]) {
    let n = now.len();
    let [a, b, c, d, e]: [&[f32]; 5] = std::array::from_fn(|i| &past[i..][..n]);
    for i in 0..n {
        now[i] = now[i] + near * c[i] + beside * (d[i] + b[i]) + next * (e[i] + a[i]);
    }
}

fn cross_fade(x: &mut [f32], start: usize, from: Pitch, to: Pitch) {
    /// No more than the shortest period without the two samples beside it.
    const GROUP: usize = 12;
    let ((old_period, old), (period, new)) = (from.filter(), to.filter());
    for (g, window) in WINDOW.as_chunks::<GROUP>().0.iter().enumerate() {
        let at = start + g * GROUP;
        let past = |period: usize| {
            let mut copy = [0.; GROUP + 4];
            copy.copy_from_slice(&x[at - period - 2..][..GROUP + 4]);
            copy
        };
        let (a, b) = (past(old_period), past(period));
        for (i, x) in x[at..][..GROUP].iter_mut().enumerate() {
            let f = window[i] * window[i];
            *x = *x
                + (1. - f) * old[0] * a[i + 2]
                + (1. - f) * old[1] * (a[i + 3] + a[i + 1])
                + (1. - f) * old[2] * (a[i + 4] + a[i])
                + f * new[0] * b[i + 2]
                + f * new[1] * (b[i + 3] + b[i + 1])
                + f * new[2] * (b[i + 4] + b[i]);
        }
    }
}

/// Undoes the emphasis and puts the last `size` samples of each channel into `out`, or adds them to it.
pub fn write(memory: &[Memory], last: &mut [f32; 2], size: usize, add: bool, out: &mut [f32]) {
    /// Keeps very small numbers, which are slow, out of the filter.
    const TINY: f32 = 1e-30;
    const EMPHASIS: f32 = 0.850_006_1;
    const SCALE: f32 = 1. / 32768.;
    if let ([left, right], false) = (memory, add) {
        let [mut l, mut r] = *last;
        let samples = left.0[PAST - size..PAST]
            .iter()
            .zip(&right.0[PAST - size..PAST]);
        for (out, (x, y)) in out.as_chunks_mut::<2>().0.iter_mut().zip(samples) {
            let (x, y) = (x + TINY + l, y + TINY + r);
            (l, r) = (EMPHASIS * x, EMPHASIS * y);
            *out = [SCALE * x, SCALE * y];
        }
        *last = [l, r];
        return;
    }
    let channels = memory.len();
    for (c, (memory, last)) in memory.iter().zip(last).enumerate() {
        let out = out[c..].iter_mut().step_by(channels);
        for (out, x) in out.zip(&memory.0[PAST - size..PAST]) {
            if add {
                let x = x + *last + TINY;
                *last = EMPHASIS * x;
                *out += SCALE * x;
            } else {
                let x = x + TINY + *last;
                *last = EMPHASIS * x;
                *out = SCALE * x;
            }
        }
    }
}

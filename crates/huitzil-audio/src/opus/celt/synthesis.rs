// SPDX-License-Identifier: MPL-2.0 AND BSD-3-Clause
//
// Translated to Rust and modified from libopus 1.6.1 (celt/bands.c, celt/celt_decoder.c, celt/mathops.h).
// Copyright (c) 2007-2008 CSIRO
// Copyright (c) 2007-2010 Xiph.Org Foundation
// Copyright (c) 2008-2009 Gregory Maxwell
// Copyright (c) 2002-2008 Jean-Marc Valin
// Copyright (c) 2024 Arm Limited
// Licensed under the BSD licence in LICENSES/BSD-3-Clause-Opus.txt.

//! From shapes and levels to samples: scaling, the inverse transform and the noise for short blocks that lost everything.
use super::bands::{Filled, LONGEST};
use super::energy::{History, Levels};
use super::memory::{Memory, PAST};
use super::shape::{next_random, normalise};
use super::tables::{BANDS, EDGES, MEAN_LEVELS, SHORT};
use super::transform::{TRANSFORMS, Work};
use std::ops::Range;

fn power_of_two(x: f32) -> f32 {
    (std::f64::consts::LN_2 * f64::from(x)).exp() as f32
}

/// The frame's size and how it is divided.
#[derive(Clone)]
pub struct Layout {
    pub bands: Range<usize>,
    pub coded_channels: usize,
    /// Logarithm of the frame size in shortest blocks.
    pub log: usize,
    pub transient: bool,
}

/// In transients a short block of a band can end up with nothing at all, which would be heard as a hole. Fill it with noise
/// as quiet as the last frames were.
pub fn fill_holes(
    x: &mut [f32],
    layout: &Layout,
    filled: &Filled,
    history: &History,
    shape_bits: &[i32; BANDS],
    mut seed: u32,
) {
    let log = layout.log;
    for i in layout.bands.clone() {
        let width = EDGES[i + 1] - EDGES[i];
        let depth = ((1 + shape_bits[i]) / width as i32) >> log;
        let most = 0.5 * power_of_two(-0.125 * depth as f32);
        let scale = 1. / ((width << log) as f32).sqrt();
        for c in 0..layout.coded_channels {
            let mut last = history.last[c][i];
            let mut before = history.before_last[c][i];
            if layout.coded_channels == 1 {
                last = last.max(history.last[1][i]);
                before = before.max(history.before_last[1][i]);
            }
            let rise = (history.now[c][i] - last.min(before)).max(0.);
            let mut noise = 2. * power_of_two(-rise);
            if log == 3 {
                noise *= std::f32::consts::SQRT_2;
            }
            let noise = noise.min(most) * scale;
            let x = &mut x[(c * SHORT + EDGES[i]) << log..][..width << log];
            let mut changed = false;
            for k in (0..1 << log).filter(|k| filled[i][c] >> k & 1 == 0) {
                for x in x[k..].iter_mut().step_by(1 << log) {
                    let up = next_random(&mut seed) & 0x8000 != 0;
                    *x = if up { noise } else { -noise };
                }
                changed = true;
            }
            if changed {
                normalise(x, 1.);
            }
        }
    }
}

/// Gives the bands their levels. Everything outside of them becomes zero.
fn scale(x: &[f32], levels: &[f32; BANDS], bands: Range<usize>, log: usize, freq: &mut [f32]) {
    freq[..EDGES[bands.start] << log].fill(0.);
    freq[EDGES[bands.end] << log..].fill(0.);
    for i in bands {
        let at = EDGES[i] << log..EDGES[i + 1] << log;
        let gain = power_of_two((levels[i] + MEAN_LEVELS[i]).min(32.));
        for (to, x) in freq[at.clone()].iter_mut().zip(&x[at]) {
            *to = x * gain;
        }
    }
}

/// Coefficients of both channels, and what the transform needs.
pub struct Spectrum {
    freq: [[f32; LONGEST]; 2],
    work: Work,
}
impl Spectrum {
    pub fn new() -> Self {
        Self {
            freq: [[0.; LONGEST]; 2],
            work: Work::new(),
        }
    }

    /// Adds a frame at the end of the memory of each channel. `x` has the coded channels one after the other.
    pub fn synthesise(
        &mut self,
        memory: &mut [Memory],
        x: &[f32],
        levels: &Levels,
        layout: &Layout,
        silence: bool,
    ) {
        let log = layout.log;
        let size = SHORT << log;
        let bands = if silence { 0..0 } else { layout.bands.clone() };
        let coded = layout.coded_channels;
        let freq = self.freq.each_mut().map(|f| &mut f[..size]);
        for ((x, freq), levels) in x.chunks_exact(size).zip(freq).zip(levels).take(coded) {
            scale(x, levels, bands.clone(), log, freq);
        }
        let [first, second] = &mut self.freq;
        if memory.len() == 1 && coded == 2 {
            for (a, b) in first[..size].iter_mut().zip(second) {
                *a = 0.5 * *a + 0.5 * *b;
            }
        }
        for (c, memory) in memory.iter_mut().enumerate() {
            let freq = &self.freq[c.min(coded - 1)][..size];
            if layout.transient {
                for (b, out) in (PAST - size..PAST).step_by(SHORT).enumerate() {
                    let out = &mut memory.0[out..];
                    TRANSFORMS[0].run(&mut self.work, &freq[b..], 1 << log, out);
                }
            } else {
                let out = &mut memory.0[PAST - size..];
                TRANSFORMS[log].run(&mut self.work, freq, 1, out);
            }
        }
    }
}

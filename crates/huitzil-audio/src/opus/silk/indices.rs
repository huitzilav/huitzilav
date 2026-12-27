// SPDX-License-Identifier: MPL-2.0 AND BSD-3-Clause
//
// Translated to Rust and modified from libopus 1.6.1 (silk/decode_indices.c, silk/NLSF_unpack.c, silk/structs.h).
// Copyright (c) 2006-2011 Skype Limited
// Licensed under the BSD licence in LICENSES/BSD-3-Clause-Opus.txt.

//! The side information of a frame: everything before the pulses.
use super::{
    books::{Book, NARROW, WIDE},
    channel::Shape,
    tables::*,
};
use crate::opus::range::RangeDecoder;

#[derive(Clone, Copy, PartialEq, Eq, Default)]
pub enum Signal {
    #[default]
    Quiet,
    Unvoiced,
    Voiced,
}

/// How much a frame relies on the one before.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Coding {
    Independent,
    /// The frame before belongs to the same packet, but had no side channel.
    Unscaled,
    Conditional,
}

/// What the next frame of the packet can be coded relative to.
#[derive(Clone, Default)]
pub struct Before {
    voiced: bool,
    lag: i16,
}

pub struct Pitch {
    /// Above the smallest lag.
    pub lag: i16,
    pub contour: usize,
    /// Which book of taps, and which taps for each part.
    pub book: usize,
    pub taps: [usize; 4],
    pub scale: usize,
}

pub struct Indices {
    pub signal: Signal,
    pub rounding: usize,
    pub gains: [i32; 4],
    pub coarse_spectrum: usize,
    pub fine_spectrum: [i32; 16],
    /// Quarters of the way from the spectrum before. 4 means none of the parts are interpolated.
    pub interpolation: i32,
    /// Only for voiced frames.
    pub pitch: Option<Pitch>,
    pub seed: i32,
}

/// Reads the side information. `active` is the voice activity from the header, always set for redundant frames.
pub fn read(
    range: &mut RangeDecoder,
    shape: Shape,
    active: bool,
    coding: Coding,
    before: &mut Before,
) -> Indices {
    let kind = if active {
        range.symbol(&KIND_ACTIVE, 8) + 2
    } else {
        range.symbol(&KIND_QUIET, 8)
    };
    let signal = [Signal::Quiet, Signal::Unvoiced, Signal::Voiced][kind >> 1];
    let mut gains = [0; 4];
    gains[0] = if coding == Coding::Conditional {
        range.symbol(&GAIN_STEP, 8)
    } else {
        let high = range.symbol(&GAIN_HIGH[signal as usize], 8);
        high << 3 | range.symbol(&UNIFORM_8, 8)
    } as i32;
    for gain in &mut gains[1..shape.parts] {
        *gain = range.symbol(&GAIN_STEP, 8) as i32;
    }
    let voiced = signal == Signal::Voiced;
    let (coarse_spectrum, fine_spectrum) = if shape.order() == 10 {
        read_spectrum(range, &NARROW, voiced)
    } else {
        read_spectrum(range, &WIDE, voiced)
    };
    let interpolation = if shape.parts == 4 {
        range.symbol(&INTERPOLATION, 8) as i32
    } else {
        4
    };
    let pitch = voiced.then(|| read_pitch(range, shape, coding, before));
    before.voiced = voiced;
    Indices {
        signal,
        rounding: kind & 1,
        gains,
        coarse_spectrum,
        fine_spectrum,
        interpolation,
        pitch,
        seed: range.symbol(&UNIFORM_4, 8) as i32,
    }
}

fn read_spectrum<const N: usize>(
    range: &mut RangeDecoder,
    book: &Book<N>,
    voiced: bool,
) -> (usize, [i32; 16]) {
    let coarse = range.symbol(&book.coarse[usize::from(voiced)], 8);
    let mut fine = [0; 16];
    for (step, choice) in fine.iter_mut().zip(&book.choice[coarse]) {
        let mut s = range.symbol(&book.fine[usize::from(choice & 7)], 8) as i32 - 4;
        if s == -4 {
            s -= range.symbol(&SPECTRUM_EXTENSION, 8) as i32;
        } else if s == 4 {
            s += range.symbol(&SPECTRUM_EXTENSION, 8) as i32;
        }
        *step = s;
    }
    (coarse, fine)
}

fn read_pitch(
    range: &mut RangeDecoder,
    shape: Shape,
    coding: Coding,
    before: &mut Before,
) -> Pitch {
    let step = if coding == Coding::Conditional && before.voiced {
        range.symbol(&LAG_STEP, 8) as i16
    } else {
        0
    };
    let lag = if step > 0 {
        before.lag.wrapping_add(step - 9)
    } else {
        let high = range.symbol(&LAG_HIGH, 8);
        let low = match shape.khz {
            8 => range.symbol(&UNIFORM_4, 8),
            12 => range.symbol(&UNIFORM_6, 8),
            _ => range.symbol(&UNIFORM_8, 8),
        };
        (high * (shape.khz / 2) + low) as i16
    };
    before.lag = lag;
    let contours: &[u8] = match (shape.khz, shape.parts) {
        (8, 4) => &CONTOUR_NARROW_20,
        (8, _) => &CONTOUR_NARROW_10,
        (_, 4) => &CONTOUR_20,
        _ => &CONTOUR_10,
    };
    let contour = range.symbol(contours, 8);
    let book = range.symbol(&PERIODICITY, 8);
    let mut taps = [0; 4];
    for index in &mut taps[..shape.parts] {
        *index = range.symbol(TAPS[book], 8);
    }
    let scale = if coding == Coding::Independent {
        range.symbol(&LTP_SCALE, 8)
    } else {
        0
    };
    Pitch {
        lag,
        contour,
        book,
        taps,
        scale,
    }
}

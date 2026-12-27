// SPDX-License-Identifier: MPL-2.0 AND BSD-3-Clause
//
// Translated to Rust and modified from libopus 1.6.1 (silk/LPC_analysis_filter.c, silk/decode_core.c, silk/PLC.c,
// silk/CNG.c).
// Copyright (c) 2006-2011 Skype Limited
// Licensed under the BSD licence in LICENSES/BSD-3-Clause-Opus.txt.

//! The filters that every sample goes through. These are the hot loops of the decoder.
use super::math::*;

/// The last 16 samples of the short-term filter before its gain, oldest first.
pub type Memory = [i32; 16];

/// Takes the short-term prediction out of `input`. `out` gets one sample for each one after the first `N`.
pub fn whiten<const N: usize>(filter: &[i16; N], input: &[i16], out: &mut [i16]) {
    let mut taps = *filter;
    taps.reverse();
    for (window, out) in input.windows(N + 1).zip(out) {
        let (past, now) = window.split_at(N);
        let predicted = past.iter().zip(&taps).fold(0i32, |sum, (&x, &c)| {
            sum.wrapping_add(i32::from(x) * i32::from(c))
        });
        *out = clip16(round_shift(
            (i32::from(now[0]) << 12).wrapping_sub(predicted),
            12,
        ));
    }
}

/// The long-term filter: writes `count` samples from `at` on. `next` gets the number of the sample and what the ones `lag`
/// before it predict.
pub fn repeat(
    signal: &mut [i32],
    at: usize,
    count: usize,
    lag: usize,
    taps: &[i16; 5],
    mut next: impl FnMut(usize, i32) -> i32,
) {
    for i in 0..count {
        let end = at + i + 3 - lag;
        let mut predicted = 2i32;
        for (&x, &t) in signal[end - 5..end].iter().rev().zip(taps) {
            predicted = predicted.wrapping_add(mul16(x, t));
        }
        signal[at + i] = next(i, predicted);
    }
}

/// The short-term filter: turns the excitation into sound. At least 16 samples.
pub fn synthesize<const N: usize>(
    filter: &[i16; N],
    memory: &mut Memory,
    excitation: &[i32],
    gain_q10: i32,
    out: &mut [i16],
) {
    const { assert!(N <= 16) }
    // What the samples so far add to each of the next `N`.
    let mut ahead = [0i32; N];
    for (j, sum) in ahead.iter_mut().enumerate() {
        for (&c, &x) in filter[j..].iter().zip(memory.iter().rev()) {
            *sum = sum.wrapping_add(mul16(x, c));
        }
    }
    let mut step = |e: i32| {
        let predicted = ahead[0].wrapping_add(N as i32 / 2);
        let x = e.saturating_add(shift_clipped(predicted, 4));
        for j in 0..N - 1 {
            ahead[j] = ahead[j + 1].wrapping_add(mul16(x, filter[j]));
        }
        ahead[N - 1] = mul16(x, filter[N - 1]);
        (x, clip16(round_shift(mul32(x, gain_q10), 8)))
    };
    let (early, late) = excitation.split_at(excitation.len() - memory.len());
    let (out_early, out_late) = out.split_at_mut(early.len());
    for (&e, out) in early.iter().zip(out_early) {
        *out = step(e).1;
    }
    for ((&e, out), memory) in late.iter().zip(out_late).zip(memory) {
        (*memory, *out) = step(e);
    }
}

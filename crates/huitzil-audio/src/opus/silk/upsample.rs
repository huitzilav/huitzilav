// SPDX-License-Identifier: MPL-2.0 AND BSD-3-Clause
//
// Translated to Rust and modified from libopus 1.6.1 (silk/resampler.c, silk/resampler_private_up2_HQ.c,
// silk/resampler_private_IIR_FIR.c, silk/resampler_rom.c, silk/resampler_rom.h).
// Copyright (c) 2006-2011 Skype Limited
// Licensed under the BSD licence in LICENSES/BSD-3-Clause-Opus.txt.

//! From 8, 12 or 16 kHz to 48 kHz: first to twice the rate, then between those samples.
use super::{channel::LONGEST, math::*};

/// The filters for the first half, one for even and one for odd samples.
const EVEN: [i16; 3] = [1746, 14986, -26453];
const ODD: [i16; 3] = [6854, 25769, -9994];
/// The filters for the second half, for 0, 4, 6 and 8 twelfths of the way to the next sample.
const AT_0: [i16; 8] = [189, -600, 617, 30567, 2996, -1375, 425, -46];
const AT_4: [i16; 8] = [-48, 758, -3956, 23973, 15143, -3957, 967, -107];
const AT_6: [i16; 8] = [-99, 972, -4222, 18278, 21254, -4235, 905, -80];
const AT_8: [i16; 8] = [-103, 896, -3487, 11950, 26341, -3350, 529, -4];

#[derive(Clone, Default)]
pub struct Upsampler {
    khz: usize,
    /// The last samples of the input. They make the delay equal for all rates.
    late: [i16; 7],
    even: [i32; 3],
    odd: [i32; 3],
    /// The last samples of twice the rate.
    doubled: [i16; 8],
}

impl Upsampler {
    pub fn new(khz: usize) -> Self {
        Self {
            khz,
            ..Self::default()
        }
    }

    /// Whole milliseconds, at most 20. `out` is 48 samples for each.
    pub fn run(&mut self, input: &[i16], out: &mut [i16]) {
        let delay = match self.khz {
            8 => 0,
            12 => 4,
            _ => 7,
        };
        let mut doubled = [0i16; 8 + 2 * LONGEST];
        let doubled = &mut doubled[..8 + 2 * input.len()];
        doubled[..8].copy_from_slice(&self.doubled);
        let (now, later) = input.split_at(input.len() - delay);
        let (first, second) = doubled[8..].split_at_mut(2 * delay);
        self.double(&{ self.late }[..delay], first);
        self.double(now, second);
        self.late[..delay].copy_from_slice(later);
        self.doubled.copy_from_slice(&doubled[2 * input.len()..]);
        match self.khz {
            8 => between::<1, 3>(doubled, out, [(0, &AT_0), (0, &AT_4), (0, &AT_8)]),
            12 => between::<1, 2>(doubled, out, [(0, &AT_0), (0, &AT_6)]),
            _ => between::<2, 3>(doubled, out, [(0, &AT_0), (0, &AT_8), (1, &AT_4)]),
        }
    }

    fn double(&mut self, input: &[i16], out: &mut [i16]) {
        let (mut even, mut odd) = (self.even, self.odd);
        for (&x, out) in input.iter().zip(out.as_chunks_mut::<2>().0.iter_mut()) {
            let x = i32::from(x) << 10;
            out[0] = clip16(round_shift(all_pass(&mut even, &EVEN, x), 10));
            out[1] = clip16(round_shift(all_pass(&mut odd, &ODD, x), 10));
        }
        (self.even, self.odd) = (even, odd);
    }
}

/// Three filters that only change the phase, one after the other.
#[inline(always)]
fn all_pass(state: &mut [i32; 3], factors: &[i16; 3], x: i32) -> i32 {
    let mut section = |i: usize, x: i32| {
        let y = x.wrapping_sub(state[i]);
        let mut z = mul16(y, factors[i]);
        if i == 2 {
            // The last factor is above one half and stored less one.
            z = z.wrapping_add(y);
        }
        let out = state[i].wrapping_add(z);
        state[i] = x.wrapping_add(z);
        out
    };
    let x = section(0, x);
    let x = section(1, x);
    section(2, x)
}

/// `OUT` samples for every `IN`: each is a start and a filter over 8 samples from there.
fn between<const IN: usize, const OUT: usize>(
    input: &[i16],
    out: &mut [i16],
    filters: [(usize, &[i16; 8]); OUT],
) {
    for (x, out) in input
        .windows(8 + IN - 1)
        .step_by(IN)
        .zip(out.as_chunks_mut::<OUT>().0.iter_mut())
    {
        for (out, (start, filter)) in out.iter_mut().zip(filters) {
            let x: &[i16; 8] = x[start..].first_chunk().expect("8 samples");
            let sum: i32 = x
                .iter()
                .zip(filter)
                .map(|(&x, &f)| i32::from(x) * i32::from(f))
                .sum();
            *out = clip16(round_shift(sum, 15));
        }
    }
}

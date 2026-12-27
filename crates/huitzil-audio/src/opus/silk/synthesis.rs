// SPDX-License-Identifier: MPL-2.0 AND BSD-3-Clause
//
// Translated to Rust and modified from libopus 1.6.1 (silk/decode_core.c).
// Copyright (c) 2006-2011 Skype Limited
// Licensed under the BSD licence in LICENSES/BSD-3-Clause-Opus.txt.

//! From pulses to sound.
use super::{
    channel::{Channel, LONGEST, Parameters},
    filter,
    indices::Signal,
    math::*,
    tables::ROUNDING_Q10,
};

impl Channel {
    /// Fills `out` with the frame. After a loss this can change the lags and taps.
    pub fn synthesize(&mut self, p: &mut Parameters, pulses: &[i16; LONGEST], out: &mut [i16]) {
        self.excite(p, pulses);
        if self.shape.order() == 10 {
            self.run_filters::<10>(p, out);
        } else {
            self.run_filters::<16>(p, out);
        }
    }

    fn excite(&mut self, p: &Parameters, pulses: &[i16; LONGEST]) {
        let offset = ROUNDING_Q10[usize::from(p.signal == Signal::Voiced)][p.rounding] << 4;
        let mut seed = p.seed;
        for (e, &pulse) in self
            .excitation_q14
            .iter_mut()
            .zip(pulses)
            .take(self.shape.frame())
        {
            seed = next_random(seed);
            let pulse = i32::from(pulse);
            let x = (pulse << 14) - pulse.signum() * (80 << 4) + offset;
            // All ones for a negative seed: the sign is changed without a branch, as it is random.
            let flip = seed >> 31;
            *e = (x ^ flip) - flip;
            seed = seed.wrapping_add(pulse);
        }
    }

    fn run_filters<const N: usize>(&mut self, p: &mut Parameters, out: &mut [i16]) {
        let (part, history) = (self.shape.part(), self.shape.history());
        // What the long-term filter repeats, relative to the current gain.
        let mut signal_q15 = [0i32; 2 * LONGEST];
        let mut excitation = [0i32; LONGEST / 4];
        let excitation = &mut excitation[..part];
        for k in 0..self.shape.parts {
            let filter = p.filters_q12[k >> 1]
                .first_chunk::<N>()
                .expect("16 coefficients");
            let gain = p.gains_q16[k];
            let mut inverse_q31 = inverse(gain, 47);
            let change_q16 = if gain == self.gain_q16 {
                1 << 16
            } else {
                divide(self.gain_q16, gain, 16)
            };
            if change_q16 != 1 << 16 {
                for x in &mut self.memory_q14 {
                    *x = mul32(change_q16, *x);
                }
            }
            self.gain_q16 = gain;
            let mut voiced = p.signal == Signal::Voiced;
            if !voiced && self.losses > 0 && self.last_signal == Signal::Voiced && k < 2 {
                // Leave the pitch of the made up frame slowly.
                voiced = true;
                p.taps_q14[k] = [0, 0, 1 << 12, 0, 0];
                p.lags[k] = self.last_lag;
            }
            let at = history + k * part;
            let now = &self.excitation_q14[k * part..][..part];
            if voiced {
                let lag = p.lags[k];
                let recent = at - lag - 2..at;
                if k == 0 || (k == 2 && p.interpolated) {
                    // With a new filter the output has to be taken apart again.
                    if k == 2 {
                        self.output[history..at].copy_from_slice(&out[..2 * part]);
                    } else {
                        inverse_q31 = mul16(inverse_q31, p.scale_q14) << 2;
                    }
                    let mut residual = [0i16; LONGEST];
                    let residual = &mut residual[..lag + 2];
                    filter::whiten(filter, &self.output[at - lag - 2 - N..at], residual);
                    for (s, &r) in signal_q15[recent].iter_mut().zip(&*residual) {
                        *s = mul16(inverse_q31, r);
                    }
                } else if change_q16 != 1 << 16 {
                    for s in &mut signal_q15[recent] {
                        *s = mul32(change_q16, *s);
                    }
                }
                filter::repeat(
                    &mut signal_q15,
                    at,
                    part,
                    lag,
                    &p.taps_q14[k],
                    |i, predicted| {
                        let e = now[i].wrapping_add(predicted << 1);
                        excitation[i] = e;
                        e << 1
                    },
                );
            }
            let input = if voiced { &*excitation } else { now };
            filter::synthesize(
                filter,
                &mut self.memory_q14,
                input,
                gain >> 6,
                &mut out[k * part..][..part],
            );
        }
    }
}

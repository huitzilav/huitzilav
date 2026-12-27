// SPDX-License-Identifier: MPL-2.0 AND BSD-3-Clause
//
// Translated to Rust and modified from libopus 1.6.1 (silk/PLC.c, silk/PLC.h).
// Copyright (c) 2006-2011 Skype Limited
// Licensed under the BSD licence in LICENSES/BSD-3-Clause-Opus.txt.

//! What is played in place of a lost frame: the last frame goes on, a little quieter and noisier every time.
use super::{
    channel::{Channel, LONGEST, Parameters, Shape},
    filter,
    indices::Signal,
    math::*,
    spectrum,
};

#[derive(Clone, Default)]
pub struct Concealment {
    khz: usize,
    lag_q8: i32,
    taps_q14: [i16; 5],
    filter_q12: [i16; 16],
    scale_q14: i16,
    /// Of the last two parts.
    gains_q16: [i32; 2],
    /// Of the last frame that arrived.
    shape: Shape,
    seed: i32,
    noise_q14: i16,
    /// Energy of the last made up frame, and by how much it is shifted down. `None` after a frame that arrived.
    energy: Option<(i32, u32)>,
}

impl Concealment {
    fn set_rate(&mut self, shape: Shape) {
        if self.khz != shape.khz {
            self.khz = shape.khz;
            self.lag_q8 = (shape.frame() << 7) as i32;
            self.gains_q16 = [1 << 16; 2];
            self.shape = Shape { khz: 4, parts: 2 };
        }
    }

    /// Keeps what is needed to go on after this frame.
    pub fn learn(&mut self, shape: Shape, p: &Parameters) {
        self.set_rate(shape);
        self.taps_q14 = [0; 5];
        let last = shape.parts - 1;
        if p.signal == Signal::Voiced {
            // The strongest of the last parts that make up a whole period.
            let mut strongest = 0;
            for k in (0..=last).rev().take(p.lags[last].div_ceil(shape.part())) {
                let sum = p.taps_q14[k].iter().map(|&t| i32::from(t)).sum();
                if sum > strongest {
                    strongest = sum;
                    self.lag_q8 = (p.lags[k] << 8) as i32;
                }
            }
            self.taps_q14[2] = limit_strength(strongest);
        } else {
            self.lag_q8 = (shape.longest_lag() << 8) as i32;
        }
        let order = shape.order();
        self.filter_q12[..order].copy_from_slice(&p.filters_q12[1][..order]);
        self.scale_q14 = p.scale_q14;
        self.gains_q16 = [p.gains_q16[last - 1], p.gains_q16[last]];
        self.shape = shape;
    }

    /// How loud the noise in the made up frame is.
    pub fn noise_gain(&self) -> i32 {
        mul32(self.noise_q14.into(), self.gains_q16[1])
    }

    pub fn measure(&mut self, frame: &[i16]) {
        self.energy = Some(energy(frame));
    }

    /// Avoids a jump in loudness from a made up frame to `frame`.
    pub fn fade_in(&mut self, frame: &mut [i16]) {
        let Some((mut before, shift_before)) = self.energy.take() else {
            return;
        };
        let (mut now, shift) = energy(frame);
        before >>= shift.saturating_sub(shift_before);
        now >>= shift_before.saturating_sub(shift);
        if now <= before {
            return;
        }
        let zeros = before.leading_zeros() as i32 - 1;
        let ratio_q24 = (before << zeros) / (now >> (24 - zeros).max(0)).max(1);
        let mut gain_q16 = root(ratio_q24) << 4;
        // Four times as steep as it would have to be, so that the start of a word isn't lost.
        let step = (((1 << 16) - gain_q16) / frame.len() as i32) << 2;
        for x in frame {
            *x = mul16(gain_q16, *x) as i16;
            gain_q16 += step;
            if gain_q16 > 1 << 16 {
                break;
            }
        }
    }
}

/// Keeps the pitch between 0.7 and 0.95 of the period before.
fn limit_strength(sum_q14: i32) -> i16 {
    let (scale, bits) = match sum_q14 {
        ..11469 => ((11469 << 10) / sum_q14.max(1), 10),
        11469..=15565 => return sum_q14 as i16,
        _ => ((15565 << 14) / sum_q14, 14),
    };
    // Only the lower 16 bits of the scale count in libopus.
    ((i32::from(sum_q14 as i16) * i32::from(scale as i16)) >> bits) as i16
}

impl Channel {
    /// Makes up a frame and returns the lag at its end.
    pub fn extrapolate(&mut self, out: &mut [i16]) -> usize {
        self.concealment.set_rate(self.shape);
        if self.shape.order() == 10 {
            self.extrapolate_with::<10>(out)
        } else {
            self.extrapolate_with::<16>(out)
        }
    }

    fn extrapolate_with<const N: usize>(&mut self, out: &mut [i16]) -> usize {
        let (part, history) = (self.shape.part(), self.shape.history());
        let noise = self.quieter_part();
        let c = &mut self.concealment;
        if self.fresh {
            c.filter_q12 = [0; 16];
        }
        spectrum::damp(&mut c.filter_q12[..N], 64881);
        let filter = *c.filter_q12.first_chunk::<N>().expect("16 coefficients");

        let voiced = self.last_signal == Signal::Voiced;
        let first = self.losses == 0;
        let keep_pitch = if first { 32440 } else { 31130 };
        let mut keep_noise = match (voiced, first) {
            (true, true) => 31130,
            (true, false) => 26214,
            (false, true) => 32440,
            (false, false) => 29491,
        };
        if first {
            c.noise_q14 = 1 << 14;
            if voiced {
                let rest = c
                    .taps_q14
                    .iter()
                    .fold(1i16 << 14, |rest, &t| rest.wrapping_sub(t))
                    .max(3277);
                c.noise_q14 = ((i32::from(rest) * i32::from(c.scale_q14)) >> 14) as i16;
            } else {
                // Less noise if the filter amplifies a lot.
                let gain = spectrum::inverse_gain(&filter).clamp(1 << 22, 1 << 27) << 3;
                keep_noise = mul16(gain, keep_noise as i16) >> 14;
            }
        }

        let mut lag = round_shift(c.lag_q8, 8) as usize;
        let mut signal_q14 = [0i32; 2 * LONGEST];
        let mut residual = [0i16; LONGEST];
        let residual = &mut residual[..lag + 2];
        filter::whiten(
            &filter,
            &self.output[history - lag - 2 - N..history],
            residual,
        );
        let inverse_q30 = inverse(c.gains_q16[1], 46).min(i32::MAX >> 1);
        for (s, &r) in signal_q14[history - lag - 2..history]
            .iter_mut()
            .zip(&*residual)
        {
            *s = mul16(inverse_q30, r);
        }

        for k in 0..self.shape.parts {
            let (mut seed, noise_q14) = (c.seed, c.noise_q14);
            filter::repeat(
                &mut signal_q14,
                history + k * part,
                part,
                lag,
                &c.taps_q14,
                |_, predicted| {
                    seed = next_random(seed);
                    let x = noise[(seed >> 25 & 127) as usize];
                    predicted.wrapping_add(mul16(x, noise_q14)) << 2
                },
            );
            c.seed = seed;
            for tap in &mut c.taps_q14 {
                *tap = ((keep_pitch * i32::from(*tap)) >> 15) as i16;
            }
            c.noise_q14 = ((i32::from(c.noise_q14) * i32::from(keep_noise as i16)) >> 15) as i16;
            let longest = (self.shape.longest_lag() << 8) as i32;
            c.lag_q8 = (c.lag_q8 + mul16(c.lag_q8, 655)).min(longest);
            lag = round_shift(c.lag_q8, 8) as usize;
        }
        let excitation = &signal_q14[history..][..out.len()];
        filter::synthesize(
            &filter,
            &mut self.memory_q14,
            excitation,
            c.gains_q16[1] >> 6,
            out,
        );
        lag
    }

    /// 128 samples of the excitation to take noise from, out of the quieter one of the last two parts.
    fn quieter_part(&self) -> [i32; 128] {
        let part = self.shape.part();
        let c = &self.concealment;
        let mut last = [[0i16; LONGEST / 4]; 2];
        for (k, last) in last.iter_mut().enumerate() {
            let excitation = &self.excitation_q14[(self.shape.parts - 2 + k) * part..][..part];
            for (x, &e) in last.iter_mut().zip(excitation) {
                *x = clip16(mul32(e, c.gains_q16[k] >> 6) >> 8);
            }
        }
        let (a, shift_a) = energy(&last[0][..part]);
        let (b, shift_b) = energy(&last[1][..part]);
        let skipped = usize::from(a >> shift_b < b >> shift_a);
        let end = (c.shape.parts - skipped) * c.shape.part();
        let start = end.saturating_sub(128);
        *self.excitation_q14[start..]
            .first_chunk()
            .expect("at least 128 samples")
    }
}

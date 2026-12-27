// SPDX-License-Identifier: MPL-2.0 AND Apache-2.0
//
// Translated to Rust and modified from Apple's ALAC reference decoder
// (github.com/macosforge/alac, commit c38887c, codec/dp_dec.c and codec/dplib.h).
// Copyright (c) 2001-2011 Apple Inc. All rights reserved.
// Licensed under the Apache License, Version 2.0 (see LICENSES/Apache-2.0.txt).

#[inline]
fn sign_of(v: i32) -> i32 {
    ((0u32.wrapping_sub(v as u32) >> 31) as i32) | (v >> 31)
}

#[inline]
fn sign_extend(v: i32, chan_shift: u32) -> i32 {
    v.wrapping_shl(chan_shift) >> chan_shift
}

/// First-order running-sum predictor used in-place for `mode != 0` (`num_active == 31`). (AUD-D22)
pub fn predict_running_sum(samples: &mut [i32], chan_bits: u32) {
    if samples.len() <= 1 {
        return;
    }
    let chan_shift = 32 - chan_bits;
    let mut prev = samples[0];
    for s in &mut samples[1..] {
        prev = sign_extend(s.wrapping_add(prev), chan_shift);
        *s = prev;
    }
}

/// Restores samples from residuals using the adaptive FIR predictor. (AUD-D22)
pub fn predict(residuals: &[i32], out: &mut [i32], coefs: &[i16], chan_bits: u32, den_shift: u32) {
    let num = residuals.len();
    if num == 0 {
        return;
    }
    let order = coefs.len();
    if order == 0 {
        out.copy_from_slice(residuals);
        return;
    }
    let chan_shift = 32 - chan_bits;
    if order == 31 {
        let mut prev = residuals[0];
        out[0] = prev;
        for j in 1..num {
            prev = sign_extend(residuals[j].wrapping_add(prev), chan_shift);
            out[j] = prev;
        }
        return;
    }

    out[0] = residuals[0];
    let warmup = order.min(num - 1);
    let mut prev = out[0];
    for j in 1..=warmup {
        prev = sign_extend(residuals[j].wrapping_add(prev), chan_shift);
        out[j] = prev;
    }
    if num <= order + 1 {
        return;
    }

    let den_half = if den_shift > 0 {
        1i32 << (den_shift - 1)
    } else {
        0
    };
    match order {
        4 => predict_fixed::<4>(residuals, out, coefs, chan_shift, den_shift, den_half),
        5 => predict_fixed::<5>(residuals, out, coefs, chan_shift, den_shift, den_half),
        6 => predict_fixed::<6>(residuals, out, coefs, chan_shift, den_shift, den_half),
        8 => predict_fixed::<8>(residuals, out, coefs, chan_shift, den_shift, den_half),
        _ => predict_general(residuals, out, coefs, chan_shift, den_shift, den_half),
    }
}

fn predict_fixed<const ORDER: usize>(
    residuals: &[i32],
    out: &mut [i32],
    init_coefs: &[i16],
    chan_shift: u32,
    den_shift: u32,
    den_half: i32,
) {
    let mut c = [0i16; ORDER];
    c.copy_from_slice(&init_coefs[..ORDER]);
    let lim = ORDER + 1;
    let mut newest = out[ORDER];

    for j in lim..residuals.len() {
        let (before, now) = out.split_at_mut(j);
        let top = before[j - lim];
        let Some(prev) = before.last_chunk::<ORDER>() else {
            return;
        };

        let mut d = [0i32; ORDER];
        d[0] = top.wrapping_sub(newest);
        for k in 1..ORDER {
            d[k] = top.wrapping_sub(prev[ORDER - 1 - k]);
        }

        let mut sum = den_half;
        for k in 0..ORDER {
            sum = sum.wrapping_sub(i32::from(c[k]).wrapping_mul(d[k]));
        }

        let del = residuals[j];
        let mut del0 = del;
        let sg = sign_of(del);
        newest = sign_extend(
            del.wrapping_add(top).wrapping_add(sum >> den_shift),
            chan_shift,
        );
        now[0] = newest;

        if sg > 0 {
            for k in (0..ORDER).rev() {
                let sgn = sign_of(d[k]);
                c[k] = c[k].wrapping_sub(sgn as i16);
                if k == 0 {
                    break;
                }
                del0 = del0.wrapping_sub(
                    ((ORDER - k) as i32).wrapping_mul(sgn.wrapping_mul(d[k]) >> den_shift),
                );
                if del0 <= 0 {
                    break;
                }
            }
        } else if sg < 0 {
            for k in (0..ORDER).rev() {
                let sgn = 0i32.wrapping_sub(sign_of(d[k]));
                c[k] = c[k].wrapping_sub(sgn as i16);
                if k == 0 {
                    break;
                }
                del0 = del0.wrapping_sub(
                    ((ORDER - k) as i32).wrapping_mul(sgn.wrapping_mul(d[k]) >> den_shift),
                );
                if del0 >= 0 {
                    break;
                }
            }
        }
    }
}

fn predict_general(
    residuals: &[i32],
    out: &mut [i32],
    init_coefs: &[i16],
    chan_shift: u32,
    den_shift: u32,
    den_half: i32,
) {
    let order = init_coefs.len();
    let mut c = [0i16; 32];
    c[..order].copy_from_slice(init_coefs);
    let lim = order + 1;

    for j in lim..residuals.len() {
        let top = out[j - lim];
        let mut sum = 0i32;
        for k in 0..order {
            sum = sum.wrapping_add(i32::from(c[k]).wrapping_mul(out[j - 1 - k].wrapping_sub(top)));
        }

        let del = residuals[j];
        let mut del0 = del;
        let sg = sign_of(del);
        out[j] = sign_extend(
            del.wrapping_add(top)
                .wrapping_add(sum.wrapping_add(den_half) >> den_shift),
            chan_shift,
        );

        if sg > 0 {
            for k in (0..order).rev() {
                let dd = top.wrapping_sub(out[j - 1 - k]);
                let sgn = sign_of(dd);
                c[k] = c[k].wrapping_sub(sgn as i16);
                del0 = del0.wrapping_sub(
                    ((order - k) as i32).wrapping_mul(sgn.wrapping_mul(dd) >> den_shift),
                );
                if del0 <= 0 {
                    break;
                }
            }
        } else if sg < 0 {
            for k in (0..order).rev() {
                let dd = top.wrapping_sub(out[j - 1 - k]);
                let sgn = sign_of(dd);
                c[k] = c[k].wrapping_add(sgn as i16);
                del0 = del0.wrapping_sub(
                    ((order - k) as i32)
                        .wrapping_mul((0i32.wrapping_sub(sgn)).wrapping_mul(dd) >> den_shift),
                );
                if del0 >= 0 {
                    break;
                }
            }
        }
    }
}

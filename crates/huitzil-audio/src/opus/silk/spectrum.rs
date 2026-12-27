// SPDX-License-Identifier: MPL-2.0 AND BSD-3-Clause
//
// Translated to Rust and modified from libopus 1.6.1 (silk/NLSF_decode.c, silk/NLSF_stabilize.c, silk/NLSF2A.c,
// silk/LPC_fit.c, silk/LPC_inv_pred_gain.c, silk/bwexpander.c, silk/bwexpander_32.c, silk/sort.c).
// Copyright (c) 2006-2011 Skype Limited
// Copyright (c) 2013 Koen Vos
// Licensed under the BSD licence in LICENSES/BSD-3-Clause-Opus.txt.

//! Line spectra, and how they become the coefficients of the short-term filter.
use super::{
    books::{Book, COSINE_Q12},
    math::*,
};

/// The end of the scale that line frequencies are on.
const END: i32 = 1 << 15;

/// The line frequencies of a frame, rising, with 15 bits after the point.
pub fn lines<const N: usize>(book: &Book<N>, coarse: usize, fine: &[i32; 16]) -> [i16; N] {
    let mut lines = [0; N];
    let mut above = 0;
    for i in (0..N).rev() {
        let choice = usize::from(book.choice[coarse][i]);
        let predicted = (above * i32::from(book.prediction_q8[choice >> 3][i])) >> 8;
        // Steps are a tenth closer to zero than their number says.
        let step = (fine[i] << 10) - 102 * fine[i].signum();
        above = predicted + mul16(step, book.step_q16 as i16);
        let line = (above << 14) / i32::from(book.weights_q9[coarse][i])
            + (i32::from(book.coarse_q8[coarse][i]) << 7);
        lines[i] = line.clamp(0, 32767) as i16;
    }
    separate(&mut lines, book.distances_q15);
    lines
}

/// Moves lines apart that are too close, because the filter could become unstable.
fn separate<const N: usize>(lines: &mut [i16; N], distances: &[i16]) {
    let distance = |i: usize| i32::from(distances[i]);
    for _ in 0..20 {
        let mut worst = (0, i32::from(lines[0]) - distance(0));
        for i in 1..=N {
            let line = lines.get(i).map_or(END, |&l| l.into());
            let gap = line - i32::from(lines[i - 1]) - distance(i);
            if gap < worst.1 {
                worst = (i, gap);
            }
        }
        let (i, gap) = worst;
        if gap >= 0 {
            return;
        }
        if i == 0 {
            lines[0] = distances[0];
        } else if i == N {
            lines[N - 1] = (END - distance(N)) as i16;
        } else {
            // Both keep their middle, unless the lines on one side need the room.
            let half = distance(i) >> 1;
            let lowest = (0..i).map(distance).sum::<i32>() + half;
            let highest = END - (i + 1..=N).map(distance).sum::<i32>() - half;
            let sum = i32::from(lines[i - 1]) + i32::from(lines[i]);
            let middle = ((sum >> 1) + (sum & 1)).clamp(lowest, highest);
            lines[i - 1] = (middle - half) as i16;
            lines[i] = lines[i - 1] + distances[i];
        }
    }
    // It doesn't settle: sort them and push them up, then down.
    lines.sort_unstable();
    lines[0] = lines[0].max(distances[0]);
    for i in 1..N {
        lines[i] = lines[i].max(lines[i - 1].saturating_add(distances[i]));
    }
    lines[N - 1] = lines[N - 1].min((END - distance(N)) as i16);
    for i in (0..N - 1).rev() {
        lines[i] = lines[i].min(lines[i + 1] - distances[i + 1]);
    }
}

/// The lines `quarters` of the way from `before` to `lines`.
pub fn between<const N: usize>(before: &[i16], lines: &[i16; N], quarters: i32) -> [i16; N] {
    std::array::from_fn(|i| {
        let from = i32::from(before[i]);
        (from + ((quarters * (i32::from(lines[i]) - from)) >> 2)) as i16
    })
}

/// The filter coefficients of a line spectrum, with 12 bits after the point.
pub fn to_filter<const N: usize>(lines: &[i16; N]) -> [i16; N] {
    // This order loses the least precision.
    let order: &[u8] = if N == 16 {
        &[0, 15, 8, 7, 4, 11, 12, 3, 2, 13, 10, 5, 6, 9, 14, 1]
    } else {
        &[0, 9, 6, 3, 4, 5, 8, 1, 2, 7]
    };
    let mut cosines = [0; N];
    for (&line, &place) in lines.iter().zip(order) {
        let line = i32::from(line);
        let at = (line >> 8) as usize;
        let from = i32::from(COSINE_Q12[at]);
        let step = i32::from(COSINE_Q12[at + 1]) - from;
        cosines[usize::from(place)] = round_shift((from << 8) + step * (line & 255), 4);
    }
    let even = polynomial::<N>(&cosines, 0);
    let odd = polynomial::<N>(&cosines, 1);
    let mut wide = [0i32; N];
    for k in 0..N / 2 {
        let p = even[k + 1].wrapping_add(even[k]);
        let q = odd[k + 1].wrapping_sub(odd[k]);
        wide[k] = q.wrapping_neg().wrapping_sub(p);
        wide[N - 1 - k] = q.wrapping_sub(p);
    }
    let mut filter = fit(&mut wide);
    for i in 0..16 {
        if inverse_gain(&filter) != 0 {
            break;
        }
        // Too close to unstable.
        damp32(&mut wide, 65536 - (2 << i));
        filter = wide.map(|c| round_shift(c, 5) as i16);
    }
    filter
}

/// Multiplies out the factors of every second line from `first` on.
fn polynomial<const N: usize>(cosines: &[i32; N], first: usize) -> [i32; 9] {
    let times = |a: i32, b: i32| round_shift64(i64::from(a) * i64::from(b), 16) as i32;
    let mut p = [0i32; 9];
    p[0] = 1 << 16;
    p[1] = -cosines[first];
    for k in 1..N / 2 {
        let c = cosines[2 * k + first];
        p[k + 1] = p[k - 1].wrapping_shl(1).wrapping_sub(times(c, p[k]));
        for n in (2..=k).rev() {
            p[n] = p[n].wrapping_add(p[n - 2].wrapping_sub(times(c, p[n - 1])));
        }
        p[1] = p[1].wrapping_sub(c);
    }
    p
}

/// From 17 to 12 bits after the point, damped until the coefficients fit in 16 bits.
fn fit<const N: usize>(wide: &mut [i32; N]) -> [i16; N] {
    for _ in 0..10 {
        let mut largest = (0, 0);
        for (i, c) in wide.iter().enumerate() {
            if c.wrapping_abs() > largest.1 {
                largest = (i as i32, c.wrapping_abs());
            }
        }
        let size = round_shift(largest.1, 5);
        if size <= i16::MAX.into() {
            return wide.map(|c| round_shift(c, 5) as i16);
        }
        let size = size.min(163_838);
        let excess = (size - i32::from(i16::MAX)) << 14;
        damp32(wide, 65470 - excess / ((size * (largest.0 + 1)) >> 2));
    }
    let clipped = wide.map(|c| clip16(round_shift(c, 5)));
    *wide = clipped.map(|c| i32::from(c) << 5);
    clipped
}

/// Multiplies the coefficients by rising powers of `factor_q16`, which moves the filter away from being unstable.
fn damp32(filter: &mut [i32], factor_q16: i32) {
    let mut f = factor_q16;
    for c in filter {
        *c = mul32(f, *c);
        f += round_shift(f * (factor_q16 - 65536), 16);
    }
}

/// The same for finished coefficients.
pub fn damp(filter: &mut [i16], factor_q16: i32) {
    let mut f = factor_q16;
    for c in filter {
        *c = round_shift(f * i32::from(*c), 16) as i16;
        f += round_shift(f * (factor_q16 - 65536), 16);
    }
}

/// One divided by how much the filter amplifies, with 30 bits after the point. 0 if it isn't stable.
pub fn inverse_gain(filter: &[i16]) -> i32 {
    /// Closest to 1 that a reflection may come, 24 bits after the point.
    const LIMIT: i32 = 16_773_022;
    const ONE: i32 = 1 << 30;
    if filter.iter().map(|&c| i32::from(c)).sum::<i32>() >= 4096 {
        return 0;
    }
    let mut a = [0; 16];
    for (a, &c) in a.iter_mut().zip(filter) {
        *a = i32::from(c) << 12;
    }
    let mut gain = ONE;
    for k in (0..filter.len()).rev() {
        if a[k].wrapping_abs() > LIMIT || a[k] == i32::MIN {
            return 0;
        }
        let reflection = -(a[k] << 7);
        let rest = ONE - mul_high(reflection, reflection);
        gain = mul_high(gain, rest) << 2;
        if gain < 107_374 {
            return 0;
        }
        if k == 0 {
            break;
        }
        let bits = 32 - rest.leading_zeros();
        let factor = i64::from(inverse(rest, bits as i32 + 30));
        let step = |x: i32, y: i32| {
            let product = round_shift64(i64::from(y) * i64::from(reflection), 31) as i32;
            i32::try_from(round_shift64(
                i64::from(x.saturating_sub(product)) * factor,
                bits,
            ))
            .ok()
        };
        for n in 0..k.div_ceil(2) {
            let (x, y) = (a[n], a[k - 1 - n]);
            let (Some(new_x), Some(new_y)) = (step(x, y), step(y, x)) else {
                return 0;
            };
            a[n] = new_x;
            a[k - 1 - n] = new_y;
        }
    }
    gain
}

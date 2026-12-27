// SPDX-License-Identifier: MPL-2.0 AND BSD-3-Clause
//
// Translated to Rust and modified from libopus 1.6.1 (silk/macros.h, silk/Inlines.h, silk/SigProc_FIX.h,
// silk/log2lin.c, silk/sum_sqr_shift.c).
// Copyright (c) 2006-2011 Skype Limited
// Licensed under the BSD licence in LICENSES/BSD-3-Clause-Opus.txt.

//! Integer arithmetic as SILK wants it. `_q16` in a name means that 65536 stands for 1.
//!
//! Damaged data can make sums and shifts overflow. They wrap around as in libopus, so that both give the same samples.

/// `a * b`, where `b` has 16 bits after the point.
#[inline(always)]
pub fn mul16(a: i32, b: i16) -> i32 {
    ((i64::from(a) * i64::from(b)) >> 16) as i32
}

/// The same with a factor of 32 bits.
#[inline(always)]
pub fn mul32(a: i32, b: i32) -> i32 {
    ((i64::from(a) * i64::from(b)) >> 16) as i32
}

/// The upper half of the product.
#[inline(always)]
pub fn mul_high(a: i32, b: i32) -> i32 {
    ((i64::from(a) * i64::from(b)) >> 32) as i32
}

/// Divides by `1 << bits` and rounds. `bits` is at least 2.
#[inline(always)]
pub fn round_shift(a: i32, bits: u32) -> i32 {
    ((a >> (bits - 1)) + 1) >> 1
}

#[inline(always)]
pub fn round_shift64(a: i64, bits: u32) -> i64 {
    ((a >> (bits - 1)) + 1) >> 1
}

#[inline(always)]
pub fn clip16(a: i32) -> i16 {
    a.clamp(i16::MIN.into(), i16::MAX.into()) as i16
}

/// Multiplies by `1 << bits`, at most up to the limits of 32 bits.
#[inline(always)]
pub fn shift_clipped(a: i32, bits: u32) -> i32 {
    a.clamp(i32::MIN >> bits, i32::MAX >> bits) << bits
}

/// The next number of the generator that encoder and decoder share.
#[inline(always)]
pub fn next_random(seed: i32) -> i32 {
    seed.wrapping_mul(196_314_165).wrapping_add(907_633_515)
}

/// Moves the point of a result that has `extra` bits too many.
fn settle(result: i32, extra: i32) -> i32 {
    match extra {
        ..=0 => shift_clipped(result, -extra as u32),
        1..32 => result >> extra,
        _ => 0,
    }
}

/// `a` with its highest bit moved up to bit 30, and by how much.
fn normalize(a: i32) -> (i32, i32) {
    let room = a.wrapping_abs().leading_zeros() as i32 - 1;
    (a.wrapping_shl(room as u32), room)
}

/// Roughly `(1 << q) / b`. `b` isn't 0.
pub fn inverse(b: i32, q: i32) -> i32 {
    let (b, room) = normalize(b);
    let rough = (i32::MAX >> 2) / (b >> 16);
    let error = ((1 << 29) - mul16(b, rough as i16)) << 3;
    let result = (rough << 16).wrapping_add(mul32(error, rough));
    settle(result, 61 - room - q)
}

/// Roughly `(a << q) / b`. `b` isn't 0.
pub fn divide(a: i32, b: i32, q: i32) -> i32 {
    let (a, room_a) = normalize(a);
    let (b, room_b) = normalize(b);
    let inverse = ((i32::MAX >> 2) / (b >> 16)) as i16;
    let result = mul16(a, inverse);
    let rest = a.wrapping_sub(mul_high(b, result).wrapping_shl(3));
    let result = result.wrapping_add(mul16(rest, inverse));
    settle(result, 29 + room_a - room_b - q)
}

/// Roughly the square root.
pub fn root(x: i32) -> i32 {
    if x <= 0 {
        return 0;
    }
    let zeros = x.leading_zeros();
    let fraction = x.rotate_right(24u32.wrapping_sub(zeros) & 31) & 127;
    let y = if zeros & 1 == 1 { 32768 } else { 46214 } >> (zeros >> 1);
    y + mul16(y, (213 * fraction) as i16)
}

/// Roughly 2 to the power of `log_q7`, which is in `0..3967`.
pub fn power(log_q7: i32) -> i32 {
    let whole = 1 << (log_q7 >> 7);
    let fraction = log_q7 & 127;
    let curve = fraction + mul16(fraction * (128 - fraction), -174);
    if log_q7 < 2048 {
        whole + ((whole * curve) >> 7)
    } else {
        whole + (whole >> 7) * curve
    }
}

/// The sum of the squares, and by how many bits it was shifted down to leave two bits of room.
pub fn energy(x: &[i16]) -> (i32, u32) {
    let sum = |start: i32, bits: u32| {
        x.chunks(2).fold(start, |sum, pair| {
            let squares = pair
                .iter()
                .fold(0u32, |s, &v| s + (i32::from(v) * i32::from(v)) as u32);
            sum.wrapping_add((squares >> bits) as i32)
        })
    };
    let largest = 31 - (x.len() as u32).leading_zeros();
    let rough = sum(x.len() as i32, largest);
    let bits = (largest + 3).saturating_sub(rough.leading_zeros());
    (sum(0, bits), bits)
}

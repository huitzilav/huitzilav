// SPDX-License-Identifier: MPL-2.0 AND Apache-2.0
//
// Translated to Rust and modified from Apple's ALAC reference decoder
// (github.com/macosforge/alac, commit c38887c, codec/matrix_dec.c).
// Copyright (c) 2004-2011 Apple Inc. All rights reserved.
// Licensed under the Apache License, Version 2.0 (see LICENSES/Apache-2.0.txt).

#[inline]
fn clip_bits(v: i32, bit_shift: u32) -> i32 {
    v.wrapping_shl(bit_shift) >> bit_shift
}

/// Restores shifted low bytes and sign-extends a single channel into `dst`. (AUD-D23)
pub fn finalize_mono(
    src: &[i32],
    shift_buf: &[u16],
    bytes_shifted: u8,
    bit_depth: u8,
    dst: &mut [i32],
) {
    let bit_shift = 32 - u32::from(bit_depth);
    if bytes_shifted != 0 {
        let shift = u32::from(bytes_shifted) * 8;
        for ((&v, &low), d) in src.iter().zip(shift_buf).zip(dst) {
            *d = clip_bits(v.wrapping_shl(shift) | i32::from(low), bit_shift);
        }
    } else if bit_shift != 0 {
        for (&v, d) in src.iter().zip(dst) {
            *d = clip_bits(v, bit_shift);
        }
    } else {
        dst.copy_from_slice(src);
    }
}

/// Unmixes a stereo pair `(u, v)`, restores shifted low bytes, and writes to `dst_l` and `dst_r`. (AUD-D23)
#[allow(clippy::too_many_arguments)]
pub fn unmix_pair(
    u: &[i32],
    v: &[i32],
    shift_buf: &[u16],
    bytes_shifted: u8,
    mix_bits: u8,
    mix_res: i8,
    bit_depth: u8,
    dst_l: &mut [i32],
    dst_r: &mut [i32],
) {
    let bit_shift = 32 - u32::from(bit_depth);
    let shift = u32::from(bytes_shifted) * 8;
    let res = i32::from(mix_res);
    let mb = u32::from(mix_bits);

    match (mix_res != 0, bytes_shifted != 0) {
        (true, true) => {
            for ((((&su, &sv), lows), dl), dr) in u
                .iter()
                .zip(v)
                .zip(shift_buf.as_chunks::<2>().0)
                .zip(dst_l)
                .zip(dst_r)
            {
                let l = su.wrapping_add(sv).wrapping_sub(res.wrapping_mul(sv) >> mb);
                let r = l.wrapping_sub(sv);
                *dl = clip_bits(l.wrapping_shl(shift) | i32::from(lows[0]), bit_shift);
                *dr = clip_bits(r.wrapping_shl(shift) | i32::from(lows[1]), bit_shift);
            }
        }
        (true, false) => {
            for (((&su, &sv), dl), dr) in u.iter().zip(v).zip(dst_l).zip(dst_r) {
                let l = su.wrapping_add(sv).wrapping_sub(res.wrapping_mul(sv) >> mb);
                let r = l.wrapping_sub(sv);
                *dl = clip_bits(l, bit_shift);
                *dr = clip_bits(r, bit_shift);
            }
        }
        (false, true) => {
            for ((((&su, &sv), lows), dl), dr) in u
                .iter()
                .zip(v)
                .zip(shift_buf.as_chunks::<2>().0)
                .zip(dst_l)
                .zip(dst_r)
            {
                *dl = clip_bits(su.wrapping_shl(shift) | i32::from(lows[0]), bit_shift);
                *dr = clip_bits(sv.wrapping_shl(shift) | i32::from(lows[1]), bit_shift);
            }
        }
        (false, false) => {
            for (((&su, &sv), dl), dr) in u.iter().zip(v).zip(dst_l).zip(dst_r) {
                *dl = clip_bits(su, bit_shift);
                *dr = clip_bits(sv, bit_shift);
            }
        }
    }
}

/// Fast path for 1-channel packets: write `f32` directly into `out`.
pub fn write_mono_f32(
    src: &[i32],
    shift_buf: &[u16],
    bytes_shifted: u8,
    bit_depth: u8,
    scale: f32,
    out: &mut Vec<f32>,
) {
    let bit_shift = 32 - u32::from(bit_depth);
    out.resize(src.len(), 0.0);
    if bytes_shifted != 0 {
        let shift = u32::from(bytes_shifted) * 8;
        for ((&v, &low), d) in src.iter().zip(shift_buf).zip(out.iter_mut()) {
            *d = clip_bits(v.wrapping_shl(shift) | i32::from(low), bit_shift) as f32 * scale;
        }
    } else {
        for (&v, d) in src.iter().zip(out.iter_mut()) {
            *d = clip_bits(v, bit_shift) as f32 * scale;
        }
    }
}

/// Fast path for 2-channel single-CPE packets: unmix and interleave `f32` directly into `out`.
#[allow(clippy::too_many_arguments)]
pub fn write_stereo_f32(
    u: &[i32],
    v: &[i32],
    shift_buf: &[u16],
    bytes_shifted: u8,
    mix_bits: u8,
    mix_res: i8,
    bit_depth: u8,
    scale: f32,
    out: &mut Vec<f32>,
) {
    let bit_shift = 32 - u32::from(bit_depth);
    let shift = u32::from(bytes_shifted) * 8;
    let res = i32::from(mix_res);
    let mb = u32::from(mix_bits);
    out.resize(u.len() * 2, 0.0);
    let pairs = out.as_chunks_mut::<2>().0;

    match (mix_res != 0, bytes_shifted != 0) {
        (true, true) => {
            for (((&su, &sv), lows), dst) in
                u.iter().zip(v).zip(shift_buf.as_chunks::<2>().0).zip(pairs)
            {
                let l = su.wrapping_add(sv).wrapping_sub(res.wrapping_mul(sv) >> mb);
                let r = l.wrapping_sub(sv);
                let l = clip_bits(l.wrapping_shl(shift) | i32::from(lows[0]), bit_shift);
                let r = clip_bits(r.wrapping_shl(shift) | i32::from(lows[1]), bit_shift);
                *dst = [l as f32 * scale, r as f32 * scale];
            }
        }
        (true, false) => {
            for ((&su, &sv), dst) in u.iter().zip(v).zip(pairs) {
                let l = su.wrapping_add(sv).wrapping_sub(res.wrapping_mul(sv) >> mb);
                let r = l.wrapping_sub(sv);
                *dst = [
                    clip_bits(l, bit_shift) as f32 * scale,
                    clip_bits(r, bit_shift) as f32 * scale,
                ];
            }
        }
        (false, true) => {
            for (((&su, &sv), lows), dst) in
                u.iter().zip(v).zip(shift_buf.as_chunks::<2>().0).zip(pairs)
            {
                let l = clip_bits(su.wrapping_shl(shift) | i32::from(lows[0]), bit_shift);
                let r = clip_bits(sv.wrapping_shl(shift) | i32::from(lows[1]), bit_shift);
                *dst = [l as f32 * scale, r as f32 * scale];
            }
        }
        (false, false) => {
            for ((&su, &sv), dst) in u.iter().zip(v).zip(pairs) {
                *dst = [
                    clip_bits(su, bit_shift) as f32 * scale,
                    clip_bits(sv, bit_shift) as f32 * scale,
                ];
            }
        }
    }
}

// SPDX-License-Identifier: MPL-2.0 AND Apache-2.0
//
// Translated to Rust and modified from Apple's ALAC reference decoder
// (github.com/macosforge/alac, commit c38887c, codec/ag_dec.c and codec/aglib.h).
// Copyright (c) 2001-2011 Apple Inc. All rights reserved.
// Licensed under the Apache License, Version 2.0 (see LICENSES/Apache-2.0.txt).

use crate::bits::Bits;

const QB_SHIFT: u32 = 9;
const QB: u32 = 1 << QB_SHIFT;
const MMUL_SHIFT: u32 = 2;
const MDEN_SHIFT: u32 = QB_SHIFT - MMUL_SHIFT - 1;
const MOFF: u32 = 1 << (MDEN_SHIFT - 2);
const BIT_OFF: u32 = 24;
const MAX_PREFIX: u32 = 9;
const MAX_RUN_BITS: u32 = 16;
const MAX_MEAN_CLAMP: u32 = 0xffff;

/// Decodes adaptive Golomb-Rice residuals into `out`. (AUD-D21)
pub fn decode_residuals(
    bits: &mut Bits<'_>,
    out: &mut [i32],
    mb_init: u32,
    pb: u32,
    kb: u32,
    max_bits: u32,
) -> Option<()> {
    // Keep a local copy of the bit reader so its fields stay in registers.
    let mut b = *bits;
    let wb = (1u32 << kb) - 1;
    let mut mb = mb_init;
    let mut zmode = 0u32;
    let mut i = 0usize;
    let len = out.len();

    while i < len {
        // One refill covers the worst-case codeword (9 prefix + 32 escape = 41 bits).
        if b.available < 42 {
            b.refill();
        }
        let m = mb >> QB_SHIFT;
        let k = (31 - m.wrapping_add(3).leading_zeros()).min(kb);
        let rice_m = (1u32 << k) - 1;

        let n = read_code(&mut b, rice_m, k, max_bits)?;

        let ndecode = n.wrapping_add(zmode);
        let sign = 0i32.wrapping_sub((ndecode & 1) as i32) | 1;
        out[i] = ((ndecode.wrapping_add(1) >> 1) as i32).wrapping_mul(sign);
        i += 1;

        mb = pb
            .wrapping_mul(ndecode)
            .wrapping_add(mb)
            .wrapping_sub(pb.wrapping_mul(mb) >> QB_SHIFT);
        if n > MAX_MEAN_CLAMP {
            mb = MAX_MEAN_CLAMP;
        }

        zmode = 0;
        if mb.wrapping_shl(MMUL_SHIFT) < QB && i < len {
            if b.available < 26 {
                b.refill();
            }
            zmode = 1;
            let rk = mb
                .leading_zeros()
                .wrapping_sub(BIT_OFF)
                .wrapping_add(mb.wrapping_add(MOFF) >> MDEN_SHIFT);
            let mz = ((1u32 << rk) - 1) & wb;
            let run = read_run(&mut b, mz, rk)? as usize;
            if run > len - i {
                return None;
            }
            out[i..i + run].fill(0);
            i += run;
            if run >= 65_535 {
                zmode = 0;
            }
            mb = 0;
        }
    }

    *bits = b;
    Some(())
}

#[inline]
fn read_code(b: &mut Bits<'_>, m: u32, k: u32, max_bits: u32) -> Option<u32> {
    let ones = (!b.word).leading_zeros();
    if ones >= MAX_PREFIX {
        let used = MAX_PREFIX + max_bits;
        if b.available < used {
            return None;
        }
        let val = ((b.word << MAX_PREFIX) >> (64 - max_bits)) as u32;
        b.word <<= used;
        b.available -= used;
        return Some(val);
    }
    let pre_used = ones + 1;
    if k == 1 {
        if b.available < pre_used {
            return None;
        }
        b.word <<= pre_used;
        b.available -= pre_used;
        return Some(ones);
    }
    let after = b.word << pre_used;
    let v = (after >> (64 - k)) as u32;
    if v < 2 {
        let used = ones + k;
        if b.available < used {
            return None;
        }
        b.word = after << (k - 1);
        b.available -= used;
        Some(ones.wrapping_mul(m))
    } else {
        let used = pre_used + k;
        if b.available < used {
            return None;
        }
        b.word = after << k;
        b.available -= used;
        Some(ones.wrapping_mul(m).wrapping_add(v - 1))
    }
}

#[inline]
fn read_run(b: &mut Bits<'_>, m: u32, k: u32) -> Option<u32> {
    let ones = (!b.word).leading_zeros();
    if ones >= MAX_PREFIX {
        let used = MAX_PREFIX + MAX_RUN_BITS;
        if b.available < used {
            return None;
        }
        let val = ((b.word << MAX_PREFIX) >> (64 - MAX_RUN_BITS)) as u32;
        b.word <<= used;
        b.available -= used;
        return Some(val);
    }
    let pre_used = ones + 1;
    let after = b.word << pre_used;
    let v = (after >> (64 - k)) as u32;
    if v < 2 {
        let used = ones + k;
        if b.available < used {
            return None;
        }
        b.word = after << (k - 1);
        b.available -= used;
        Some(ones.wrapping_mul(m))
    } else {
        let used = pre_used + k;
        if b.available < used {
            return None;
        }
        b.word = after << k;
        b.available -= used;
        Some(ones.wrapping_mul(m).wrapping_add(v - 1))
    }
}

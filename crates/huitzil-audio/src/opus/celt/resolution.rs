// SPDX-License-Identifier: MPL-2.0 AND BSD-3-Clause
//
// Translated to Rust and modified from libopus 1.6.1 (celt/bands.c).
// Copyright (c) 2007-2008 CSIRO
// Copyright (c) 2007-2009 Xiph.Org Foundation
// Copyright (c) 2008-2009 Gregory Maxwell
// Licensed under the BSD licence in LICENSES/BSD-3-Clause-Opus.txt.

//! Changes between time and frequency resolution within a band.
use super::tables::WIDEST;

/// Takes sums and differences of neighbours. `x` holds `stride` interleaved sequences.
pub fn haar(x: &mut [f32], stride: usize) {
    const HALF: f32 = std::f32::consts::FRAC_1_SQRT_2;
    if stride == 1 {
        for [a, b] in x.as_chunks_mut::<2>().0 {
            let (x, y) = (HALF * *a, HALF * *b);
            (*a, *b) = (x + y, x - y);
        }
        return;
    }
    for pair in x.chunks_exact_mut(2 * stride) {
        let (a, b) = pair.split_at_mut(stride);
        for (a, b) in a.iter_mut().zip(b) {
            let (x, y) = (HALF * *a, HALF * *b);
            (*a, *b) = (x + y, x - y);
        }
    }
}

/// The order of the short blocks if they come from sums and differences: a bit-reversed Gray code, backwards so that the
/// lowest frequencies are at the end. For 2, 4, 8 and 16 blocks.
const ORDER: [usize; 30] = [
    1, 0, //
    3, 0, 2, 1, //
    7, 0, 4, 3, 6, 1, 5, 2, //
    15, 0, 8, 7, 12, 3, 11, 4, 14, 1, 9, 6, 13, 2, 10, 5,
];

fn place(i: usize, blocks: usize, sums: bool) -> usize {
    if sums { ORDER[blocks - 2 + i] } else { i }
}

/// From interleaved blocks to one block after the other.
pub fn deinterleave(x: &mut [f32], blocks: usize, sums: bool) {
    let mut copy = [0.; WIDEST];
    let copy = &mut copy[..x.len()];
    copy.copy_from_slice(x);
    let len = x.len() / blocks;
    for i in 0..blocks {
        let to = &mut x[place(i, blocks, sums) * len..][..len];
        for (to, from) in to.iter_mut().zip(copy[i..].iter().step_by(blocks)) {
            *to = *from;
        }
    }
}

/// The reverse of [`deinterleave`].
pub fn interleave(x: &mut [f32], blocks: usize, sums: bool) {
    let mut copy = [0.; WIDEST];
    let copy = &mut copy[..x.len()];
    copy.copy_from_slice(x);
    let len = x.len() / blocks;
    for i in 0..blocks {
        let from = &copy[place(i, blocks, sums) * len..][..len];
        for (to, from) in x[i..].iter_mut().step_by(blocks).zip(from) {
            *to = *from;
        }
    }
}

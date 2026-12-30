// SPDX-License-Identifier: MPL-2.0
//! Vorbis I §4.3.1 (window) and §4.3.8 (overlap), with the symmetry that `transform.rs` describes. All lengths are multiples of four.
use super::four::Four;

/// The rising side of a window with `n` samples. The falling side is its mirror image.
pub(super) fn slope(n: usize) -> Vec<f32> {
    let half_pi = std::f64::consts::FRAC_PI_2;
    let step = half_pi / n as f64;
    (0..n)
        .map(|i| {
            let s = ((i as f64 + 0.5) * step).sin();
            (half_pi * s * s).sin() as f32
        })
        .collect()
}

/// Writes the samples from the centre of the block before to the centre of this one.
/// `before` is the first half of t of the block before, `now` the whole t of this one. `slope` can be shorter than both,
/// then the window is 0 or 1 in the rest.
pub(super) fn overlap(before: &[f32], now: &[f32], slope: &[f32], out: &mut [f32]) {
    let half = slope.len() / 2;
    let (before, before_only) = before.split_at(half);
    let (now_only, now) = now[now.len() / 2..].split_at(now.len() / 2 - half);
    let (start, rest) = out.split_at_mut(before_only.len());
    let (middle, end) = rest.split_at_mut(2 * half);
    negate_reversed(before_only, start);
    negate_reversed(now_only, end);
    let (left, right) = middle.split_at_mut(half);
    let (up, down) = slope.split_at(half);
    let (up, down) = (up.as_chunks().0, down.as_chunks().0);
    let (before, now) = (before.as_chunks().0, now.as_chunks().0);
    let samples = left
        .as_chunks_mut()
        .0
        .iter_mut()
        .zip(right.as_chunks_mut().0.iter_mut().rev());
    let window = up.iter().zip(down.iter().rev());
    for (((l, r), (up, down)), (b, n)) in samples.zip(window).zip(before.iter().rev().zip(now)) {
        let (up, down) = (Four(*up), Four(*down).reversed());
        let (b, n) = (Four(*b).reversed(), Four(*n));
        *l = (-b).times_plus(down, n * up).0;
        *r = (-(n.times_plus(down, b * up))).reversed().0;
    }
}

fn negate_reversed(from: &[f32], to: &mut [f32]) {
    let to = to.as_chunks_mut().0;
    for (x, t) in to.iter_mut().zip(from.as_chunks().0.iter().rev()) {
        *x = (-Four(*t)).reversed().0;
    }
}

/// Puts the rows of all channels side by side. `order` has the row of each output channel.
pub(super) fn interleave(rows: &[f32], width: usize, order: &[u8], out: &mut [f32]) {
    match order.len() {
        1 => out.copy_from_slice(&rows[..out.len()]),
        2 => interleave_fixed::<2>(rows, width, order, out),
        6 => interleave_fixed::<6>(rows, width, order, out),
        8 => interleave_fixed::<8>(rows, width, order, out),
        n => {
            for (i, frame) in out.chunks_exact_mut(n).enumerate() {
                for (x, &row) in frame.iter_mut().zip(order) {
                    *x = rows[row as usize * width + i];
                }
            }
        }
    }
}

fn interleave_fixed<const C: usize>(rows: &[f32], width: usize, order: &[u8], out: &mut [f32]) {
    let out = out.as_chunks_mut::<C>().0;
    let rows: [&[f32]; C] =
        std::array::from_fn(|c| &rows[order[c] as usize * width..][..out.len()]);
    for (i, frame) in out.iter_mut().enumerate() {
        for (x, row) in frame.iter_mut().zip(rows) {
            *x = row[i];
        }
    }
}

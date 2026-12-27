// SPDX-License-Identifier: MPL-2.0
use super::*;

#[test]
fn transform_matches_the_direct_sum() {
    for bits in 5..=12 {
        let n = 1usize << bits;
        let mut seed = 1u32;
        let x: Vec<f32> = (0..n)
            .map(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                (seed >> 8) as f32 / 8388608. - 1.
            })
            .collect();
        let mut out = vec![0.; n];
        Transform::new(n).run(&x, &mut out);
        // cos(π/4n · m) repeats after m = 8n.
        let cosines: Vec<f64> = (0..8 * n)
            .map(|m| (std::f64::consts::PI * m as f64 / (4 * n) as f64).cos())
            .collect();
        let scale = (n as f64).sqrt();
        for (j, &t) in out.iter().enumerate() {
            let direct: f64 = x
                .iter()
                .enumerate()
                .map(|(k, &x)| f64::from(x) * cosines[(2 * j + 1) * (2 * k + 1) % (8 * n)])
                .sum();
            let error = (f64::from(t) - direct).abs() / scale;
            assert!(error < 6e-7, "{n} values, {j}: {error:e}");
        }
    }
}

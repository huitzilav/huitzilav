// SPDX-License-Identifier: MPL-2.0
// AUD-D08. RFC 9639 Appendix A.3. Each restored value must fit before reuse.
pub fn restore<T: super::Sample>(x: &mut [T], coeff: &[i64], shift: u32, bits: u32) -> Option<()> {
    let bound = 1i64 << (bits - 1);
    let narrow = coeff.iter().map(|c| c.abs()).sum::<i64>() * bound <= i32::MAX as i64;
    macro_rules! predict {
        ($order:expr,$ty:ty) => {{
            let order = $order;
            let c = &coeff[..order];
            for i in order..x.len() {
                let mut sum: $ty = 0;
                for (&sample, &k) in x[i - order..i].iter().zip(c) {
                    sum += sample.into() as $ty * k as $ty;
                }
                let sample = x[i].into() + ((sum >> shift) as i64);
                if !(-bound..bound).contains(&sample) {
                    return None;
                }
                x[i] = T::from_checked(sample);
            }
        }};
    }
    macro_rules! orders {
        ($ty:ty, $($n:literal),*) => {
            match coeff.len() {
                $($n => predict!($n, $ty),)*
                n => predict!(n, $ty)
            }
        };
    }
    if narrow {
        orders!(i32, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12)
    } else {
        orders!(i64, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12)
    }
    Some(())
}

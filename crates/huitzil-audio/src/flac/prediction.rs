// SPDX-License-Identifier: MPL-2.0
use super::Sample;
use std::ops::{Add, Mul, Shr};

// AUD-D08. RFC 9639 Appendix A.3. Each restored value must fit before reuse.
pub fn restore<T: Sample>(x: &mut [T], coeff: &[i64], shift: u32, bits: u32) -> Option<()> {
    let bound = 1i64 << (bits - 1);
    let largest = coeff.iter().map(|c| c.abs()).sum::<i64>() * bound;
    if largest <= i32::MAX.into() {
        let mut narrow = [0i32; 32];
        for (n, &c) in narrow.iter_mut().zip(coeff) {
            *n = c as i32
        }
        by_order(x, &narrow[..coeff.len()], shift, bound, |v| v as i32)
    } else {
        by_order(x, coeff, shift, bound, |v| v)
    }
}
trait Number:
    Copy + Default + Into<i64> + Add<Output = Self> + Mul<Output = Self> + Shr<u32, Output = Self>
{
}
impl Number for i32 {}
impl Number for i64 {}

// The usual orders get a loop of their own, in which the compiler knows the length.
fn by_order<T: Sample, N: Number>(
    x: &mut [T],
    coeff: &[N],
    shift: u32,
    bound: i64,
    number: impl Fn(i64) -> N,
) -> Option<()> {
    macro_rules! orders {
        ($($n:literal),*) => {
            match coeff.len() {
                0 => {
                    let ok = x.iter().fold(true, |ok, &v| ok & v.fits(bound));
                    ok.then_some(())
                }
                $($n => fixed::<T, N, $n>(x, coeff.try_into().ok()?, shift, bound, number),)*
                _ => any(x, coeff, shift, bound, number),
            }
        };
    }
    orders!(1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12)
}
fn fixed<T: Sample, N: Number, const ORDER: usize>(
    x: &mut [T],
    coeff: &[N; ORDER],
    shift: u32,
    bound: i64,
    number: impl Fn(i64) -> N,
) -> Option<()> {
    // The newest sample comes from a register: reading it back right after it was written is slow.
    let mut newest = number(x.get(ORDER - 1).copied()?.into());
    for i in ORDER..x.len() {
        let (before, now) = x.split_at_mut(i);
        let before = before.last_chunk::<ORDER>()?;
        let mut sum = N::default();
        for i in 0..ORDER - 1 {
            sum = sum + number(before[i].into()) * coeff[i]
        }
        sum = sum + newest * coeff[ORDER - 1];
        let sample = now[0].into() + (sum >> shift).into();
        if !sample.fits(bound) {
            return None;
        }
        now[0] = T::from_checked(sample);
        newest = number(sample);
    }
    Some(())
}
fn any<T: Sample, N: Number>(
    x: &mut [T],
    coeff: &[N],
    shift: u32,
    bound: i64,
    number: impl Fn(i64) -> N,
) -> Option<()> {
    for i in coeff.len()..x.len() {
        let mut sum = N::default();
        for (&v, &c) in x[i - coeff.len()..i].iter().zip(coeff) {
            sum = sum + number(v.into()) * c
        }
        let sample = x[i].into() + (sum >> shift).into();
        if !sample.fits(bound) {
            return None;
        }
        x[i] = T::from_checked(sample);
    }
    Some(())
}

// SPDX-License-Identifier: MPL-2.0
use super::{bits::Bits, prediction};
// AUD-D09. RFC 9639 §9.2.7.
fn residual<T: super::Sample>(b: &mut Bits, x: &mut [T], order: usize) -> Option<()> {
    let width = 4 + b.read(2)? as u32;
    let parts = 1usize << b.read(4)?;
    let size = x.len() / parts;
    if width > 5 || size <= order || !x.len().is_multiple_of(parts) {
        return None;
    }
    for (i, part) in x.chunks_exact_mut(size).enumerate() {
        let samples = if i == 0 { &mut part[order..] } else { part };
        let k = b.read(width)? as u32;
        if k == (1 << width) - 1 {
            let n = b.read(5)? as u32;
            for v in samples {
                *v = T::from_checked(b.signed(n)?)
            }
        } else {
            for v in samples {
                let u = ((b.unary()? as u64) << k) | b.read(k)?;
                if u >= u32::MAX as u64 {
                    return None;
                }
                *v = T::from_checked((u >> 1) as i64 ^ -((u & 1) as i64));
            }
        }
    }
    Some(())
}
// AUD-D08. RFC 9639 §§9.2.1–9.2.6.
pub fn decode<T: super::Sample>(b: &mut Bits, x: &mut [T], depth: u32) -> Option<()> {
    let kind = b.read(7)?;
    let wasted = if b.read(1)? == 1 {
        b.unary()?.checked_add(1)?
    } else {
        0
    };
    if wasted >= depth {
        return None;
    }
    let bits = depth - wasted;
    match kind {
        0 => x.fill(T::from_checked(b.signed(bits)?)),
        1 => {
            for v in &mut *x {
                *v = T::from_checked(b.signed(bits)?)
            }
        }
        // Fixed predictors 0–4 and linear predictors 1–32.
        8..=12 | 32..=63 => {
            let order = if kind < 32 { kind - 8 } else { kind - 31 } as usize;
            for v in x.get_mut(..order)? {
                *v = T::from_checked(b.signed(bits)?)
            }
            let mut c = [0; 32];
            let (coeff, shift): (&[i64], u32) = match kind {
                8 => (&[], 0),
                9 => (&[1], 0),
                10 => (&[-1, 2], 0),
                11 => (&[1, -3, 3], 0),
                12 => (&[-1, 4, -6, 4], 0),
                _ => {
                    let precision = b.read(4)? as u32 + 1;
                    let shift = b.read(5)? as u32;
                    if precision > 15 || shift > 15 {
                        return None;
                    }
                    for k in c[..order].iter_mut().rev() {
                        *k = b.signed(precision)?
                    }
                    (&c[..order], shift)
                }
            };
            residual(b, x, order)?;
            prediction::restore(x, coeff, shift, bits)?;
        }
        _ => return None,
    }
    if wasted > 0 {
        for v in x {
            *v = T::from_checked((*v).into() << wasted)
        }
    }
    Some(())
}

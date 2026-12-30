// SPDX-License-Identifier: MPL-2.0
mod crc;
mod header;
mod prediction;
mod subframes;
use super::*;
use huitzil_core::CodecId;
pub(super) struct Flac;
use header::{LEFT_SIDE, MID_SIDE, SIDE_RIGHT};
#[derive(Default)]
struct Frames {
    settings: (u32, u32),
    samples: Vec<i32>,
    wide_side: Vec<i64>,
}
/// `i32` for all channels but the side one of 32-bit stereo, which needs 33 bits.
trait Sample: Copy + Default + Into<i64> + From<i32> {
    fn from_checked(value: i64) -> Self;
    fn plus(self, other: Self) -> Self;
    fn minus(self, other: Self) -> Self;
    fn half(self) -> Self;
    /// Whether it lies from `-bound` up to but without `bound`.
    fn fits(self, bound: i64) -> bool;
    fn to_f32(self) -> f32;
}
macro_rules! sample {
    ($signed:ty, $unsigned:ty) => {
        impl Sample for $signed {
            #[inline]
            fn from_checked(value: i64) -> Self {
                value as Self
            }
            #[inline]
            fn plus(self, other: Self) -> Self {
                self.wrapping_add(other)
            }
            #[inline]
            fn minus(self, other: Self) -> Self {
                self.wrapping_sub(other)
            }
            #[inline]
            fn half(self) -> Self {
                self >> 1
            }
            #[inline]
            fn fits(self, bound: i64) -> bool {
                self.wrapping_add(bound as Self) as $unsigned <= (2 * bound - 1) as $unsigned
            }
            #[inline]
            fn to_f32(self) -> f32 {
                self as i32 as f32
            }
        }
    };
}
sample!(i32, u32);
sample!(i64, u64);
fn buffer<T: Default + Copy>(v: &mut Vec<T>, len: usize) -> Result<&mut [T], Error> {
    if v.len() < len {
        v.try_reserve_exact(len - v.len())
            .map_err(|_| Error::Allocation)?;
        v.resize(len, T::default());
    }
    Ok(&mut v[..len])
}
impl Codec for Flac {
    fn name(&self) -> &str {
        "flac"
    }
    fn supports(&self, t: &Track) -> bool {
        t.codec.codec == CodecId::Flac
    }
    fn decoder(&self, t: &Track) -> Result<Box<dyn Decoder>, Error> {
        let settings = header::settings(&t.codec.extradata).ok_or(Error::Unsupported)?;
        Ok(Box::new(Frames {
            settings,
            ..Frames::default()
        }))
    }
}
impl Decoder for Frames {
    fn reset(&mut self) {}
    fn decode(&mut self, data: &[u8], out: &mut Vec<f32>) -> Result<AudioFormat, Error> {
        self.decode_inner(data, out).inspect_err(|_| out.clear())
    }
}
impl Frames {
    fn decode_inner(&mut self, data: &[u8], out: &mut Vec<f32>) -> Result<AudioFormat, Error> {
        let h = header::parse(data, self.settings).ok_or(Error::Damaged)?;
        let len = h.count * h.format.channels as usize;
        let side = match h.assignment {
            LEFT_SIDE | MID_SIDE => Some(1),
            SIDE_RIGHT => Some(0),
            _ => None,
        };
        let wide = h.depth == 32 && side.is_some();
        let samples = buffer(&mut self.samples, if wide { h.count } else { len })?;
        let mut b = bits::Bits::new(&data[h.len..]);
        for i in 0..usize::from(h.format.channels) {
            let depth = h.depth + u32::from(Some(i) == side);
            if depth == 33 {
                subframes::decode(&mut b, buffer(&mut self.wide_side, h.count)?, depth)
            } else {
                let start = if wide { 0 } else { i * h.count };
                subframes::decode(&mut b, &mut samples[start..start + h.count], depth)
            }
            .ok_or(Error::Damaged)?;
        }
        let remaining = b.footer().ok_or(Error::Damaged)?;
        if remaining < 2 || crc::frame(&data[..data.len() - remaining + 2]) != 0 {
            return Err(Error::Damaged);
        }
        if out.len() < len {
            out.try_reserve_exact(len - out.len())
                .map_err(|_| Error::Allocation)?;
            out.resize(len, 0.);
        } else {
            out.truncate(len);
        }
        let scale = 1. / (1i64 << (h.depth - 1)) as f32;
        if wide {
            stereo(&h, samples, &self.wide_side[..h.count], scale, out)?;
        } else if side.is_some() {
            let (a, b) = samples.split_at(h.count);
            let (main, difference) = if side == Some(0) { (b, a) } else { (a, b) };
            stereo(&h, main, difference, scale, out)?;
        } else {
            interleave(samples, h.count, scale, out);
        }
        Ok(h.format)
    }
}
// Short blocks keep the part of the output that all channels write to in the cache.
fn interleave(planes: &[i32], count: usize, scale: f32, out: &mut [f32]) {
    const BLOCK: usize = 64;
    let channels = planes.len() / count;
    for (n, block) in out.chunks_mut(BLOCK * channels).enumerate() {
        for (i, plane) in planes.chunks_exact(count).enumerate() {
            for (frame, v) in block.chunks_exact_mut(channels).zip(&plane[n * BLOCK..]) {
                frame[i] = v.to_f32() * scale
            }
        }
    }
}
// AUD-D10. RFC 9639 §4.2. Mid and half the difference both round down.
fn stereo<T: Sample>(
    h: &header::Header,
    main: &[i32],
    difference: &[T],
    scale: f32,
    out: &mut [f32],
) -> Result<(), Error> {
    match h.assignment {
        LEFT_SIDE => pairs(h, main, difference, scale, out, |left, side| {
            (left, left.minus(side))
        }),
        MID_SIDE => pairs(h, main, difference, scale, out, |mid, side| {
            let right = mid.minus(side.half());
            (right.plus(side), right)
        }),
        _ => pairs(h, main, difference, scale, out, |right, side| {
            (right.plus(side), right)
        }),
    }
}
// With up to 31 bits a sum that wraps around in 32 bits always lands outside the bound.
fn pairs<T: Sample>(
    h: &header::Header,
    main: &[i32],
    difference: &[T],
    scale: f32,
    out: &mut [f32],
    pair: impl Fn(T, T) -> (T, T),
) -> Result<(), Error> {
    let bound = 1i64 << (h.depth - 1);
    let mut inside = true;
    for ((&sample, &side), dst) in main.iter().zip(difference).zip(out.as_chunks_mut().0) {
        let (left, right) = pair(sample.into(), side);
        inside &= left.fits(bound) & right.fits(bound);
        *dst = [left.to_f32() * scale, right.to_f32() * scale];
    }
    if !inside {
        return Err(Error::Damaged);
    }
    Ok(())
}
#[cfg(test)]
mod tests;

// SPDX-License-Identifier: MPL-2.0
mod bits;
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
trait Sample: Copy + Into<i64> {
    fn from_checked(value: i64) -> Self;
}
impl Sample for i32 {
    fn from_checked(value: i64) -> Self {
        value as i32
    }
}
impl Sample for i64 {
    fn from_checked(value: i64) -> Self {
        value
    }
}
fn buffer<T: Default + Copy>(v: &mut Vec<T>, len: usize) -> Result<&mut [T], Error> {
    v.clear();
    v.try_reserve_exact(len).map_err(|_| Error::Allocation)?;
    v.resize(len, T::default());
    Ok(v)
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
        out.clear();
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
        out.try_reserve_exact(len).map_err(|_| Error::Allocation)?;
        let scale = 1. / (1i64 << (h.depth - 1)) as f32;
        if wide {
            stereo(&h, samples, &self.wide_side, scale, out)?;
        } else if side.is_some() {
            let (a, b) = samples.split_at(h.count);
            let (main, difference) = if side == Some(0) { (b, a) } else { (a, b) };
            stereo(&h, main, difference, scale, out)?;
        } else {
            out.resize(len, 0.);
            for (i, plane) in samples.chunks_exact(h.count).enumerate() {
                for (dst, &v) in out[i..]
                    .iter_mut()
                    .step_by(h.format.channels as usize)
                    .zip(plane)
                {
                    *dst = v as f32 * scale
                }
            }
        }
        Ok(h.format)
    }
}
// AUD-D10. RFC 9639 §4.2. Mid and half the difference both round down.
fn stereo(
    h: &header::Header,
    main: &[i32],
    difference: &[impl Sample],
    scale: f32,
    out: &mut Vec<f32>,
) -> Result<(), Error> {
    let bound = 1i64 << (h.depth - 1);
    for (&sample, &side) in main.iter().zip(difference) {
        let side = side.into();
        let right = i64::from(sample)
            - match h.assignment {
                LEFT_SIDE => side,
                MID_SIDE => side >> 1,
                _ => 0,
            };
        let left = right + side;
        if !(-bound..bound).contains(&left) || !(-bound..bound).contains(&right) {
            out.clear();
            return Err(Error::Damaged);
        }
        out.extend([left as f32 * scale, right as f32 * scale]);
    }
    Ok(())
}
#[cfg(test)]
mod tests;

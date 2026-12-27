// SPDX-License-Identifier: MPL-2.0
use super::*;
use huitzil_core::CodecId;

pub(super) struct Pcm;
struct Samples {
    format: AudioFormat,
    bits: u8,
    float: bool,
    be: bool,
}
impl Codec for Pcm {
    fn name(&self) -> &str {
        "pcm"
    }
    fn supports(&self, t: &Track) -> bool {
        matches!(
            t.codec.codec,
            CodecId::Pcm {
                bits: 8 | 16 | 24 | 32,
                float: false,
                ..
            } | CodecId::Pcm {
                bits: 32 | 64,
                float: true,
                ..
            }
        )
    }
    fn decoder(&self, t: &Track) -> Result<Box<dyn Decoder>, Error> {
        let CodecId::Pcm {
            bits,
            float,
            big_endian: be,
        } = t.codec.codec
        else {
            return Err(Error::Unsupported);
        };
        let format = AudioFormat::initial(t);
        if format.channels == 0 || format.sample_rate == 0 || !self.supports(t) {
            return Err(Error::Unsupported);
        }
        Ok(Box::new(Samples {
            format,
            bits,
            float,
            be,
        }))
    }
}

// AUD-D04. Silence non-finite samples, including overflow on conversion from f64.
fn finite(x: f32) -> f32 {
    if x.is_finite() { x } else { 0.0 }
}
impl Decoder for Samples {
    fn reset(&mut self) {}
    fn decode(&mut self, data: &[u8], out: &mut Vec<f32>) -> Result<AudioFormat, Error> {
        out.clear();
        let width = self.bits as usize / 8;
        let frame = width * self.format.channels as usize;
        let data = &data[..data.len() / frame * frame];
        if data.is_empty() {
            return Err(Error::Damaged);
        }
        out.try_reserve_exact(data.len() / width)
            .map_err(|_| Error::Allocation)?;
        macro_rules! read {
            ($size:literal,$x:ident,$value:expr) => {
                out.extend(data.chunks_exact($size).map(|$x| $value))
            };
        }
        match (self.float, self.bits, self.be) {
            (false, 8, _) => read!(1, x, (x[0] as f32 - 128.) / 128.),
            (false, 16, false) => read!(
                2,
                x,
                i16::from_le_bytes(x.try_into().unwrap()) as f32 / 32768.
            ),
            (false, 16, true) => read!(
                2,
                x,
                i16::from_be_bytes(x.try_into().unwrap()) as f32 / 32768.
            ),
            (false, 24, false) => read!(
                3,
                x,
                i32::from_le_bytes([0, x[0], x[1], x[2]]) as f32 / 2147483648.
            ),
            (false, 24, true) => read!(
                3,
                x,
                i32::from_be_bytes([x[0], x[1], x[2], 0]) as f32 / 2147483648.
            ),
            (false, 32, false) => read!(
                4,
                x,
                i32::from_le_bytes(x.try_into().unwrap()) as f32 / 2147483648.
            ),
            (false, 32, true) => read!(
                4,
                x,
                i32::from_be_bytes(x.try_into().unwrap()) as f32 / 2147483648.
            ),
            (true, 32, false) => read!(4, x, finite(f32::from_le_bytes(x.try_into().unwrap()))),
            (true, 32, true) => read!(4, x, finite(f32::from_be_bytes(x.try_into().unwrap()))),
            (true, 64, false) => read!(
                8,
                x,
                finite(f64::from_le_bytes(x.try_into().unwrap()) as f32)
            ),
            (true, 64, true) => read!(
                8,
                x,
                finite(f64::from_be_bytes(x.try_into().unwrap()) as f32)
            ),
            _ => return Err(Error::Unsupported),
        }
        Ok(self.format)
    }
}

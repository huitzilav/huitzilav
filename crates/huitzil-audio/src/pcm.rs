// SPDX-License-Identifier: MPL-2.0
use super::*;
use huitzil_core::CodecId;

pub(super) struct Pcm;
struct Samples {
    format: AudioFormat,
    bits: u8,
    float: bool,
    be: bool,
    signed_u8: bool,
}
impl Codec for Pcm {
    fn name(&self) -> &str {
        "pcm"
    }
    fn supports(&self, t: &Track) -> bool {
        matches!(
            t.codec.codec,
            CodecId::PcmS8
                | CodecId::Pcm {
                    bits: 8 | 16 | 24 | 32,
                    float: false,
                    ..
                }
                | CodecId::Pcm {
                    bits: 32 | 64,
                    float: true,
                    ..
                }
        )
    }
    fn decoder(&self, t: &Track) -> Result<Box<dyn Decoder>, Error> {
        let (bits, float, be, signed_u8) = match t.codec.codec {
            CodecId::PcmS8 => (8, false, false, true),
            CodecId::Pcm {
                bits,
                float,
                big_endian,
            } => (bits, float, big_endian, false),
            _ => return Err(Error::Unsupported),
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
            signed_u8,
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
        const SCALE_24: f32 = 1.0 / 2_147_483_648.0;
        match (self.float, self.bits, self.be) {
            (false, 8, _) if self.signed_u8 => read!(1, x, (x[0] as i8) as f32 / 128.),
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
            (false, 24, false) => {
                let n = data.len() / 3;
                out.resize(n, 0.0);
                // Process 4 samples (12 bytes) at a time using 32-bit loads when at least 1 extra byte follows.
                let fast = data.len().saturating_sub(1) / 12;
                for (dst, i) in out[..fast * 4]
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(0..fast)
                {
                    let b = &data[i * 12..i * 12 + 13];
                    let w0 = (u32::from_le_bytes([b[0], b[1], b[2], b[3]]) << 8) as i32;
                    let w1 = (u32::from_le_bytes([b[3], b[4], b[5], b[6]]) << 8) as i32;
                    let w2 = (u32::from_le_bytes([b[6], b[7], b[8], b[9]]) << 8) as i32;
                    let w3 = (u32::from_le_bytes([b[9], b[10], b[11], b[12]]) << 8) as i32;
                    *dst = [
                        w0 as f32 * SCALE_24,
                        w1 as f32 * SCALE_24,
                        w2 as f32 * SCALE_24,
                        w3 as f32 * SCALE_24,
                    ];
                }
                for (dst, b) in out[fast * 4..]
                    .iter_mut()
                    .zip(data[fast * 12..].as_chunks::<3>().0)
                {
                    *dst = i32::from_le_bytes([0, b[0], b[1], b[2]]) as f32 * SCALE_24;
                }
            }
            (false, 24, true) => {
                let n = data.len() / 3;
                out.resize(n, 0.0);
                let fast = data.len().saturating_sub(1) / 12;
                for (dst, i) in out[..fast * 4]
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(0..fast)
                {
                    let b = &data[i * 12..i * 12 + 13];
                    let w0 = (u32::from_be_bytes([b[0], b[1], b[2], b[3]]) & 0xffff_ff00) as i32;
                    let w1 = (u32::from_be_bytes([b[3], b[4], b[5], b[6]]) & 0xffff_ff00) as i32;
                    let w2 = (u32::from_be_bytes([b[6], b[7], b[8], b[9]]) & 0xffff_ff00) as i32;
                    let w3 = (u32::from_be_bytes([b[9], b[10], b[11], b[12]]) & 0xffff_ff00) as i32;
                    *dst = [
                        w0 as f32 * SCALE_24,
                        w1 as f32 * SCALE_24,
                        w2 as f32 * SCALE_24,
                        w3 as f32 * SCALE_24,
                    ];
                }
                for (dst, b) in out[fast * 4..]
                    .iter_mut()
                    .zip(data[fast * 12..].as_chunks::<3>().0)
                {
                    *dst = i32::from_be_bytes([b[0], b[1], b[2], 0]) as f32 * SCALE_24;
                }
            }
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

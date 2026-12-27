// SPDX-License-Identifier: MPL-2.0 AND CC0-1.0
// Translated from https://github.com/lieff/minimp3 at 43ca0d8, put in the public domain by its authors under CC0.
mod header;
mod layer12;
mod synthesis;
mod tables;
use super::*;
use header::Header;
use huitzil_core::CodecId;
use synthesis::Filter;
pub(super) struct Mpeg;
impl Codec for Mpeg {
    fn name(&self) -> &str {
        "mp3"
    }
    fn supports(&self, t: &Track) -> bool {
        matches!(t.codec.codec, CodecId::Mp1 | CodecId::Mp2)
    }
    fn decoder(&self, _: &Track) -> Result<Box<dyn Decoder>, Error> {
        Ok(Box::<Frames>::default())
    }
}
type Bands = [[f32; 576]; 2];
#[derive(Default)]
struct Frames {
    filter: Filter,
    previous: Option<(AudioFormat, usize)>,
}
impl Decoder for Frames {
    fn reset(&mut self) {
        *self = Self::default()
    }
    fn decode(&mut self, data: &[u8], out: &mut Vec<f32>) -> Result<AudioFormat, Error> {
        out.clear();
        let result = self.packet(data, out);
        if result.is_err() {
            out.clear();
            self.reset()
        }
        result
    }
}
impl Frames {
    fn packet(&mut self, mut data: &[u8], out: &mut Vec<f32>) -> Result<AudioFormat, Error> {
        let mut format = None;
        while !data.is_empty() {
            let Some(h) = Header::parse(data) else {
                if format.is_some() {
                    return Err(Error::Damaged);
                }
                data = &data[1..];
                continue;
            };
            if format.is_some_and(|f| f != h.format()) {
                return Err(Error::Damaged);
            }
            if self.previous != Some((h.format(), h.layer)) {
                self.reset();
                self.previous = Some((h.format(), h.layer))
            }
            let len = h.samples * h.channels;
            out.try_reserve(len).map_err(|_| Error::Allocation)?;
            let offset = out.len();
            out.resize(offset + len, 0.);
            let payload = &data[h.start..h.len];
            if h.layer == 3 {
                return Err(Error::Damaged);
            }
            layer12::decode(h, payload, &mut self.filter, &mut out[offset..])
                .ok_or(Error::Damaged)?;
            format = Some(h.format());
            data = &data[h.len..];
        }
        format.ok_or(Error::Damaged)
    }
}
// A frame bounds every read. Keep an eight-byte lookahead for Huffman codes.
struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
}
impl Bits<'_> {
    #[inline]
    fn peek(&self) -> u64 {
        let bytes = &self.data[self.pos / 8..];
        let word = if let Some(v) = bytes.first_chunk() {
            *v
        } else {
            let mut v = [0; 8];
            v[..bytes.len()].copy_from_slice(bytes);
            v
        };
        u64::from_be_bytes(word) << (self.pos % 8)
    }
    #[inline]
    fn read(&mut self, n: usize) -> Option<usize> {
        if n == 0 {
            return Some(0);
        }
        if self.pos + n > self.data.len() * 8 {
            return None;
        }
        let value = self.peek() >> (64 - n);
        self.pos += n;
        Some(value as usize)
    }
}
#[cfg(test)]
mod tests;

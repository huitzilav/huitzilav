// SPDX-License-Identifier: MPL-2.0
use super::{ByteSource, Error, HintPriority, TransportHint, read_exact_at};
use std::sync::Arc;

pub(super) fn page_size() -> u64 {
    if super::tiny_index() { 32 } else { 16 * 1024 }
}

#[derive(Clone, Debug, Default)]
pub(super) struct Pages {
    pub runs: super::runs::Runs,
    pub sizes: Option<Page>,
    pub chunks: Option<Page>,
}

#[derive(Clone, Debug)]
pub(super) struct Page {
    offset: u64,
    pub count: u32,
    bits: u64,
    base: u64,
    bytes: Arc<[u8]>,
    hinted: bool,
    playback_size: u64,
}

impl Page {
    pub fn new(offset: u64, end: u64, bits: u64, count: u32) -> Self {
        let count = (u64::from(count).min((end - offset).saturating_mul(8) / bits)) as u32;
        Self {
            offset,
            count,
            bits,
            base: 0,
            bytes: Arc::default(),
            hinted: false,
            playback_size: page_size(),
        }
    }
    fn range(&self, base: u64, limit: u64) -> (u64, u64) {
        (
            self.offset + base,
            (u64::from(self.count) * self.bits)
                .div_ceil(8)
                .saturating_sub(base)
                .min(limit),
        )
    }
    pub fn keep_range(&self) -> Option<(u64, u64)> {
        let (offset, len) = self.range(0, u64::MAX);
        (len > self.bytes.len() as u64).then_some((offset, len))
    }
    pub fn capacity(&self) -> u64 {
        self.range(0, page_size()).1
    }
    // The movie walk charged the first page. Reserve only extra retained
    // capacity, once per table, before announcing a larger read.
    pub fn reserve_playback(&mut self, spare: &mut u64) {
        let size = self.range(page_size(), 8 * page_size()).1;
        if size > self.playback_size && size - self.playback_size <= *spare {
            *spare -= size - self.playback_size;
            self.playback_size = size;
        }
    }
    fn end(&self) -> u64 {
        self.base + self.bytes.len() as u64
    }
    fn byte(&self, i: u32) -> u64 {
        u64::from(i) * self.bits / 8
    }
    /// How many page borders lie between two entries.
    pub fn steps(&self, from: u32, to: u32) -> u64 {
        self.byte(to) / page_size() - self.byte(from) / page_size()
    }
    pub fn missing(&self, i: u32) -> Option<(u64, u64)> {
        if i >= self.count || self.get(i).is_ok() {
            return None;
        }
        Some(self.range(self.byte(i) / page_size() * page_size(), page_size()))
    }
    pub fn hint(&self, source: &mut impl ByteSource, i: u32, priority: HintPriority) {
        let (offset, len) = self.range(self.byte(i) / page_size() * page_size(), page_size());
        if len > 0 {
            source.hint(TransportHint::WillRead {
                offset,
                len,
                priority,
            });
        }
    }
    pub fn load(
        &mut self,
        source: &mut impl ByteSource,
        i: u32,
        lookahead: bool,
    ) -> Result<(), Error> {
        if i >= self.count {
            return Err(Error::InvalidHeader("index outside table".into()));
        }
        let byte = self.byte(i);
        if !lookahead {
            self.hinted = false;
        }
        if byte < self.base || byte >= self.end() {
            // Steady reads start exactly after the loaded window. Align a
            // random landing only to the small page, even on an adjacent seek.
            let (base, size) = if lookahead && !self.bytes.is_empty() && byte == self.end() {
                (byte, self.playback_size)
            } else {
                (byte / page_size() * page_size(), page_size())
            };
            let (offset, len) = self.range(base, size);
            let mut bytes = vec![0; len as usize];
            if !read_exact_at(source, offset, &mut bytes)? {
                return Err(Error::InvalidHeader("truncated index page".into()));
            }
            self.bytes = bytes.into();
            self.base = base;
            self.hinted = false;
        }
        if lookahead && !self.hinted && byte >= self.halfway() {
            let (offset, len) = self.range(self.end(), self.playback_size);
            if len > 0 {
                source.hint(TransportHint::WillRead {
                    offset,
                    len,
                    priority: HintPriority::Soon,
                });
            }
            self.hinted = true;
        }
        Ok(())
    }
    fn halfway(&self) -> u64 {
        self.base + (self.bytes.len() as u64).div_ceil(2)
    }
    // Round up for a final partial page with an odd number of entries.
    pub fn next_check(&self) -> u32 {
        let end = if self.hinted {
            self.end()
        } else {
            self.halfway()
        };
        (end * 8).div_ceil(self.bits).min(u64::from(self.count)) as u32
    }

    pub fn get(&self, i: u32) -> Result<u64, MissingPage> {
        let at = self.byte(i).checked_sub(self.base).ok_or(MissingPage)? as usize;
        let data = self.bytes.get(at..).ok_or(MissingPage)?;
        // Fixed widths compile to a single load and byte swap without expanding
        // packed tables or changing the retained-byte budget.
        Ok(match self.bits {
            64 => u64::from_be_bytes(*data.first_chunk().ok_or(MissingPage)?),
            32 => u32::from_be_bytes(*data.first_chunk().ok_or(MissingPage)?).into(),
            16 => u16::from_be_bytes(*data.first_chunk().ok_or(MissingPage)?).into(),
            8 => u64::from(*data.first().ok_or(MissingPage)?),
            4 => {
                let byte = *data.first().ok_or(MissingPage)?;
                u64::from(if i.is_multiple_of(2) {
                    byte >> 4
                } else {
                    byte & 15
                })
            }
            _ => return Err(MissingPage),
        })
    }
}
#[derive(Debug)]
pub(super) struct MissingPage;

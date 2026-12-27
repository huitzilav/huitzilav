// SPDX-License-Identifier: MPL-2.0
//! Vorbis I §2. Fields start at the lowest bit of the first byte.
use crate::Error;

pub(super) struct Bits<'a> {
    data: &'a [u8],
    next: usize,
    /// The next bits, lowest first. Bits above `count` are either zero or already the right ones.
    word: u64,
    count: u32,
}
impl<'a> Bits<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            next: 0,
            word: 0,
            count: 0,
        }
    }
    pub fn left(&self) -> u64 {
        (self.data.len() - self.next) as u64 * 8 + u64::from(self.count)
    }
    /// Has at least 32 bits ready afterwards, unless the packet ends before that.
    #[inline(always)]
    fn fill(&mut self) {
        if self.count >= 32 {
            return;
        }
        if let Some(bytes) = self.data[self.next..].first_chunk() {
            self.word |= u64::from_le_bytes(*bytes) << self.count;
            let taken = (63 - self.count) / 8;
            self.next += taken as usize;
            self.count += taken * 8;
        } else {
            self.fill_from_end();
        }
    }
    #[cold]
    fn fill_from_end(&mut self) {
        while self.count <= 56 && self.next < self.data.len() {
            self.word |= u64::from(self.data[self.next]) << self.count;
            self.next += 1;
            self.count += 8;
        }
    }
    /// The next 32 bits, with zeros after the end of the packet.
    #[inline(always)]
    pub fn peek(&mut self) -> u32 {
        self.fill();
        self.word as u32
    }
    /// VOR-D06. Up to 32 bits. `None` is the end of the packet, and it stays that way.
    #[inline(always)]
    pub fn skip(&mut self, n: u32) -> Option<()> {
        if n > self.count {
            self.next = self.data.len();
            self.word = 0;
            self.count = 0;
            return None;
        }
        self.word >>= n;
        self.count -= n;
        Some(())
    }
    #[inline]
    pub fn read(&mut self, n: u32) -> Option<u32> {
        let value = u64::from(self.peek()) & ((1 << n) - 1);
        self.skip(n)?;
        Some(value as u32)
    }
    pub fn flag(&mut self) -> Option<bool> {
        Some(self.read(1)? == 1)
    }
    /// For headers, where the end of the packet is an error (§4.2).
    pub fn need(&mut self, n: u32) -> Result<u32, Error> {
        self.read(n).ok_or(Error::Damaged)
    }
    pub fn need_flag(&mut self) -> Result<bool, Error> {
        self.flag().ok_or(Error::Damaged)
    }
}

/// §9.2.1, the number of bits up to the highest one that is set.
pub(super) fn ilog(x: u32) -> u32 {
    u32::BITS - x.leading_zeros()
}

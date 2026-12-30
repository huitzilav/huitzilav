// SPDX-License-Identifier: MPL-2.0
#[derive(Clone)]
pub(super) struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    pub(super) fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    pub(super) fn read_bits(&mut self, n: usize) -> Option<u32> {
        if n == 0 || n > 32 || self.bit_pos.checked_add(n)? > self.data.len().checked_mul(8)? {
            return None;
        }
        let mut val = 0u32;
        for _ in 0..n {
            let byte = self.data[self.bit_pos / 8];
            let bit = (byte >> (7 - (self.bit_pos % 8))) & 1;
            val = (val << 1) | u32::from(bit);
            self.bit_pos += 1;
        }
        Some(val)
    }
}

impl BitReader<'_> {
    pub(super) fn flag(&mut self) -> Option<bool> {
        Some(self.read_bits(1)? != 0)
    }
    pub(super) fn skip(&mut self, n: usize) -> Option<()> {
        let end = self.bit_pos.checked_add(n)?;
        if end > self.data.len().checked_mul(8)? {
            return None;
        }
        self.bit_pos = end;
        Some(())
    }
    #[cfg(any(feature = "mpegts", feature = "matroska", feature = "isobmff"))]
    pub(super) fn ue(&mut self) -> Option<u32> {
        let mut zeros = 0;
        while !self.flag()? {
            zeros += 1;
            if zeros > 31 {
                return None;
            }
        }
        if zeros == 0 {
            return Some(0);
        }
        Some((1u32 << zeros) - 1 + self.read_bits(zeros)?)
    }
}

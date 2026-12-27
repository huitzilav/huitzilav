// SPDX-License-Identifier: MPL-2.0
pub(super) struct Bits<'a> {
    data: &'a [u8],
    word: u64,
    available: u32,
}
impl<'a> Bits<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            word: 0,
            available: 0,
        }
    }
    // Keep the next bit at the top. Only advance past whole bytes that fit.
    // Reloading the partial byte ORs the same bits into the next word.
    fn refill(&mut self) {
        let n = self.data.len().min(8);
        let word = if let Some(bytes) = self.data.first_chunk() {
            u64::from_be_bytes(*bytes)
        } else {
            let mut bytes = [0; 8];
            bytes[..n].copy_from_slice(self.data);
            u64::from_be_bytes(bytes)
        };
        self.word |= word >> self.available;
        let used = n.min((64 - self.available) as usize / 8);
        self.data = &self.data[used..];
        self.available += used as u32 * 8;
    }
    #[inline]
    pub fn read(&mut self, n: u32) -> Option<u64> {
        if n == 0 {
            return Some(0);
        }
        if self.available < n {
            self.refill();
            if self.available < n {
                return None;
            }
        }
        let value = self.word >> (64 - n);
        self.word <<= n;
        self.available -= n;
        Some(value)
    }
    pub fn signed(&mut self, n: u32) -> Option<i64> {
        if n == 0 {
            return Some(0);
        }
        Some(((self.read(n)? << (64 - n)) as i64) >> (64 - n))
    }
    #[inline]
    pub fn unary(&mut self) -> Option<u32> {
        let mut total = 0u32;
        loop {
            if self.available == 0 {
                self.refill();
                if self.available == 0 {
                    return None;
                }
            }
            let zeros = self.word.leading_zeros().min(self.available);
            total = total.checked_add(zeros)?;
            if zeros < self.available {
                self.available -= zeros + 1;
                self.word = self.word.wrapping_shl(zeros + 1);
                if zeros == 63 {
                    self.word = 0
                }
                return Some(total);
            }
            self.word = 0;
            self.available = 0;
        }
    }
    pub fn footer(&mut self) -> Option<usize> {
        (self.read(self.available % 8)? == 0)
            .then_some(self.data.len() + self.available as usize / 8)
    }
}

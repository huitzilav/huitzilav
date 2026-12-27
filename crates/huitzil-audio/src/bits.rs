// SPDX-License-Identifier: MPL-2.0
/// Reads bits from the highest to the lowest of each byte. `None` means that the data has ended.
#[derive(Clone, Copy)]
pub struct Bits<'a> {
    data: &'a [u8],
    pub(crate) word: u64,
    pub(crate) available: u32,
}
impl<'a> Bits<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            word: 0,
            available: 0,
        }
    }
    // Keep the next bit at the top and at least 56 bits while the data lasts.
    // Only advance past whole bytes that fit. Reloading the partial byte ORs
    // the same bits into the next word.
    #[inline]
    pub(crate) fn refill(&mut self) {
        let fit = (63 - self.available) as usize / 8;
        if let Some(bytes) = self.data.first_chunk() {
            self.word |= u64::from_be_bytes(*bytes) >> self.available;
            self.data = &self.data[fit & 7..];
            self.available |= 56;
        } else {
            *self = self.refill_end(fit);
        }
    }
    #[cold]
    fn refill_end(mut self, fit: usize) -> Self {
        let mut bytes = [0; 8];
        bytes[..self.data.len()].copy_from_slice(self.data);
        self.word |= u64::from_be_bytes(bytes) >> self.available;
        let used = fit.min(self.data.len());
        self.data = &self.data[used..];
        self.available += used as u32 * 8;
        self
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
    #[cfg(feature = "flac")]
    pub fn signed(&mut self, n: u32) -> Option<i64> {
        if n == 0 {
            return Some(0);
        }
        Some(((self.read(n)? << (64 - n)) as i64) >> (64 - n))
    }
    #[cfg(feature = "alac")]
    pub fn skip(&mut self, n: usize) -> Option<()> {
        let avail = self.available as usize;
        if n <= avail {
            let bits = n as u32;
            self.word = if bits == 64 { 0 } else { self.word << bits };
            self.available -= bits;
            return Some(());
        }
        let rem = n - avail;
        let bytes = rem / 8;
        if bytes > self.data.len() {
            return None;
        }
        self.data = &self.data[bytes..];
        self.word = 0;
        self.available = 0;
        self.read((rem % 8) as u32)?;
        Some(())
    }
    #[cfg(feature = "alac")]
    pub fn byte_align(&mut self) {
        let rem = self.available % 8;
        if rem != 0 {
            self.word <<= rem;
            self.available -= rem;
        }
    }
    #[cfg(feature = "flac")]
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
    /// Fills `out` with Rice codes: zeros up to the next one, then `k` bits, at most 30.
    #[cfg(feature = "flac")]
    pub fn rice<T>(
        &mut self,
        k: u32,
        out: &mut [T],
        value: impl Fn(u64) -> Option<T>,
    ) -> Option<()> {
        // A copy whose address is never taken stays in registers, so the slow paths get it by value.
        // One refill is mostly enough for a group.
        let mut b = *self;
        let unit = 1u64 << k;
        for group in out.chunks_mut((56 / (k + 4)) as usize) {
            b.refill();
            for v in group {
                let zeros = b.word.leading_zeros();
                let used = zeros + 1 + k;
                let code = if used <= b.available {
                    let from_one = b.word << zeros;
                    b.word = from_one << (k + 1);
                    b.available -= used;
                    u64::from(zeros) * unit + (from_one >> (63 - k)) - unit
                } else {
                    let (code, after) = b.long_rice(k)?;
                    b = after;
                    code
                };
                *v = value(code)?;
            }
        }
        *self = b;
        Some(())
    }
    #[cfg(feature = "flac")]
    #[cold]
    fn long_rice(mut self, k: u32) -> Option<(u64, Self)> {
        let zeros = self.unary()?;
        Some((u64::from(zeros) << k | self.read(k)?, self))
    }
    #[cfg(feature = "flac")]
    pub fn footer(&mut self) -> Option<usize> {
        (self.read(self.available % 8)? == 0)
            .then_some(self.data.len() + self.available as usize / 8)
    }
}

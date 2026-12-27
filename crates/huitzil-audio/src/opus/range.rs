// SPDX-License-Identifier: MPL-2.0 AND BSD-3-Clause
//
// Translated to Rust and modified from libopus 1.6.1 (celt/entdec.c, celt/entcode.c, celt/entcode.h, celt/mfrngcod.h).
// Copyright (c) 2001-2011 Timothy B. Terriberry
// Copyright (c) 2008-2009 Xiph.Org Foundation
// Licensed under the BSD licence in LICENSES/BSD-3-Clause-Opus.txt.

//! The range decoder that both halves of Opus read from.

/// The range never falls below this between two symbols.
const LOWEST: u32 = 1 << 23;

/// Symbols come from the front of the data, plain bits from its end. Past the end everything reads as zero, so nothing
/// here can fail: the caller compares [`tell`](Self::tell) with the size.
#[derive(Clone)]
pub(super) struct RangeDecoder<'a> {
    front: &'a [u8],
    /// How many bytes of `front` have been read from its end.
    from_end: usize,
    window: u64,
    window_bits: u32,
    /// All bits read, those still inside `range` included.
    total: i32,
    range: u32,
    value: u32,
    /// `range` divided by the total of the current symbol.
    step: u32,
    last: u8,
    next: usize,
    impossible: bool,
}

impl<'a> RangeDecoder<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        let first = data.first().copied().unwrap_or(0);
        let mut d = Self {
            front: data,
            from_end: 0,
            window: 0,
            window_bits: 0,
            total: 9,
            range: 1 << 7,
            value: (1 << 7) - 1 - u32::from(first >> 1),
            step: 0,
            last: first,
            next: 1,
            impossible: false,
        };
        d.widen();
        d
    }

    /// Takes the last `n` bytes away, before any plain bits have been read. A packet can end with a second frame.
    pub fn shorten(&mut self, n: usize) {
        debug_assert_eq!(self.from_end, 0);
        self.front = &self.front[..self.front.len().saturating_sub(n)];
    }

    /// The number of bytes there are.
    #[inline]
    pub fn len(&self) -> usize {
        self.front.len()
    }

    /// Counts all bits as read.
    pub fn finish(&mut self) {
        self.total += 8 * self.front.len() as i32 - self.tell();
    }

    /// Reads bytes until the range is large enough for the next symbol.
    #[inline]
    fn widen(&mut self) {
        while self.range <= LOWEST {
            self.total += 8;
            self.range <<= 8;
            let byte = self.front.get(self.next).copied().unwrap_or(0);
            self.next += 1;
            let symbol = (u32::from(self.last) << 8 | u32::from(byte)) >> 1 & 255;
            self.last = byte;
            self.value = ((self.value << 8) + (255 - symbol)) & 0x7fff_ffff;
        }
    }

    /// Where the next symbol lies out of `total` parts. [`take`](Self::take) has to follow.
    #[inline]
    pub fn look(&mut self, total: u32) -> u32 {
        self.step = self.range / total;
        let s = self.value / self.step;
        total - s.saturating_add(1).min(total)
    }

    /// The same for a total of `1 << bits`.
    #[inline]
    pub fn look_bits(&mut self, bits: u32) -> u32 {
        self.step = self.range >> bits;
        let s = self.value / self.step;
        (1 << bits) - s.saturating_add(1).min(1 << bits)
    }

    /// Goes past the symbol that covers the parts `low..high` out of `total`.
    #[inline]
    pub fn take(&mut self, low: u32, high: u32, total: u32) {
        let s = self.step.wrapping_mul(total - high);
        self.value = self.value.wrapping_sub(s);
        self.range = if low > 0 {
            self.step.wrapping_mul(high - low)
        } else {
            self.range - s
        };
        self.widen();
    }

    /// One bit that is set once in `1 << log` times.
    #[inline]
    pub fn bit(&mut self, log: u32) -> bool {
        let s = self.range >> log;
        let set = self.value < s;
        if set {
            self.range = s;
        } else {
            self.value -= s;
            self.range -= s;
        }
        self.widen();
        set
    }

    /// A symbol from a falling table of what is left of `1 << bits` after each symbol. The table ends with 0.
    #[inline]
    pub fn symbol<T: Copy + Into<u32>>(&mut self, table: &[T], bits: u32) -> usize {
        let step = self.range >> bits;
        let mut above = self.range;
        for (i, &left) in table.iter().enumerate() {
            let below = step * left.into();
            if self.value >= below {
                self.value -= below;
                self.range = above - below;
                self.widen();
                return i;
            }
            above = below;
        }
        unreachable!("the table ends with 0")
    }

    /// A number below `count`, all equally likely. `count` is at least 2.
    pub fn number(&mut self, count: u32) -> u32 {
        let largest = count - 1;
        let bits = 32 - largest.leading_zeros();
        if bits <= 8 {
            let s = self.look(count);
            self.take(s, s + 1, count);
            return s;
        }
        let plain = bits - 8;
        let total = (largest >> plain) + 1;
        let s = self.look(total);
        self.take(s, s + 1, total);
        let n = s << plain | self.plain_bits(plain);
        if n > largest {
            self.impossible = true;
        }
        n.min(largest)
    }

    /// Up to 25 bits as they are, from the end of the data.
    #[inline]
    pub fn plain_bits(&mut self, n: u32) -> u32 {
        while self.window_bits < n {
            let byte = if self.from_end < self.front.len() {
                self.from_end += 1;
                self.front[self.front.len() - self.from_end]
            } else {
                0
            };
            self.window |= u64::from(byte) << self.window_bits;
            self.window_bits += 8;
        }
        let bits = self.window & ((1 << n) - 1);
        self.window >>= n;
        self.window_bits -= n;
        self.total += n as i32;
        bits as u32
    }

    /// Bits used so far, rounded up.
    #[inline]
    pub fn tell(&self) -> i32 {
        self.total - (32 - self.range.leading_zeros()) as i32
    }

    /// Eighths of bits used so far, rounded up.
    #[inline]
    pub fn tell_eighths(&self) -> i32 {
        const LIMITS: [u32; 8] = [35733, 38967, 42495, 46340, 50535, 55109, 60097, 65535];
        let log = 32 - self.range.leading_zeros();
        let r = self.range >> (log - 16);
        let mut eighths = (r >> 12) - 8;
        eighths += u32::from(r > LIMITS[eighths as usize]);
        self.total * 8 - (log * 8 + eighths) as i32
    }

    /// The final range is what the official test files give as a check value.
    pub fn range(&self) -> u32 {
        self.range
    }

    /// Whether a number was out of its bounds, which only damaged data can cause.
    pub fn impossible(&self) -> bool {
        self.impossible
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 500 symbols of all kinds in random order, written by the encoder of libopus 1.6.1. The numbers at the end come from
    /// its decoder.
    #[test]
    fn reads_what_libopus_wrote() {
        let data = include_bytes!("../../tests/fixtures/opus/range.bin");
        let mut d = RangeDecoder::new(data);
        let mut state = 1u32;
        let mut next = |n: u32| {
            state = state.wrapping_mul(1_103_515_245).wrapping_add(12345);
            (state >> 16) % n
        };
        let (mut values, mut places) = (0u32, 0u32);
        for _ in 0..500 {
            let value = match next(4) {
                0 => {
                    next(6);
                    d.symbol(&[200u8, 120, 90, 7, 2, 0], 8) as u32
                }
                1 => {
                    let log = 1 + next(12);
                    next(9);
                    d.bit(log).into()
                }
                2 => {
                    let count = 2 + next(32000) * (1 + next(900));
                    next(1);
                    next(1);
                    d.number(count)
                }
                _ => {
                    let bits = 1 + next(16);
                    next(1);
                    d.plain_bits(bits)
                }
            };
            values = values.wrapping_mul(31).wrapping_add(value);
            places = places
                .wrapping_mul(31)
                .wrapping_add(d.tell_eighths() as u32);
        }
        assert_eq!((d.tell(), d.range()), (4338, 32_591_311));
        assert_eq!((values, places), (3_064_432_016, 2_121_236_372));
        assert!(!d.impossible());
    }

    #[test]
    fn reads_zeros_past_the_end() {
        for data in [&[][..], &[255], &[1, 2, 3]] {
            let mut d = RangeDecoder::new(data);
            for i in 0..2000 {
                d.symbol(&[128u8, 0], 8);
                d.number(100_000);
                d.plain_bits(i % 26);
                let s = d.look_bits(15);
                d.take(s, s + 1, 1 << 15);
            }
            assert!(d.tell() > 8 * data.len() as i32);
        }
    }
}

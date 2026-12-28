// SPDX-License-Identifier: MPL-2.0
use super::{Region, take};

struct Bits<'a> {
    data: &'a [u8],
    at: usize,
}

impl Bits<'_> {
    fn get(&mut self, n: usize) -> Option<u8> {
        let byte = self.at / 8;
        let pair = u16::from_be_bytes([
            *self.data.get(byte)?,
            self.data.get(byte + 1).copied().unwrap_or(0),
        ]);
        self.at += n;
        (self.at <= self.data.len() * 8)
            .then(|| (pair >> (16 - (self.at - n) % 8 - n)) as u8 & (255 >> (8 - n)))
    }

    // Tables 22 to 26. A zero length ends the string, not necessarily the line.
    fn run(&mut self, bits: usize) -> Option<(usize, u8)> {
        let c = self.get(bits)?;
        if c != 0 {
            return Some((1, c));
        }
        let (n, colour) = match bits {
            2 if self.get(1)? != 0 => (3 + usize::from(self.get(3)?), self.get(2)?),
            2 if self.get(1)? != 0 => (1, 0),
            2 => match self.get(2)? {
                0 => (0, 0),
                1 => (2, 0),
                2 => (12 + usize::from(self.get(4)?), self.get(2)?),
                _ => (29 + usize::from(self.get(8)?), self.get(2)?),
            },
            4 if self.get(1)? == 0 => match self.get(3)? {
                0 => (0, 0),
                n => (2 + usize::from(n), 0),
            },
            4 if self.get(1)? == 0 => (4 + usize::from(self.get(2)?), self.get(4)?),
            4 => match self.get(2)? {
                0 => (1, 0),
                1 => (2, 0),
                2 => (9 + usize::from(self.get(4)?), self.get(4)?),
                _ => (25 + usize::from(self.get(8)?), self.get(4)?),
            },
            _ => {
                let coloured = self.get(1)? != 0;
                (
                    usize::from(self.get(7)?),
                    if coloured { self.get(8)? } else { 0 },
                )
            }
        };
        Some((n, colour))
    }
}

impl Region {
    pub(super) fn field(
        &mut self,
        mut data: &[u8],
        left: usize,
        mut y: usize,
        holes: bool,
        room: &mut usize,
    ) -> Option<()> {
        // DVB-D05: start each field with tables 39 to 41.
        let mut to_four = [0, 7, 8, 15];
        let mut to_eight = [0, 119, 136, 255];
        let mut wide = std::array::from_fn::<_, 16, _>(|i| i as u8 * 17);
        let mut x = left;
        while y < self.height
            && let Some(kind) = data.split_off_first()
        {
            match kind {
                0x10..=0x12 => {
                    let bits = 2usize << (kind - 0x10);
                    if bits > usize::from(self.depth) {
                        return None;
                    }
                    let mut stream = Bits { data, at: 0 };
                    loop {
                        let (length, code) = stream.run(bits)?;
                        if length == 0 {
                            break;
                        }
                        let index = usize::from(code);
                        let colour = match (bits, self.depth) {
                            (2, 4) => to_four[index],
                            (2, 8) => to_eight[index],
                            (4, 8) => wide[index],
                            _ => code,
                        };
                        let end = (x + length).min(self.width);
                        if x < end && !(holes && colour == 1) {
                            *room = room.checked_sub(end - x)?;
                            let row = y * self.width;
                            self.indices[row + x..row + end].fill(colour);
                        }
                        x = end;
                    }
                    data = &data[stream.at.div_ceil(8)..];
                }
                0x20 => {
                    let [a, b] = take(&mut data)?;
                    to_four = [a >> 4, a & 15, b >> 4, b & 15];
                }
                0x21 => to_eight = take(&mut data)?,
                0x22 => wide = take(&mut data)?,
                0xf0 => {
                    y += 2;
                    x = left;
                }
                _ => return None,
            }
        }
        Some(())
    }
}

// SPDX-License-Identifier: MPL-2.0 AND BSD-3-Clause
//
// Translated to Rust and modified from libopus 1.6.1 (src/opus.c, src/opus_decoder.c).
// Copyright (c) 2010-2011 Xiph.Org Foundation, Skype Limited
// Copyright (c) 2024 Arm Limited
// Written by Jean-Marc Valin and Koen Vos
// Licensed under the BSD licence in LICENSES/BSD-3-Clause-Opus.txt.

//! The first byte of a packet and how its frames are packed.

/// The longest packet, 120 ms.
pub(super) const LONGEST: usize = 5760;
/// At 2.5 ms each.
const MOST_FRAMES: usize = 48;
/// The largest frame, in bytes.
const MOST_BYTES: usize = 1275;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Mode {
    /// Speech at 8000, 12000 or 16000 Hz.
    Silk(u32),
    /// SILK up to 8 kHz and CELT above.
    Hybrid,
    Celt,
}

/// What the first byte says about all frames of a packet.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) struct Kind {
    pub mode: Mode,
    /// The end of the CELT bands.
    pub bands: usize,
    /// Samples per frame and channel, 2.5 to 60 ms.
    pub size: usize,
    /// 1 or 2.
    pub channels: usize,
}
impl Kind {
    fn new(byte: u8) -> Self {
        let (width, length) = (usize::from(byte >> 5 & 3), byte >> 3 & 3);
        let (mode, bands, size) = if byte & 0x80 != 0 {
            (Mode::Celt, [13, 17, 19, 21][width], 120 << length)
        } else if width == 3 {
            let bands = if byte & 0x10 != 0 { 21 } else { 19 };
            (Mode::Hybrid, bands, 480 << (length & 1))
        } else {
            let mode = Mode::Silk([8000, 12000, 16000][width]);
            (
                mode,
                [13, 17, 17][width],
                [480, 960, 1920, 2880][usize::from(length)],
            )
        };
        Self {
            mode,
            bands,
            size,
            channels: 1 + usize::from(byte >> 2 & 1),
        }
    }
}

pub(super) struct Packet<'a> {
    pub kind: Kind,
    sizes: [u16; MOST_FRAMES],
    count: usize,
    data: &'a [u8],
}
impl<'a> Packet<'a> {
    /// Also returns what comes after the packet. That is always empty unless it is `delimited`, as all but the last one are
    /// if there are several streams.
    pub fn read(mut data: &'a [u8], delimited: bool) -> Option<(Self, &'a [u8])> {
        let first = byte(&mut data)?;
        let kind = Kind::new(first);
        let mut padding = 0;
        let (count, same_size) = match first & 3 {
            0 => (1, true),
            1 => (2, true),
            2 => (2, false),
            _ => {
                let b = byte(&mut data)?;
                if b & 0x40 != 0 {
                    while {
                        let n = byte(&mut data)?;
                        padding += usize::from(n.min(254));
                        n == 255
                    } {}
                }
                (usize::from(b & 63), b & 0x80 == 0)
            }
        };
        if count == 0 || count * kind.size > LONGEST {
            return None;
        }
        let mut sizes = [0; MOST_FRAMES];
        let sizes_read = &mut sizes[..count];
        let (last, others) = sizes_read.split_last_mut()?;
        if !same_size {
            for size in &mut *others {
                *size = read_size(&mut data)?;
            }
        }
        if delimited {
            *last = read_size(&mut data)?;
        } else {
            let left = data.len().checked_sub(padding)?;
            let size = if same_size {
                left.is_multiple_of(count).then_some(left / count)?
            } else {
                left.checked_sub(others.iter().copied().map(usize::from).sum())?
            };
            *last = u16::try_from(size).ok().filter(|_| size <= MOST_BYTES)?;
        }
        if same_size {
            others.fill(*last);
        }
        let used = sizes.iter().copied().map(usize::from).sum();
        let (data, rest) = data.split_at_checked(used)?;
        let packet = Self {
            kind,
            sizes,
            count,
            data,
        };
        Some((packet, rest.get(padding..)?))
    }

    /// Samples per channel.
    pub fn samples(&self) -> usize {
        self.count * self.kind.size
    }

    pub fn frames(&self) -> impl Iterator<Item = &'a [u8]> {
        let mut data = self.data;
        self.sizes[..self.count].iter().map(move |&size| {
            let (frame, rest) = data.split_at(size.into());
            data = rest;
            frame
        })
    }
}

fn byte(data: &mut &[u8]) -> Option<u8> {
    data.split_off_first().copied()
}

/// One or two bytes, for up to 1275.
fn read_size(data: &mut &[u8]) -> Option<u16> {
    let first = u16::from(byte(data)?);
    if first < 252 {
        return Some(first);
    }
    Some(first + 4 * u16::from(byte(data)?))
}

// SPDX-License-Identifier: MPL-2.0
//! Line 21 captions carried in video packets.
use huitzil_core::{Packet, Track};

mod find;
#[cfg(test)]
mod tests;

/// One of the four caption channels of CEA-608.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CaptionChannel {
    Cc1,
    Cc2,
    Cc3,
    Cc4,
}

/// The caption channels that this video packet has commands for. Channels can repeat.
pub fn caption_channels(track: &Track, packet: &Packet) -> impl Iterator<Item = CaptionChannel> {
    use CaptionChannel::*;
    find::pairs(
        track.codec.codec,
        track.codec.nal_format,
        packet.data.as_slice(),
    )
    .filter_map(|(field, [a, b])| {
        // CC-D03: a text service can send addresses and letters too.
        let (a, b) = (odd(a)?, odd(b)?);
        let misc = a & !8;
        if (misc == 0x14 || field == 1 && misc == 0x15)
            && matches!(b, 0x20 | 0x25..=0x27 | 0x29 | 0x2f)
        {
            Some([[Cc1, Cc2], [Cc3, Cc4]][field as usize][(a >> 3 & 1) as usize])
        } else {
            None
        }
    })
}

fn odd(byte: u8) -> Option<u8> {
    (byte.count_ones() % 2 == 1).then_some(byte & 127)
}

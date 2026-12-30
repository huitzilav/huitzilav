// SPDX-License-Identifier: MPL-2.0
use crate::colour::{Rgba, from_ycbcr, premultiply};
use std::sync::LazyLock;

pub(super) static DEFAULT: LazyLock<Clut> = LazyLock::new(|| Clut {
    two: [[0; 4], [255; 4], [0, 0, 0, 255], [128, 128, 128, 255]],
    four: std::array::from_fn(|i| match i {
        0 => [0; 4],
        1..=7 => rgb(i, 0, 255, 0, 255),
        _ => rgb(i, 0, 128, 0, 255),
    }),
    eight: std::array::from_fn(|i| match i {
        0 => [0; 4],
        1..=7 => rgb(i, 0, 255, 0, 64),
        _ => match i & 0x88 {
            0 => rgb(i, 0, 85, 170, 255),
            8 => rgb(i, 0, 85, 170, 128),
            128 => rgb(i, 128, 42, 85, 255),
            _ => rgb(i, 0, 43, 85, 255),
        },
    }),
});

// Tables 36 and 37. Bits 0..2 and 4..6 each give one contribution per channel.
fn rgb(i: usize, base: u8, low: u8, high: u8, alpha: u8) -> Rgba {
    let [r, g, b] = [1, 2, 4].map(|mask: usize| {
        base + low * u8::from(i & mask != 0) + high * u8::from(i & (mask << 4) != 0)
    });
    premultiply([r, g, b, alpha])
}

#[derive(Clone)]
pub(super) struct Clut {
    two: [Rgba; 4],
    four: [Rgba; 16],
    eight: [Rgba; 256],
}

impl Clut {
    pub fn colours(&self, depth: u8) -> &[Rgba] {
        match depth {
            2 => &self.two,
            4 => &self.four,
            _ => &self.eight,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) -> Option<()> {
        while !data.is_empty() {
            let Some([i, flags]) = super::take::<2>(&mut data) else {
                break;
            };
            let Some([y, cr, cb, t]) = (if flags & 1 != 0 {
                super::take::<4>(&mut data)
            } else {
                super::take::<2>(&mut data)
                    .map(|[a, b]| [a & 0xfc, a << 6 | (b >> 2 & 0x30), b << 2 & 0xf0, b << 6])
            }) else {
                break;
            };
            // DVB-D04: full transparency is at 256, or signalled separately with Y=0.
            let alpha = if y == 0 {
                0
            } else {
                (((256 - u32::from(t)) * 255 + 128) >> 8) as u8
            };
            let colour = from_ycbcr(y, cb, cr, alpha, false);
            for (flag, entries) in [
                (0x80, &mut self.two[..]),
                (0x40, &mut self.four[..]),
                (0x20, &mut self.eight[..]),
            ] {
                if flags & flag != 0
                    && let Some(entry) = entries.get_mut(usize::from(i))
                {
                    *entry = colour;
                }
            }
        }
        Some(())
    }
}

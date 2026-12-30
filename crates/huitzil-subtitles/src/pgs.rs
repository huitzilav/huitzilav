// SPDX-License-Identifier: MPL-2.0
//! Subtitles of Blu-ray discs. There is no free specification, docs/provenance.md lists where each fact comes from.
use crate::{
    Error, Format, Image, Page, Waiting,
    colour::{self, Rgba},
};
use huitzil_core::SideData;
use std::collections::HashMap;

const PALETTE: u8 = 0x14;
const OBJECT: u8 = 0x15;
const COMPOSITION: u8 = 0x16;
const WINDOW: u8 = 0x17;
const END: u8 = 0x80;
const EPOCH_START: u8 = 0x80;
const ACQUISITION_POINT: u8 = 0x40;
const FIRST: u8 = 0x80;
const LAST: u8 = 0x40;
const CROPPED: u8 = 0x80;
const FORCED: u8 = 0x40;
// PGS-D06
const MAX_OBJECT_BYTES: usize = 16 << 20;
const MAX_PIXELS: usize = 2 * 3840 * 2160;
// Cap retained scratch buffer at 1 MiB (256 Ki pixels) so a one-off 4K canvas isn't kept forever.
const MAX_SCRATCH_PIXELS: usize = 256 * 1024;

struct Object {
    width: u16,
    height: u16,
    runs: Vec<u8>,
}
#[derive(Clone, Copy)]
struct Crop {
    x: u16,
    y: u16,
    width: u16,
    height: u16,
}
#[derive(Clone, Copy)]
struct WindowRect {
    x: u16,
    y: u16,
    width: u16,
    height: u16,
}
struct Placed {
    object: u16,
    window: u8,
    x: u16,
    y: u16,
    crop: Option<Crop>,
    forced: bool,
}

#[derive(Default)]
pub struct Pgs {
    canvas: (u16, u16),
    palette: u8,
    placed: Vec<Placed>,
    windows: HashMap<u8, WindowRect>,
    /// Y, Cr, Cb and alpha.
    palettes: HashMap<u8, Box<[[u8; 4]; 256]>>,
    objects: HashMap<u16, Object>,
    /// The object whose parts are still coming.
    open: Option<(u16, Object)>,
    bytes: usize,
    scratch: Vec<Rgba>,
    pq_palette: bool,
}

fn u16_at(d: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(*d.get(at..)?.first_chunk()?))
}

/// The segments up to the first one that is cut off.
fn segments(mut d: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    std::iter::from_fn(move || {
        let body = d.get(3..3 + usize::from(u16_at(d, 1)?))?;
        let kind = d[0];
        d = &d[3 + body.len()..];
        Some((kind, body))
    })
}

impl Pgs {
    fn composition(&mut self, d: &[u8]) -> Option<()> {
        let &[_, _, _, _, _, _, _, state, _, palette, count, ref rest @ ..] = d else {
            return None;
        };
        // PGS-D02
        if state == EPOCH_START {
            let scratch = std::mem::take(&mut self.scratch);
            let pq_palette = self.pq_palette;
            *self = Self::default();
            self.scratch = scratch;
            self.pq_palette = pq_palette;
        }
        self.canvas = (u16_at(d, 0)?, u16_at(d, 2)?);
        self.palette = palette;
        self.placed.clear();
        let mut d = rest;
        for _ in 0..count {
            let flags = *d.get(3)?;
            let cropped = flags & CROPPED != 0;
            // PGS-D03
            let crop = if cropped {
                let width = u16_at(d, 12)?;
                let height = u16_at(d, 14)?;
                (width > 0 && height > 0).then_some(Crop {
                    x: u16_at(d, 8)?,
                    y: u16_at(d, 10)?,
                    width,
                    height,
                })
            } else {
                None
            };
            self.placed.push(Placed {
                object: u16_at(d, 0)?,
                window: *d.get(2)?,
                x: u16_at(d, 4)?,
                y: u16_at(d, 6)?,
                crop,
                forced: flags & FORCED != 0,
            });
            d = &d[if cropped { 16 } else { 8 }..];
        }
        Some(())
    }

    fn window(&mut self, d: &[u8]) -> Option<()> {
        let (&count, mut rest) = d.split_first()?;
        for _ in 0..count {
            let chunk = rest.get(..9)?;
            let id = chunk[0];
            self.windows.insert(
                id,
                WindowRect {
                    x: u16_at(chunk, 1)?,
                    y: u16_at(chunk, 3)?,
                    width: u16_at(chunk, 5)?,
                    height: u16_at(chunk, 7)?,
                },
            );
            rest = &rest[9..];
        }
        Some(())
    }

    fn palette(&mut self, d: &[u8]) -> Option<()> {
        let &[id, _, ref entries @ ..] = d else {
            return None;
        };
        // PGS-D04: entries that aren't there stay as they were, transparent at first.
        let palette = self
            .palettes
            .entry(id)
            .or_insert_with(|| Box::new([[0; 4]; 256]));
        for &[i, y, cr, cb, a] in entries.as_chunks().0 {
            palette[usize::from(i)] = [y, cr, cb, a];
        }
        Some(())
    }

    fn object(&mut self, d: &[u8]) -> Option<()> {
        let id = u16_at(d, 0)?;
        let part = *d.get(3)?;
        // PGS-D05
        let (id, mut object, data) = if part & FIRST != 0 {
            let object = Object {
                width: u16_at(d, 7)?,
                height: u16_at(d, 9)?,
                runs: vec![],
            };
            (id, object, &d[11..])
        } else {
            let (open, object) = self.open.take()?;
            (open == id).then_some(())?;
            (id, object, &d[4..])
        };
        let old = self.objects.get(&id).map_or(0, |o| o.runs.len());
        if self.bytes - old + object.runs.len() + data.len() > MAX_OBJECT_BYTES {
            return None;
        }
        object.runs.extend_from_slice(data);
        if part & LAST != 0 {
            self.bytes = self.bytes - old + object.runs.len();
            self.objects.insert(id, object);
        } else {
            self.open = Some((id, object));
        }
        Some(())
    }

    fn image(
        &self,
        placed: &Placed,
        colours: &[Rgba; 256],
        room: &mut usize,
        scratch: &mut Vec<Rgba>,
    ) -> Option<Image> {
        let object = self.objects.get(&placed.object)?;
        let (w, h) = (usize::from(object.width), usize::from(object.height));
        let (left, top, right, bottom) = placed.crop.map_or((0, 0, w, h), |c| {
            let (x, y) = (usize::from(c.x), usize::from(c.y));
            (
                x.min(w),
                y.min(h),
                (x + usize::from(c.width)).min(w),
                (y + usize::from(c.height)).min(h),
            )
        });
        let (mut left, mut top, mut right, mut bottom) = (left, top, right, bottom);
        let (mut dst_x, mut dst_y) = (usize::from(placed.x), usize::from(placed.y));
        if let Some(win) = self.windows.get(&placed.window)
            && win.width > 0
            && win.height > 0
        {
            let (wx0, wy0) = (usize::from(win.x), usize::from(win.y));
            let (wx1, wy1) = (wx0 + usize::from(win.width), wy0 + usize::from(win.height));
            let obj_w = right - left;
            let obj_h = bottom - top;
            let cx0 = dst_x.max(wx0);
            let cy0 = dst_y.max(wy0);
            let cx1 = (dst_x + obj_w).min(wx1);
            let cy1 = (dst_y + obj_h).min(wy1);
            if cx1 <= cx0 || cy1 <= cy0 {
                return None;
            }
            left += cx0 - dst_x;
            top += cy0 - dst_y;
            right = left + (cx1 - cx0);
            bottom = top + (cy1 - cy0);
            dst_x = cx0;
            dst_y = cy0;
        }
        let (width, height) = (right - left, bottom - top);
        let size = width * height;
        *room = room.checked_sub(size).filter(|_| size > 0)?;
        scratch.clear();
        scratch.resize(size, [0; 4]);
        let mut runs = object.runs.as_slice();
        for y in 0..bottom {
            let row = y
                .checked_sub(top)
                .map(|y| &mut scratch[y * width..][..width]);
            line(&mut runs, w, left, right, colours, row);
        }
        Image::trimmed_slice(dst_x as i32, dst_y as i32, width, scratch, placed.forced)
    }
}

/// Reads one line of an object and writes its columns from left to right into row.
fn line(
    runs: &mut &[u8],
    width: usize,
    left: usize,
    right: usize,
    colours: &[Rgba; 256],
    mut row: Option<&mut [Rgba]>,
) {
    let mut x = 0;
    // PGS-D07: a line ends with its mark. What is missing stays transparent, what is too much is left out.
    loop {
        let (length, colour) = match **runs {
            [0, 0, ..] | [0] | [] => {
                *runs = runs.get(2..).unwrap_or_default();
                return;
            }
            [0, n @ 0x01..0x40, ..] => {
                *runs = &runs[2..];
                (n.into(), 0)
            }
            [0, n @ 0x40..0x80, m, ..] => {
                *runs = &runs[3..];
                (usize::from(n & 0x3f) << 8 | usize::from(m), 0)
            }
            [0, n @ 0x80..0xc0, c, ..] => {
                *runs = &runs[3..];
                (usize::from(n & 0x3f), c)
            }
            [0, n @ 0xc0..=0xff, m, c, ..] => {
                *runs = &runs[4..];
                (usize::from(n & 0x3f) << 8 | usize::from(m), c)
            }
            [0, ..] => {
                *runs = &[];
                return;
            }
            [c, ..] => {
                *runs = &runs[1..];
                (1, c)
            }
        };
        let end = (x + length).min(width);
        if let Some(row) = &mut row {
            let (from, to) = (x.clamp(left, right), end.clamp(left, right));
            let colour = colours[usize::from(colour)];
            if colour[3] != 0 {
                row[from - left..to - left].fill(colour);
            }
        }
        x = end;
    }
}

impl Format for Pgs {
    fn read(&mut self, mut d: &[u8], _: &[SideData], _: i64, _: Option<i64>) -> Result<(), Error> {
        // PGS-D01
        let mut saw_end = false;
        while !d.is_empty() {
            let Some((kind, body)) =
                u16_at(d, 1).and_then(|n| Some((d[0], d.get(3..3 + usize::from(n))?)))
            else {
                if saw_end {
                    break;
                }
                return Err(Error::Damaged);
            };
            match kind {
                PALETTE => self.palette(body),
                OBJECT => self.object(body),
                COMPOSITION => self.composition(body),
                WINDOW => self.window(body),
                END => {
                    saw_end = true;
                    Some(())
                }
                _ => Some(()),
            }
            .ok_or(Error::Damaged)?;
            d = &d[3 + body.len()..];
        }
        Ok(())
    }

    fn show(&mut self, _: i64, _: (u32, u32)) -> Result<Page, Error> {
        let hd = self.canvas.1 > 576;
        let mut room = MAX_PIXELS;
        let mut images = vec![];
        if !self.placed.is_empty()
            && let Some(palette) = self.palettes.get(&self.palette)
        {
            let colours = if self.pq_palette {
                palette.map(|[y, cr, cb, a]| colour::from_ycbcr_pq(y, cb, cr, a))
            } else {
                palette.map(|[y, cr, cb, a]| colour::from_ycbcr(y, cb, cr, a, hd))
            };
            let mut scratch = std::mem::take(&mut self.scratch);
            // PGS-D08
            for p in &self.placed {
                if let Some(img) = self.image(p, &colours, &mut room, &mut scratch) {
                    images.push(img);
                }
            }
            if scratch.capacity() <= MAX_SCRATCH_PIXELS {
                self.scratch = scratch;
            }
        }
        Ok(Page {
            canvas: (self.canvas.0.into(), self.canvas.1.into()),
            images,
            ..Page::default()
        })
    }

    // PGS-D09
    fn stands_alone(&self, packet: &Waiting, _: Option<&Waiting>) -> bool {
        let &[
            COMPOSITION,
            _,
            _,
            _,
            _,
            _,
            _,
            _,
            _,
            _,
            state,
            _,
            _,
            count,
            ..,
        ] = &packet.data[..]
        else {
            return false;
        };
        state == EPOCH_START
            || state == ACQUISITION_POINT
                && (count == 0
                    || [PALETTE, OBJECT]
                        .iter()
                        .all(|k| segments(&packet.data).any(|(kind, _)| kind == *k)))
    }

    fn reset(&mut self) {
        let pq_palette = self.pq_palette;
        *self = Self::default();
        self.pq_palette = pq_palette;
    }

    fn set_pq_palette(&mut self, pq: bool) {
        self.pq_palette = pq;
    }
}

#[cfg(test)]
#[path = "pgs_tests.rs"]
mod tests;

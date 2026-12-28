// SPDX-License-Identifier: MPL-2.0
//! DVB bitmap subtitles, ETSI EN 300 743 V1.6.1.
use crate::{Error, Format, Image, Page, Pixels};
use clut::{Clut, DEFAULT};
use huitzil_core::SideData;
use std::{collections::HashMap, sync::Arc};

mod clut;
mod pixels;
#[cfg(test)]
mod tests;

// DVB-D06. Allow the 320 KiB pixel buffer even at two bits per pixel.
const MAX_PIXELS: usize = 320 * 1024 * 4;
const MAX_PLACEMENTS: usize = 4096;
const MAX_SEGMENTS: usize = 4096;
const MAX_PACKET: usize = 2 << 20;
const MAX_FIELD_BYTES: usize = 2 << 20;
const MAX_WRITES: usize = MAX_PIXELS * 4;

fn take<const N: usize>(data: &mut &[u8]) -> Option<[u8; N]> {
    data.split_off(..N)?.try_into().ok()
}

fn word(data: &mut &[u8]) -> Option<u16> {
    Some(u16::from_be_bytes(take(data)?))
}

struct Region {
    width: usize,
    height: usize,
    depth: u8,
    clut: u8,
    indices: Vec<u8>,
    dirty: bool,
    pixels: Arc<Vec<u8>>,
}

impl Region {
    fn image(&mut self, x: i32, y: i32, family: &Clut) -> Image {
        // DVB-D07. A repeated acquisition point or a change to an unused colour
        // can leave every displayed pixel the same.
        if self.dirty {
            let colours = family.colours(self.depth);
            let mut bytes = vec![0; self.indices.len() * 4];
            for (pixel, &index) in bytes.as_chunks_mut::<4>().0.iter_mut().zip(&self.indices) {
                *pixel = colours[usize::from(index)];
            }
            if *self.pixels != bytes {
                self.pixels = Arc::new(bytes);
            }
            self.dirty = false;
        }
        Image {
            x,
            y,
            width: self.width as u32,
            height: self.height as u32,
            pixels: Pixels::Rgba(self.pixels.clone()),
            forced: false,
        }
    }
}

struct Placement {
    region: u8,
    x: usize,
    y: usize,
}

#[derive(Default)]
pub struct Dvb {
    pages: Option<(u16, u16)>,
    canvas: (u32, u32),
    offset: (i32, i32),
    timeout: u8,
    until: Option<i64>,
    visible: Vec<(u8, u16, u16)>,
    regions: HashMap<u8, Region>,
    allocated: usize,
    cluts: HashMap<u8, Box<Clut>>,
    placements: HashMap<u16, Vec<Placement>>,
    count: usize,
    pts: Option<i64>,
}

impl Dvb {
    pub fn new(mut settings: &[u8]) -> Self {
        // DVB-D01. The optional fifth byte describes the service type.
        let pages = word(&mut settings).zip(word(&mut settings));
        Self {
            pages,
            canvas: (720, 576),
            ..Self::default()
        }
    }

    fn display(&mut self, mut d: &[u8]) -> Option<()> {
        let flags = *d.split_off_first()?;
        let width = u32::from(word(&mut d)?) + 1;
        let height = u32::from(word(&mut d)?) + 1;
        if width > 4096 || height > 4096 {
            return None;
        }
        self.offset = if flags & 8 != 0 {
            let left = word(&mut d)?;
            let right = word(&mut d)?;
            let top = word(&mut d)?;
            let bottom = word(&mut d)?;
            if left > right
                || top > bottom
                || u32::from(right) >= width
                || u32::from(bottom) >= height
            {
                return None;
            }
            (left.into(), top.into())
        } else {
            (0, 0)
        };
        self.canvas = (width, height);
        Some(())
    }

    fn composition(&mut self, mut d: &[u8]) -> Option<()> {
        let [timeout, flags] = take(&mut d)?;
        self.timeout = timeout;
        // DVB-D02. Only a mode change ends the epoch. The display definition
        // for the new epoch may already have arrived before this segment.
        if flags >> 2 & 3 == 2 {
            self.regions.clear();
            self.allocated = 0;
            self.cluts.clear();
        }
        self.end_set();
        self.visible.clear();
        while !d.is_empty() {
            let [id, _] = take(&mut d)?;
            self.visible.push((id, word(&mut d)?, word(&mut d)?));
        }
        Some(())
    }

    fn region(&mut self, mut d: &[u8], room: &mut usize) -> Option<()> {
        let [id, flags] = take(&mut d)?;
        let width = usize::from(word(&mut d)?);
        let height = usize::from(word(&mut d)?);
        let [format, clut, eight, small] = take(&mut d)?;
        let (depth, background) = match format >> 2 & 7 {
            1 => (2, small >> 2 & 3),
            2 => (4, small >> 4),
            3 => (8, eight),
            _ => return None,
        };
        if width > self.canvas.0 as usize || height > self.canvas.1 as usize {
            return None;
        }
        let size = width * height;
        let old = self.regions.get(&id);
        let allocated = self.allocated - old.map_or(0, |r| r.indices.len());
        if size == 0 || size > MAX_PIXELS - allocated {
            return None;
        }
        if old.is_none_or(|r| (r.width, r.height, r.depth) != (width, height, depth)) {
            *room = room.checked_sub(size)?;
            self.allocated = allocated + size;
            self.regions.insert(
                id,
                Region {
                    width,
                    height,
                    depth,
                    clut,
                    indices: vec![background; size],
                    dirty: true,
                    pixels: Arc::default(),
                },
            );
        } else {
            let region = self.regions.get_mut(&id)?;
            if flags & 8 != 0 {
                *room = room.checked_sub(size)?;
                region.indices.fill(background);
                region.dirty = true;
            }
            region.dirty |= region.clut != clut;
            region.clut = clut;
        }
        self.objects(id, width, height, d)
    }

    fn objects(&mut self, id: u8, width: usize, height: usize, mut d: &[u8]) -> Option<()> {
        while !d.is_empty() {
            let object = word(&mut d)?;
            let flags = word(&mut d)?;
            let x = usize::from(flags & 4095);
            let y = usize::from(word(&mut d)? & 4095);
            if matches!(flags >> 14, 1 | 2) {
                take::<2>(&mut d)?;
            }
            if flags >> 12 == 0 && x < width && y < height {
                if self.count == MAX_PLACEMENTS {
                    return None;
                }
                self.placements
                    .entry(object)
                    .or_default()
                    .push(Placement { region: id, x, y });
                self.count += 1;
            }
        }
        Some(())
    }

    fn object(&mut self, mut d: &[u8], bytes: &mut usize, room: &mut usize) -> Option<()> {
        let object = word(&mut d)?;
        let flags = *d.split_off_first()?;
        if flags & 12 != 0 {
            return Some(());
        }
        let a = usize::from(word(&mut d)?);
        let b = usize::from(word(&mut d)?);
        let top = d.split_off(..a)?;
        let bottom = if b == 0 { top } else { d.get(..b)? };
        if let Some(places) = self.placements.remove(&object) {
            for p in places {
                *bytes = bytes.checked_sub(top.len() + bottom.len())?;
                let region = self.regions.get_mut(&p.region)?;
                region.dirty = true;
                region.field(top, p.x, p.y, flags & 2 != 0, room)?;
                region.field(bottom, p.x, p.y + 1, flags & 2 != 0, room)?;
            }
        }
        Some(())
    }

    fn end_set(&mut self) {
        self.placements.clear();
        self.count = 0;
    }

    fn packet(&mut self, mut data: &[u8], start: i64) -> Option<()> {
        if data.len() > MAX_PACKET {
            return None;
        }
        let mut bytes = MAX_FIELD_BYTES;
        let mut room = MAX_WRITES;
        // DVB-D01. TS strips these two bytes, Matroska may keep them.
        if data.first() == Some(&0x20) {
            take::<2>(&mut data)?;
        }
        if self.pts != Some(start) {
            self.end_set();
            self.pts = Some(start);
        }
        let mut segments = MAX_SEGMENTS;
        // Whatever follows the end marker is padding.
        while data.first().is_some_and(|&b| b != 0xff) {
            segments = segments.checked_sub(1)?;
            let [0x0f, kind] = take(&mut data)? else {
                return None;
            };
            let page = word(&mut data)?;
            let n = usize::from(word(&mut data)?);
            let d = data.split_off(..n)?;
            if let Some((main, shared)) = self.pages
                && page != main
                && (page != shared || !matches!(kind, 0x12 | 0x13 | 0x80))
            {
                continue;
            }
            match kind {
                0x10 => self.composition(d)?,
                0x11 => self.region(d, &mut room)?,
                0x12 => {
                    let [id, _, entries @ ..] = d else {
                        return None;
                    };
                    self.cluts
                        .entry(*id)
                        .or_insert_with(|| Box::new(DEFAULT.clone()))
                        .update(entries)?;
                    for region in self.regions.values_mut().filter(|r| r.clut == *id) {
                        region.dirty = true;
                    }
                }
                0x13 => self.object(d, &mut bytes, &mut room)?,
                0x14 => self.display(d)?,
                0x80 => {
                    self.end_set();
                    continue;
                }
                _ => continue,
            }
            // DVB-D03. Even a display set without a PCS is a new page instance.
            self.until = Some(start.saturating_add(i64::from(self.timeout) * 1_000_000));
        }
        Some(())
    }
}

impl Format for Dvb {
    fn read(
        &mut self,
        data: &[u8],
        _: &[SideData],
        start: i64,
        _: Option<i64>,
    ) -> Result<(), Error> {
        self.packet(data, start).ok_or_else(|| {
            self.reset();
            Error::Damaged
        })
    }

    fn show(&mut self, time: i64, _: (u32, u32)) -> Result<Page, Error> {
        let mut page = Page {
            canvas: self.canvas,
            ..Page::default()
        };
        if self.until.is_some_and(|t| time < t) {
            page.until = self.until;
            for &(id, x, y) in &self.visible {
                if let Some(region) = self.regions.get_mut(&id) {
                    let family = self.cluts.get(&region.clut).map_or(&*DEFAULT, Box::as_ref);
                    page.images.push(region.image(
                        self.offset.0 + i32::from(x),
                        self.offset.1 + i32::from(y),
                        family,
                    ));
                }
            }
        }
        Ok(page)
    }

    fn reset(&mut self) {
        *self = Self {
            pages: self.pages,
            ..Self::new(&[])
        };
    }
}

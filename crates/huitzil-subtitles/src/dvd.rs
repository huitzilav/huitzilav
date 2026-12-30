// SPDX-License-Identifier: MPL-2.0
//! Subtitles of DVDs, also known as VobSub. The format is only known from public descriptions, see docs/provenance.md.
use crate::{Error, Format, Image, Page, colour};
use huitzil_core::SideData;

// DVD-D06
const MAX_PIXELS: usize = 1920 * 1088;
// DVD-D08
const MAX_PART_DELAY: i64 = 1_000_000;

/// Changes that a packet makes to its picture at some moment.
struct Step {
    time: i64,
    colours: Option<u16>,
    alphas: Option<u16>,
    /// First and last column, first and last line.
    area: Option<[u16; 4]>,
    /// Where the lines with even and odd numbers are.
    fields: Option<[u16; 2]>,
    shown: Option<bool>,
    forced: bool,
}

#[derive(Default)]
pub struct Dvd {
    canvas: Option<(u32, u32)>,
    palette: Option<[[u8; 3]; 16]>,
    data: Vec<u8>,
    start: i64,
    end: Option<i64>,
    /// Bytes of the packet that are still to come.
    missing: usize,
    steps: Vec<Step>,
    /// A line below 480 was seen, so the disc is a European one.
    tall: bool,
}

fn u16_at(d: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(*d.get(at..)?.first_chunk()?))
}

impl Dvd {
    /// The settings are the text of an `.idx` file, as Matroska stores it.
    pub fn new(settings: &[u8]) -> Self {
        let mut dvd = Self::default();
        // DVD-D01
        for line in String::from_utf8_lossy(settings).lines() {
            let Some((key, value)) = line.split_once(':') else {
                continue;
            };
            match key.trim() {
                "size" => {
                    dvd.canvas = value.split_once('x').and_then(|(w, h)| {
                        let size =
                            |s: &str| s.trim().parse().ok().filter(|n| (1..=4096).contains(n));
                        Some((size(w)?, size(h)?))
                    });
                }
                "palette" => {
                    let mut palette = [[0; 3]; 16];
                    let mut found = 0;
                    for (to, text) in palette.iter_mut().zip(value.split(',')) {
                        let Ok(rgb) = u32::from_str_radix(text.trim(), 16) else {
                            break;
                        };
                        let [_, r, g, b] = rgb.to_be_bytes();
                        *to = [r, g, b];
                        found += 1;
                    }
                    dvd.palette = (found == 16).then_some(palette);
                }
                _ => {}
            }
        }
        dvd
    }

    fn steps(&self) -> Option<Vec<Step>> {
        let d = &self.data;
        let mut at = usize::from(u16_at(d, 2)?);
        let mut steps = vec![];
        loop {
            // DVD-D02: units of 1024 ticks at 90 kHz.
            let delay = i64::from(u16_at(d, at)?) * 1024 * 100 / 9;
            let next = usize::from(u16_at(d, at + 2)?);
            let mut step = Step {
                time: self.start.saturating_add(delay),
                colours: None,
                alphas: None,
                area: None,
                fields: None,
                shown: None,
                forced: false,
            };
            let mut c = at + 4;
            loop {
                let command = *d.get(c)?;
                c += 1;
                match command {
                    0 | 1 => {
                        step.shown = Some(true);
                        step.forced |= command == 0;
                    }
                    2 if delay > 0 => step.shown = Some(false),
                    2 => {}
                    3 => step.colours = Some(u16_at(d, c)?),
                    4 => step.alphas = Some(u16_at(d, c)?),
                    5 => {
                        let b: [u8; 6] = *d.get(c..)?.first_chunk()?;
                        let b = b.map(u16::from);
                        step.area = Some([
                            b[0] << 4 | b[1] >> 4,
                            (b[1] & 15) << 8 | b[2],
                            b[3] << 4 | b[4] >> 4,
                            (b[4] & 15) << 8 | b[5],
                        ]);
                    }
                    6 => step.fields = Some([u16_at(d, c)?, u16_at(d, c + 2)?]),
                    // DVD-D05: new colours for parts of the picture aren't applied.
                    7 => c += usize::from(u16_at(d, c)?),
                    _ => break,
                }
                c += [0, 0, 0, 2, 2, 6, 4, 0][usize::from(command)];
            }
            steps.push(step);
            // The last one points to itself.
            if next < c {
                return Some(steps);
            }
            at = next;
        }
    }

    fn colours(&self, colours: u16, alphas: u16) -> [colour::Rgba; 4] {
        [0, 1, 2, 3].map(|i| {
            let nibble = |v: u16| usize::from(v >> (4 * i) & 15);
            // DVD-D04: background, letters, their edge, and in between.
            let [r, g, b] = self
                .palette
                .map_or([[0; 3], [0xff; 3], [0; 3], [0x80; 3]][i], |p| {
                    p[nibble(colours)]
                });
            colour::premultiply([r, g, b, nibble(alphas) as u8 * 17])
        })
    }

    /// The pixels of the area, line by line, and its width.
    fn pixels(
        &self,
        area: [u16; 4],
        fields: [u16; 2],
        colours: [colour::Rgba; 4],
    ) -> Option<(Vec<colour::Rgba>, usize)> {
        let [left, right, top, bottom] = area.map(usize::from);
        let width = (right + 1).checked_sub(left).filter(|&n| n > 0)?;
        let height = (bottom + 1).checked_sub(top).filter(|&n| n > 0)?;
        (width * height <= MAX_PIXELS).then_some(())?;
        let mut pixels = vec![[0; 4]; width * height];
        let mut fields = fields.map(|at| Nibbles {
            data: &self.data,
            at: usize::from(at) * 2,
        });
        for (y, row) in pixels.chunks_exact_mut(width).enumerate() {
            fields[y % 2].line(row, &colours);
        }
        Some((pixels, width))
    }
}

struct Nibbles<'a> {
    data: &'a [u8],
    at: usize,
}
impl Nibbles<'_> {
    fn next(&mut self) -> usize {
        // Past the end everything is zero, which fills up the line.
        let byte = self.data.get(self.at / 2).map_or(0, |&b| usize::from(b));
        let nibble = if self.at.is_multiple_of(2) {
            byte >> 4
        } else {
            byte & 15
        };
        self.at += 1;
        nibble
    }

    fn line(&mut self, row: &mut [colour::Rgba], colours: &[colour::Rgba; 4]) {
        let mut x = 0;
        while x < row.len() {
            // DVD-D03: up to four nibbles, the last two bits are the colour. A length of zero fills the line.
            let mut code = self.next();
            for least in [4, 16, 64] {
                if code >= least {
                    break;
                }
                code = code << 4 | self.next();
            }
            let end = match code >> 2 {
                0 => row.len(),
                n => (x + n).min(row.len()),
            };
            row[x..end].fill(colours[code & 3]);
            x = end;
        }
        self.at = self.at.next_multiple_of(2);
    }
}

impl Format for Dvd {
    fn read(
        &mut self,
        data: &[u8],
        _: &[SideData],
        start: i64,
        end: Option<i64>,
    ) -> Result<(), Error> {
        // DVD-D08: a long subtitle can come in several packets, and only the first one has a header.
        let continued = (1..=self.missing).contains(&data.len())
            && start.saturating_sub(self.start) <= MAX_PART_DELAY;
        self.steps.clear();
        if !continued {
            let size = u16_at(data, 0).ok_or(Error::Damaged)?;
            self.data.clear();
            self.missing = size.into();
            self.start = start;
            self.end = end;
        }
        self.data.extend_from_slice(data);
        self.missing = self.missing.saturating_sub(data.len());
        if self.missing > 0 {
            return Ok(());
        }
        self.steps = self.steps().ok_or(Error::Damaged)?;
        self.tall |= self
            .steps
            .iter()
            .any(|s| s.area.is_some_and(|[_, _, _, bottom]| bottom >= 480));
        Ok(())
    }

    fn show(&mut self, time: i64, _: (u32, u32)) -> Result<Page, Error> {
        let mut page = Page {
            canvas: self
                .canvas
                .unwrap_or((720, if self.tall { 576 } else { 480 })),
            ..Page::default()
        };
        // DVD-D07
        if self.end.is_some_and(|end| end <= time) {
            return Ok(page);
        }
        let due = self.steps.iter().take_while(|s| s.time <= time).count();
        let next = self.steps.get(due).map(|s| s.time);
        let (mut colours, mut alphas, mut area, mut fields) = (0, 0, None, None);
        let (mut shown, mut forced) = (false, false);
        for step in &self.steps[..due] {
            colours = step.colours.unwrap_or(colours);
            alphas = step.alphas.unwrap_or(alphas);
            area = step.area.or(area);
            fields = step.fields.or(fields);
            shown = step.shown.unwrap_or(shown);
            forced |= step.forced;
        }
        if shown && alphas != 0 {
            let area = area.ok_or(Error::Damaged)?;
            let (pixels, width) = fields
                .and_then(|f| self.pixels(area, f, self.colours(colours, alphas)))
                .ok_or(Error::Damaged)?;
            let (x, y) = (area[0].into(), area[2].into());
            page.images
                .extend(Image::trimmed(x, y, width, pixels, forced));
        }
        page.until = if shown || next.is_some() {
            next.into_iter().chain(self.end).min()
        } else {
            None
        };
        Ok(page)
    }

    fn reset(&mut self) {
        self.data.clear();
        self.missing = 0;
        self.steps.clear();
        self.end = None;
    }
}

#[cfg(test)]
#[path = "dvd_tests.rs"]
mod tests;

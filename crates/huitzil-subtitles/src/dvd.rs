// SPDX-License-Identifier: MPL-2.0
//! Subtitles of DVDs, also known as VobSub. The format is only known from public descriptions, see docs/provenance.md.
use crate::{Error, Format, Image, Page, Waiting, colour};
use huitzil_core::SideData;

// DVD-D06
const MAX_PIXELS: usize = 1920 * 1088;
// DVD-D08
const MAX_PART_DELAY: i64 = 1_000_000;

/// Horizontal colour/alpha override inside a `CHG_COLCON` (command `0x07`) line band.
#[derive(Clone, Copy)]
struct ColConSpan {
    start_col: u16,
    colours: u16,
    alphas: u16,
}

/// Vertical line band from a `CHG_COLCON` (command `0x07`) block (DVD karaoke / highlights).
#[derive(Clone)]
struct ColConBand {
    start_line: u16,
    end_line: u16,
    spans: Vec<ColConSpan>,
}

/// Changes that a packet makes to its picture at some moment.
struct Step {
    time: i64,
    colours: Option<u16>,
    alphas: Option<u16>,
    /// First and last column, first and last line.
    area: Option<[u16; 4]>,
    /// Where the lines with even and odd numbers are.
    fields: Option<[u16; 2]>,
    /// Per-region colour/alpha overrides (`CHG_COLCON`, command `0x07`).
    colcon: Option<Vec<ColConBand>>,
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
                colcon: None,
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
                    // Command 0x07 (CHG_COLCON): per-line/column colour & alpha overrides (karaoke).
                    7 => {
                        let size = usize::from(u16_at(d, c)?);
                        if size >= 2
                            && let Some(body) = d.get(c + 2..c + size)
                        {
                            let bands = parse_colcon(body);
                            if !bands.is_empty() {
                                step.colcon = Some(bands);
                            }
                        }
                        c += size;
                    }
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
        colcon: &[ColConBand],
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
        let mut row_palettes: Vec<(usize, [colour::Rgba; 4])> = Vec::new();
        for (y, row) in pixels.chunks_exact_mut(width).enumerate() {
            let screen_y = (top + y) as u16;
            if let Some(band) = colcon
                .iter()
                .rev()
                .find(|b| screen_y >= b.start_line && screen_y <= b.end_line)
            {
                row_palettes.clear();
                for sp in &band.spans {
                    row_palettes.push((
                        usize::from(sp.start_col),
                        self.colours(sp.colours, sp.alphas),
                    ));
                }
                fields[y % 2].line_colcon(row, left, &colours, &row_palettes);
            } else {
                fields[y % 2].line(row, &colours);
            }
        }
        Some((pixels, width))
    }
}

fn parse_colcon(mut d: &[u8]) -> Vec<ColConBand> {
    let mut bands = Vec::new();
    while let Some(head) = d.get(..4) {
        if head == [0, 0, 0, 0] {
            break;
        }
        let start_line = (u16::from(head[0] & 0x03) << 8) | u16::from(head[1]);
        let count = usize::from(head[2] >> 4);
        let end_line = (u16::from(head[2] & 0x03) << 8) | u16::from(head[3]);
        d = &d[4..];
        let need = count * 6;
        let Some(entries) = d.get(..need) else {
            break;
        };
        let mut spans = Vec::with_capacity(count);
        for chunk in entries.as_chunks::<6>().0 {
            spans.push(ColConSpan {
                start_col: u16::from_be_bytes([chunk[0], chunk[1]]),
                colours: u16::from_be_bytes([chunk[2], chunk[3]]),
                alphas: u16::from_be_bytes([chunk[4], chunk[5]]),
            });
        }
        if !spans.is_empty() {
            bands.push(ColConBand {
                start_line,
                end_line,
                spans,
            });
        }
        d = &d[need..];
    }
    bands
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

    fn line_colcon(
        &mut self,
        row: &mut [colour::Rgba],
        left: usize,
        default_colours: &[colour::Rgba; 4],
        spans: &[(usize, [colour::Rgba; 4])],
    ) {
        let mut x = 0;
        while x < row.len() {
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
            let idx = code & 3;
            for (offset, px) in row[x..end].iter_mut().enumerate() {
                let col = left + x + offset;
                let pal = spans
                    .iter()
                    .rev()
                    .find(|&&(start_col, _)| col >= start_col)
                    .map_or(default_colours, |(_, p)| p);
                *px = pal[idx];
            }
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
            page.since = self.end;
            return Ok(page);
        }
        let due = self.steps.iter().take_while(|s| s.time <= time).count();
        let next = self.steps.get(due).map(|s| s.time);
        page.since = self.steps[..due].last().map(|s| s.time);
        let (mut colours, mut alphas, mut area, mut fields) = (0, 0, None, None);
        let (mut shown, mut forced) = (false, false);
        let mut colcon: &[ColConBand] = &[];
        for step in &self.steps[..due] {
            colours = step.colours.unwrap_or(colours);
            alphas = step.alphas.unwrap_or(alphas);
            area = step.area.or(area);
            fields = step.fields.or(fields);
            if let Some(bands) = &step.colcon {
                colcon = bands.as_slice();
            }
            shown = step.shown.unwrap_or(shown);
            forced |= step.forced;
        }
        let colcon_visible = colcon.iter().any(|b| b.spans.iter().any(|s| s.alphas != 0));
        if shown && (alphas != 0 || colcon_visible) {
            let area = area.ok_or(Error::Damaged)?;
            let (pixels, width) = fields
                .and_then(|f| self.pixels(area, f, self.colours(colours, alphas), colcon))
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

    // A long gap means that this isn't the rest of the packet before.
    fn stands_alone(&self, packet: &Waiting, before: Option<&Waiting>) -> bool {
        before.is_none_or(|b| packet.start.saturating_sub(b.start) > MAX_PART_DELAY)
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

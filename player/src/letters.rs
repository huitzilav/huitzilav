// SPDX-License-Identifier: MPL-2.0
use ab_glyph::{Font, FontVec, GlyphId, ScaleFont, point};
use std::{collections::HashMap, fs, process::Command};

struct Face {
    path: String,
    index: u32,
    font: FontVec,
}

#[derive(Default)]
pub struct Fonts {
    faces: Vec<Face>,
    fallback: HashMap<char, usize>,
}

impl Fonts {
    pub fn new() -> Option<Self> {
        let mut fonts = Self::default();
        fonts.load("sans-serif")?;
        Some(fonts)
    }

    fn load(&mut self, pattern: &str) -> Option<usize> {
        let result = Command::new("fc-match")
            .args(["-f", "%{file}\n%{index}", pattern])
            .output()
            .ok()?;
        if !result.status.success() {
            return None;
        }
        let (path, index) = std::str::from_utf8(&result.stdout)
            .ok()?
            .rsplit_once('\n')?;
        let index = index.parse().ok()?;
        if let Some(i) = self
            .faces
            .iter()
            .position(|f| f.path == path && f.index == index)
        {
            return Some(i);
        }
        let font = FontVec::try_from_vec_and_index(fs::read(path).ok()?, index).ok()?;
        self.faces.push(Face {
            path: path.into(),
            index,
            font,
        });
        Some(self.faces.len() - 1)
    }

    fn face(&mut self, c: char) -> usize {
        if self.faces[0].font.glyph_id(c).0 != 0 {
            return 0;
        }
        if let Some(&i) = self.fallback.get(&c) {
            return i;
        }
        let i = self
            .faces
            .iter()
            .position(|f| f.font.glyph_id(c).0 != 0)
            .or_else(|| self.load(&format!(":charset={:x}", c as u32)))
            .unwrap_or(0);
        self.fallback.insert(c, i);
        i
    }

    fn layout(&mut self, text: &str, scale: f32, limit: f32, rows: usize) -> Vec<Line> {
        let mut lines = vec![];
        let space = self.faces[0]
            .font
            .as_scaled(scale)
            .h_advance(self.faces[0].font.glyph_id(' '));
        for paragraph in text.lines() {
            if lines.len() == rows {
                break;
            }
            let mut line = Line::default();
            for word in paragraph.split_ascii_whitespace() {
                let mut letters = vec![];
                let mut width = 0.;
                for c in word
                    .chars()
                    .filter(|c| !matches!(c, '\u{200e}' | '\u{200f}'))
                {
                    let face = self.face(c);
                    let font = self.faces[face].font.as_scaled(scale);
                    let id = font.glyph_id(c);
                    let advance = font.h_advance(id);
                    if width > 0. && width + advance > limit {
                        if !line.letters.is_empty() {
                            lines.push(std::mem::take(&mut line));
                        }
                        if lines.len() == rows {
                            return lines;
                        }
                        lines.push(Line {
                            width,
                            letters: std::mem::take(&mut letters),
                        });
                        if lines.len() == rows {
                            return lines;
                        }
                        width = 0.;
                    }
                    letters.push((face, id, width));
                    width += advance;
                }
                if line.width > 0. && line.width + space + width > limit {
                    lines.push(std::mem::take(&mut line));
                    if lines.len() == rows {
                        return lines;
                    }
                }
                if line.width > 0. {
                    line.width += space
                }
                for (face, id, x) in letters {
                    line.letters.push((face, id, line.width + x));
                }
                line.width += width;
            }
            lines.push(line);
        }
        lines
    }

    pub fn bitmap(&mut self, text: &str, width: u32, height: u32) -> Bitmap {
        let scale = (height as f32 / 12.).max(9.);
        let step = (scale * 0.9).ceil() as u32;
        let edge = (scale / 24.).round().max(1.) as u32;
        let max_rows = ((height - height / 20).saturating_sub(2 * edge) / step).max(1);
        let lines = self.layout(text, scale, width as f32 * 0.9, max_rows as usize);
        let rows = lines.len() as u32;
        let height = rows * step + edge * 2;
        let mut white = vec![0; width as usize * height as usize];
        for (row, line) in lines.into_iter().enumerate() {
            let left = (width as f32 - line.width) / 2.;
            let baseline = (edge + row as u32 * step) as f32 + step as f32 * 0.72;
            for (face, id, x) in line.letters {
                let glyph = id.with_scale_and_position(scale, point(left + x, baseline));
                if let Some(outline) = self.faces[face].font.outline_glyph(glyph) {
                    let min = outline.px_bounds().min;
                    outline.draw(|x, y, coverage| {
                        let x = min.x as i32 + x as i32;
                        let y = min.y as i32 + y as i32;
                        if (0..width as i32).contains(&x) && (0..height as i32).contains(&y) {
                            let point = &mut white[y as usize * width as usize + x as usize];
                            *point = (*point).max((255. * coverage) as u8);
                        }
                    });
                }
            }
        }
        // Premultiplied white over a black outline. Only the alpha extends past the letters.
        let alpha = spread(&spread(&white, 1, edge), width, edge);
        Bitmap {
            height,
            pixels: white
                .iter()
                .zip(alpha)
                .flat_map(|(&w, a)| [w, w, w, a])
                .collect(),
        }
    }
}

/// The largest value up to `edge` places away in both directions. Whole rows at a time, because the main loop waits for it.
/// The margins of the text are wider than the edge, so nothing runs into the next row.
fn spread(from: &[u8], stride: u32, edge: u32) -> Vec<u8> {
    let mut to = from.to_vec();
    for distance in (1..=edge).map(|n| (n * stride) as usize) {
        let rest = from.len().saturating_sub(distance);
        for (a, b) in to[from.len() - rest..].iter_mut().zip(&from[..rest]) {
            *a = (*a).max(*b);
        }
        for (a, b) in to[..rest].iter_mut().zip(&from[from.len() - rest..]) {
            *a = (*a).max(*b);
        }
    }
    to
}

#[derive(Default)]
struct Line {
    width: f32,
    letters: Vec<(usize, GlyphId, f32)>,
}

pub struct Bitmap {
    pub height: u32,
    pub pixels: Vec<u8>,
}

#[cfg(test)]
#[path = "../tests/support/letters.rs"]
mod tests;

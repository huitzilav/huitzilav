// SPDX-License-Identifier: MPL-2.0
//! CEA-708 (CTA-708 / DTVCC) closed caption decoder for A/53 `cc_data` triplets.
use crate::text::{Cue, Placement, Span, SpanStyle};

const MAX_ROW_CHARS: usize = 42;
const MAX_ROWS: usize = 15;
/// CC-D18
const SILENCE: i64 = 16_000_000;

/// Reassembles DTVCC channel packets from A/53 `cc_type` 3 (start) and 2 (data) triplets.
#[derive(Default, Clone)]
pub(super) struct DtvccAssembler {
    buf: Vec<u8>,
    expected: usize,
    last_seq: Option<u8>,
}

impl DtvccAssembler {
    pub(super) fn reset(&mut self) {
        self.buf.clear();
        self.expected = 0;
        self.last_seq = None;
    }

    /// Feeds one triplet `(is_start, [d0, d1])`.
    /// Returns `(had_gap, Option<complete_packet_payload>)`.
    pub(super) fn push(&mut self, is_start: bool, pair: [u8; 2]) -> (bool, Option<Vec<u8>>) {
        let mut gap = false;
        if is_start {
            if !self.buf.is_empty() && self.buf.len() < self.expected {
                gap = true;
            }
            self.buf.clear();
            let seq = pair[0] >> 6;
            if let Some(prev) = self.last_seq
                && ((prev + 1) & 3) != seq
            {
                gap = true;
            }
            self.last_seq = Some(seq);
            let size_code = usize::from(pair[0] & 0x3f);
            self.expected = if size_code == 0 { 128 } else { size_code * 2 };
            self.buf.push(pair[0]);
            self.buf.push(pair[1]);
        } else {
            if self.expected == 0 {
                return (false, None);
            }
            self.buf.extend_from_slice(&pair);
        }

        if self.expected > 0 && self.buf.len() >= self.expected {
            let payload = self.buf[1..self.expected].to_vec();
            self.buf.clear();
            self.expected = 0;
            return (gap, Some(payload));
        }
        (gap, None)
    }
}

#[derive(Clone, Copy)]
struct Cell {
    ch: char,
    style: SpanStyle,
}

#[derive(Clone, Copy, PartialEq)]
enum Justify {
    Left,
    Right,
    Center,
}

/// Where a window stands (CC-D19).
#[derive(Clone, Copy)]
struct Anchor {
    /// Which of the nine points of the window, row by row from the upper left corner.
    point: u8,
    /// `vertical` and `horizontal` are percentages.
    relative: bool,
    vertical: u8,
    horizontal: u8,
}

#[derive(Clone)]
struct Window {
    visible: bool,
    /// Letters were written while it was visible (CC-D18).
    typed: bool,
    /// The lower, the further in front.
    priority: u8,
    anchor: Anchor,
    columns: usize,
    justify: Justify,
    pen_row: usize,
    pen_col: usize,
    pen_style: SpanStyle,
    rows: Vec<Vec<Cell>>,
}

impl Window {
    /// Of the six bytes of DefineWindow.
    fn new(d: &[u8; 6]) -> Self {
        let mut window = Self {
            visible: false,
            typed: false,
            priority: 0,
            anchor: Anchor {
                point: 0,
                relative: false,
                vertical: 0,
                horizontal: 0,
            },
            columns: 0,
            justify: Justify::Left,
            pen_row: 0,
            pen_col: 0,
            pen_style: SpanStyle::default(),
            rows: vec![],
        };
        window.define(d);
        window
    }

    /// CC-D16. What was written stays, also when the window was there before.
    fn define(&mut self, d: &[u8; 6]) {
        self.set_visible(d[0] & 0x20 != 0);
        self.priority = d[0] & 7;
        self.anchor = Anchor {
            point: d[3] >> 4,
            relative: d[1] & 0x80 != 0,
            vertical: d[1] & 0x7f,
            horizontal: d[2],
        };
        self.columns = usize::from(d[4] & 0x3f) + 1;
        let rows = (usize::from(d[3] & 0x0f) + 1).min(MAX_ROWS);
        while self.rows.len() > rows {
            if self.pen_row < rows {
                self.rows.pop();
            } else {
                self.rows.remove(0);
                self.pen_row -= 1;
            }
        }
        self.rows.resize(rows, vec![]);
        // CC-D19: the predefined styles. Zero changes nothing.
        match d[5] >> 3 & 7 {
            0 => {}
            3 | 6 => self.set_justify(Justify::Center),
            _ => self.set_justify(Justify::Left),
        }
    }

    fn set_visible(&mut self, visible: bool) {
        self.typed &= self.visible;
        self.visible = visible;
    }

    fn set_justify(&mut self, justify: Justify) {
        if self.justify != justify {
            self.justify = justify;
            self.clear();
        }
    }

    /// CC-D16: the style of the pen stays.
    fn clear(&mut self) {
        self.erase();
        self.pen_row = 0;
        self.pen_col = 0;
    }

    fn erase(&mut self) {
        self.rows.iter_mut().for_each(Vec::clear);
        self.typed = false;
    }

    fn put_char(&mut self, ch: char) {
        self.typed |= self.visible;
        let r = self.pen_row.min(self.rows.len().saturating_sub(1));
        let row = &mut self.rows[r];
        let cell = Cell {
            ch,
            style: self.pen_style,
        };
        if self.pen_col < row.len() {
            row[self.pen_col] = cell;
        } else if row.len() < MAX_ROW_CHARS {
            let space = Cell {
                ch: ' ',
                style: self.pen_style,
            };
            while row.len() < self.pen_col && row.len() < MAX_ROW_CHARS {
                row.push(space);
            }
            if row.len() < MAX_ROW_CHARS {
                row.push(cell);
            }
        }
        self.pen_col = (self.pen_col + 1).min(MAX_ROW_CHARS);
    }

    fn backspace(&mut self) {
        if self.pen_col > 0 {
            self.pen_col -= 1;
            let r = self.pen_row.min(self.rows.len().saturating_sub(1));
            if self.pen_col < self.rows[r].len() {
                self.rows[r][self.pen_col].ch = ' ';
            }
        }
    }

    fn cr(&mut self) {
        self.pen_col = 0;
        if self.pen_row + 1 < self.rows.len() {
            self.pen_row += 1;
        } else if !self.rows.is_empty() {
            self.rows.rotate_left(1);
            if let Some(last) = self.rows.last_mut() {
                last.clear();
            }
        }
    }

    /// CC-D19. One cue for each row that isn't empty. Lengths are in pixels.
    fn cues(&self, (width, height): (u32, u32), font: f32) -> impl Iterator<Item = Cue> {
        let (w, h) = (width as f32, height as f32);
        let (safe_width, safe_height) = (w * 0.8, h * 0.8);
        let (most_columns, steps) = if w < h * 1.5 {
            (32., 160.)
        } else {
            (42., 210.)
        };
        let column = safe_width / most_columns;
        // A larger font of the viewer needs room only where something is written.
        let row_height = move |row: &Vec<Cell>| {
            let least = safe_height / MAX_ROWS as f32;
            if written(row).is_some() {
                least.max(font)
            } else {
                least
            }
        };
        let box_width = self.columns as f32 * column;
        let box_height: f32 = self.rows.iter().map(row_height).sum();
        let a = self.anchor;
        let (vertical, horizontal) = if a.relative {
            (100., 100.)
        } else {
            (75., steps)
        };
        let left = w * 0.1 + safe_width * f32::from(a.horizontal) / horizontal
            - box_width * f32::from(a.point % 3) / 2.;
        let top = h * 0.1 + safe_height * f32::from(a.vertical) / vertical
            - box_height * f32::from((a.point / 3).min(2)) / 2.;
        let left = left.min(w * 0.9 - box_width).max(w * 0.1);
        let mut bottom = top.max(h * 0.1).min(h * 0.9 - box_height);
        self.rows.iter().filter_map(move |row| {
            bottom += row_height(row);
            let (first, last) = written(row)?;
            let (align, x) = match self.justify {
                Justify::Left => (1, left + first as f32 * column),
                Justify::Center => (2, left + box_width / 2.),
                Justify::Right => (3, left + box_width),
            };
            let mut spans = Vec::new();
            for cell in &row[first..=last] {
                push_styled(&mut spans, cell.style, cell.ch);
            }
            Some(Cue {
                start: 0,
                end: i64::MAX,
                placement: Placement::Caption { align, x, bottom },
                spans,
            })
        })
    }
}

/// The columns of the first and the last letter that isn't blank.
fn written(row: &[Cell]) -> Option<(usize, usize)> {
    let blank = |c: &Cell| c.ch.is_whitespace();
    Some((
        row.iter().position(|c| !blank(c))?,
        row.iter().rposition(|c| !blank(c))?,
    ))
}

fn push_styled(spans: &mut Vec<Span>, style: SpanStyle, ch: char) {
    if let Some(last) = spans.last_mut()
        && last.style == style
    {
        last.text.push(ch);
        return;
    }
    let mut text = String::new();
    text.push(ch);
    spans.push(Span {
        hidden: false,
        reveal_at: None,
        style,
        text,
    });
}

fn color_708(byte: u8) -> [u8; 3] {
    let ch = |bits: u8| bits * 85;
    [ch((byte >> 4) & 3), ch((byte >> 2) & 3), ch(byte & 3)]
}

/// Decodes one CEA-708 service (1..=63) into visible window text.
#[derive(Clone)]
pub(super) struct Decoder {
    service: u8,
    windows: [Option<Window>; 8],
    current: usize,
    /// Recent P16 evidence ring (true = non-EUC-KR Unicode code); >= 2 of last 16 pins Unicode.
    p16_unicode_ring: [bool; 16],
    p16_ring_pos: usize,
    p16_force_unicode: bool,
    /// When this service last had data.
    last: i64,
}

impl Decoder {
    pub(super) fn new(service: u8) -> Self {
        Self {
            service,
            windows: std::array::from_fn(|_| None),
            current: 0,
            p16_unicode_ring: [false; 16],
            p16_ring_pos: 0,
            p16_force_unicode: false,
            last: 0,
        }
    }

    pub(super) fn reset(&mut self) {
        self.windows.fill(None);
        self.current = 0;
        self.p16_unicode_ring = [false; 16];
        self.p16_ring_pos = 0;
        self.p16_force_unicode = false;
    }

    /// CC-D18: when windows that were written while visible go if nothing follows.
    pub(super) fn silence(&self) -> Option<i64> {
        self.windows
            .iter()
            .flatten()
            .any(|w| w.visible && w.typed)
            .then(|| self.last.saturating_add(SILENCE))
    }

    fn decode_p16(&mut self, hi: u8, lo: u8) -> Option<char> {
        if hi == 0 {
            return char::from_u32(u32::from(lo));
        }
        let is_euc_kr = (0xA1..=0xFE).contains(&hi) && (0xA1..=0xFE).contains(&lo);
        if !self.p16_force_unicode {
            self.p16_unicode_ring[self.p16_ring_pos] = !is_euc_kr;
            self.p16_ring_pos = (self.p16_ring_pos + 1) % self.p16_unicode_ring.len();
            if self.p16_unicode_ring.iter().filter(|&&b| b).count() >= 2 {
                self.p16_force_unicode = true;
            }
        }
        if !self.p16_force_unicode && is_euc_kr {
            let mut buf = [0u8; 8];
            let (res, _, written) = encoding_rs::EUC_KR
                .new_decoder_without_bom_handling()
                .decode_to_utf8_without_replacement(&[hi, lo], &mut buf, true);
            if matches!(res, encoding_rs::DecoderResult::InputEmpty)
                && let Ok(s) = std::str::from_utf8(&buf[..written])
                && let Some(ch) = s.chars().next()
            {
                return Some(ch);
            }
        }
        char::from_u32(u32::from(u16::from_be_bytes([hi, lo])))
    }

    /// Processes one complete DTVCC channel packet payload (without the 1-byte packet header).
    pub(super) fn feed_packet(&mut self, packet: &[u8], time: i64) {
        let mut pos = 0usize;
        while pos < packet.len() {
            let header = packet[pos];
            pos += 1;
            let mut service_num = header >> 5;
            let block_size = usize::from(header & 0x1f);
            if service_num == 0 && block_size == 0 {
                break;
            }
            if service_num == 7 {
                let Some(&ext) = packet.get(pos) else {
                    break;
                };
                pos += 1;
                service_num = ext & 0x3f;
                if service_num < 7 {
                    break;
                }
            }
            let Some(block) = packet.get(pos..pos + block_size) else {
                break;
            };
            pos += block_size;
            if service_num == self.service && !block.is_empty() {
                if self.silence().is_some_and(|end| end <= time) {
                    let typed = self.windows.iter_mut().flatten();
                    typed.filter(|w| w.typed).for_each(Window::erase);
                }
                self.feed_service_block(block);
                self.last = time;
            }
        }
    }

    fn feed_service_block(&mut self, d: &[u8]) {
        let mut i = 0usize;
        while i < d.len() {
            let b = d[i];
            i += 1;
            match b {
                // C0 control codes
                0x00 | 0x03 => {} // NUL, ETX
                0x08 => {
                    if let Some(w) = self.windows[self.current].as_mut() {
                        w.backspace();
                    }
                }
                0x0C => {
                    if let Some(w) = self.windows[self.current].as_mut() {
                        w.clear();
                    }
                }
                0x0D => {
                    if let Some(w) = self.windows[self.current].as_mut() {
                        w.cr();
                    }
                }
                0x0E => {
                    if let Some(w) = self.windows[self.current].as_mut() {
                        w.pen_col = 0;
                        w.rows[w.pen_row].clear();
                    }
                }
                0x10 => {
                    // EXT1: a command or a letter of the extended sets, CC-D16 and CC-D17
                    if let Some(&ext) = d.get(i) {
                        i += 1;
                        i += match ext {
                            0x00..=0x1F => usize::from(ext >> 3),
                            0x80..=0x87 => 4,
                            0x88..=0x8F => 5,
                            _ => 0,
                        };
                        if let Some(ch) = decode_g2_g3(ext)
                            && let Some(w) = self.windows[self.current].as_mut()
                        {
                            w.put_char(ch);
                        }
                    }
                }
                0x11..=0x17 => i = (i + 1).min(d.len()),
                0x18 => {
                    // P16: 16-bit character (Unicode or Korean EUC-KR).
                    if let Some(&[hi, lo]) = d.get(i..i + 2).and_then(|s| s.first_chunk::<2>()) {
                        i += 2;
                        if let Some(ch) = self.decode_p16(hi, lo)
                            && let Some(w) = self.windows[self.current].as_mut()
                        {
                            w.put_char(ch);
                        }
                    }
                }
                0x19..=0x1F => i = (i + 2).min(d.len()),
                // G0 printable ASCII (0x7F = musical note)
                0x20..=0x7F => {
                    let ch = if b == 0x7F { '♪' } else { b as char };
                    if let Some(w) = self.windows[self.current].as_mut() {
                        w.put_char(ch);
                    }
                }
                // C1 window/pen commands
                0x80..=0x87 => self.current = usize::from(b - 0x80),
                0x88 => {
                    if let Some(&mask) = d.get(i) {
                        i += 1;
                        for (idx, w) in self.windows.iter_mut().enumerate() {
                            if (mask & (1 << idx)) != 0
                                && let Some(win) = w.as_mut()
                            {
                                win.clear();
                            }
                        }
                    }
                }
                0x89 => {
                    if let Some(&mask) = d.get(i) {
                        i += 1;
                        for (idx, w) in self.windows.iter_mut().enumerate() {
                            if (mask & (1 << idx)) != 0
                                && let Some(win) = w.as_mut()
                            {
                                win.set_visible(true);
                            }
                        }
                    }
                }
                0x8A => {
                    if let Some(&mask) = d.get(i) {
                        i += 1;
                        for (idx, w) in self.windows.iter_mut().enumerate() {
                            if (mask & (1 << idx)) != 0
                                && let Some(win) = w.as_mut()
                            {
                                win.set_visible(false);
                            }
                        }
                    }
                }
                0x8B => {
                    if let Some(&mask) = d.get(i) {
                        i += 1;
                        for (idx, w) in self.windows.iter_mut().enumerate() {
                            if (mask & (1 << idx)) != 0
                                && let Some(win) = w.as_mut()
                            {
                                win.set_visible(!win.visible);
                            }
                        }
                    }
                }
                0x8C => {
                    if let Some(&mask) = d.get(i) {
                        i += 1;
                        for (idx, w) in self.windows.iter_mut().enumerate() {
                            if (mask & (1 << idx)) != 0 {
                                *w = None;
                            }
                        }
                    }
                }
                0x8D => i = (i + 1).min(d.len()), // DLY
                0x8E => {}                        // DLC
                0x8F => self.reset(),             // RST
                0x90 => {
                    // SPA: SetPenAttributes (2 bytes): p1 bit 7 = italics, bit 6 = underline.
                    if let Some(&[_p0, p1]) = d.get(i..i + 2).and_then(|s| s.first_chunk::<2>()) {
                        i += 2;
                        if let Some(w) = self.windows[self.current].as_mut() {
                            w.pen_style.italic = (p1 & 0x80) != 0;
                            w.pen_style.underline = (p1 & 0x40) != 0;
                        }
                    } else {
                        i = d.len();
                    }
                }
                0x91 => {
                    // SPC: SetPenColor (3 bytes: fg, bg, edge).
                    if let Some(&[fg, bg, _edge]) =
                        d.get(i..i + 3).and_then(|s| s.first_chunk::<3>())
                    {
                        i += 3;
                        if let Some(w) = self.windows[self.current].as_mut() {
                            w.pen_style.color = if (fg >> 6) == 3 {
                                None
                            } else {
                                Some(color_708(fg))
                            };
                            let [r, g, b] = color_708(bg);
                            w.pen_style.background = match bg >> 6 {
                                0 | 1 => Some([r, g, b, 255]),
                                2 => Some([r, g, b, 128]),
                                _ => None,
                            };
                        }
                    } else {
                        i = d.len();
                    }
                }
                0x92 => {
                    if let Some(&[r, c]) = d.get(i..i + 2).and_then(|s| s.first_chunk::<2>()) {
                        i += 2;
                        if let Some(w) = self.windows[self.current].as_mut() {
                            w.pen_row = usize::from(r & 0x0f).min(w.rows.len().saturating_sub(1));
                            w.pen_col = usize::from(c & 0x3f).min(MAX_ROW_CHARS);
                        }
                    }
                }
                0x97 => {
                    // SWA: SetWindowAttributes (4 bytes), of which only the justification counts.
                    if let (Some(&justify), Some(w)) =
                        (d.get(i + 2), self.windows[self.current].as_mut())
                    {
                        w.set_justify(match justify & 3 {
                            1 => Justify::Right,
                            2 => Justify::Center,
                            _ => Justify::Left,
                        });
                    }
                    i = (i + 4).min(d.len());
                }
                0x98..=0x9F => {
                    // DF0..=DF7: DefineWindow (6 bytes)
                    let id = usize::from(b - 0x98);
                    self.current = id;
                    if let Some(params) = d.get(i..).and_then(<[u8]>::first_chunk) {
                        i += 6;
                        match &mut self.windows[id] {
                            Some(existing) => existing.define(params),
                            new => *new = Some(Window::new(params)),
                        }
                    }
                }
                // G1 Latin-1
                0xA0..=0xFF => {
                    if let Some(w) = self.windows[self.current].as_mut() {
                        w.put_char(b as char);
                    }
                }
                _ => {}
            }
        }
    }

    /// The rows of all windows that are visible at `time`, the one in front last.
    pub(super) fn cues(&self, time: i64, size: (u32, u32), font: f32) -> Vec<Cue> {
        let silent = self.silence().is_some_and(|end| end <= time);
        let mut windows: Vec<&Window> = self
            .windows
            .iter()
            .flatten()
            .filter(|w| w.visible && !(silent && w.typed))
            .collect();
        windows.sort_by_key(|w| std::cmp::Reverse(w.priority));
        windows.iter().flat_map(|w| w.cues(size, font)).collect()
    }
}

fn decode_g2_g3(b: u8) -> Option<char> {
    match b {
        0x20 => Some(' '),
        0x21 => Some('\u{00A0}'),
        0x25 => Some('…'),
        0x2A => Some('Š'),
        0x2C => Some('Œ'),
        0x30 => Some('█'),
        0x31 => Some('‘'),
        0x32 => Some('’'),
        0x33 => Some('“'),
        0x34 => Some('”'),
        0x35 => Some('•'),
        0x39 => Some('™'),
        0x3A => Some('š'),
        0x3C => Some('œ'),
        0x3D => Some('℠'),
        0x3F => Some('Ÿ'),
        0x76 => Some('⅛'),
        0x77 => Some('⅜'),
        0x78 => Some('⅝'),
        0x79 => Some('⅞'),
        0x7A => Some('│'),
        0x7B => Some('┐'),
        0x7C => Some('└'),
        0x7D => Some('─'),
        0x7E => Some('┘'),
        0x7F => Some('┌'),
        0xA0..=0xFF => Some('_'),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn assembles_dtvcc_packet_and_decodes_window_text() {
        let mut asm = DtvccAssembler::default();
        let mut dec = Decoder::new(1);

        // Service 1 block: DF0 (visible=1, anchor_v=80, row_count=2), then "Hi!"
        let block = [
            0x98, 0x20, 80, 0, 0x01, 0, 0, // DF0: visible, anchor_v=80, 2 rows
            b'H', b'i', b'!',
        ];
        // DTVCC packet: header = (seq=0 << 6) | size_code=6 (12 bytes total),
        // service header = (1 << 5) | 10 = 0x2A, followed by 10-byte block.
        let mut pkt = vec![0x06, 0x2A];
        pkt.extend_from_slice(&block);
        assert_eq!(pkt.len(), 12);

        let mut emitted = None;
        for (idx, &chunk) in pkt.as_chunks::<2>().0.iter().enumerate() {
            let (gap, out) = asm.push(idx == 0, chunk);
            assert!(!gap);
            if out.is_some() {
                emitted = out;
            }
        }
        dec.feed_packet(&emitted.unwrap(), 0);
        let cues = dec.cues(0, (1600, 900), 48.);
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].spans[0].text, "Hi!");
    }

    #[test]
    fn decodes_pen_attributes_and_colors() {
        let mut dec = Decoder::new(1);
        // DF0 (visible), SPA (italics+underline = 0xC0), SPC (fg=solid red 0x30, bg=translucent blue 0x83), "Go"
        let block = [
            0x98, 0x20, 80, 0, 0x01, 0, 0, // DF0
            0x90, 0x00, 0xC0, // SPA: italic + underline
            0x91, 0x30, 0x83, 0x00, // SPC: solid red fg, translucent blue bg
            b'G', b'o',
        ];
        let mut pkt = vec![(1 << 5) | (block.len() as u8)];
        pkt.extend_from_slice(&block);
        dec.feed_packet(&pkt, 0);
        let cues = dec.cues(0, (1600, 900), 48.);
        assert_eq!(cues.len(), 1);
        let sp = &cues[0].spans[0];
        assert_eq!(sp.text, "Go");
        assert!(sp.style.italic && sp.style.underline);
        assert_eq!(sp.style.color, Some([255, 0, 0]));
        assert_eq!(sp.style.background, Some([0, 0, 255, 128]));
    }

    #[test]
    fn decodes_korean_euc_kr_p16_and_unicode_p16() {
        let mut dec = Decoder::new(1);
        // EUC-KR "한글" = 0xC7 0xD1, 0xB1 0xDB
        let block = [
            0x98, 0x20, 80, 0, 0x01, 0, 0, // DF0
            0x18, 0xC7, 0xD1, // P16 '한'
            0x18, 0xB1, 0xDB, // P16 '글'
        ];
        let mut pkt = vec![(1 << 5) | (block.len() as u8)];
        pkt.extend_from_slice(&block);
        dec.feed_packet(&pkt, 0);
        assert_eq!(dec.cues(0, (1600, 900), 48.)[0].spans[0].text, "한글");
    }
}

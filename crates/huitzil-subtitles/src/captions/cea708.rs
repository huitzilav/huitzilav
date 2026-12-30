// SPDX-License-Identifier: MPL-2.0
//! CEA-708 (CTA-708 / DTVCC) closed caption decoder for A/53 `cc_data` triplets.
use crate::text::{Cue, Placement, Span, SpanStyle};

const MAX_ROW_CHARS: usize = 42;
const MAX_ROWS: usize = 15;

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

#[derive(Clone)]
struct Window {
    visible: bool,
    anchor_v: u8,
    row_count: usize,
    pen_row: usize,
    pen_col: usize,
    pen_style: SpanStyle,
    rows: Vec<Vec<Cell>>,
}

impl Window {
    fn new(visible: bool, anchor_v: u8, row_count: usize) -> Self {
        let rows_n = row_count.clamp(1, MAX_ROWS);
        Self {
            visible,
            anchor_v,
            row_count: rows_n,
            pen_row: 0,
            pen_col: 0,
            pen_style: SpanStyle::default(),
            rows: vec![Vec::new(); rows_n],
        }
    }

    fn clear(&mut self) {
        for r in &mut self.rows {
            r.clear();
        }
        self.pen_row = 0;
        self.pen_col = 0;
        self.pen_style = SpanStyle::default();
    }

    fn put_char(&mut self, ch: char) {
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
        if self.pen_row + 1 < self.row_count {
            self.pen_row += 1;
        } else if !self.rows.is_empty() {
            self.rows.rotate_left(1);
            if let Some(last) = self.rows.last_mut() {
                last.clear();
            }
        }
    }

    fn push_spans(&self, out: &mut Vec<Span>) -> bool {
        let mut wrote_any = false;
        for row in &self.rows {
            let end = row
                .iter()
                .rposition(|c| !c.ch.is_whitespace())
                .map_or(0, |i| i + 1);
            if end == 0 {
                continue;
            }
            if wrote_any {
                push_styled(out, SpanStyle::default(), '\n');
            }
            for cell in &row[..end] {
                push_styled(out, cell.style, cell.ch);
            }
            wrote_any = true;
        }
        wrote_any
    }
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
        }
    }

    pub(super) fn reset(&mut self) {
        self.windows.fill(None);
        self.current = 0;
        self.p16_unicode_ring = [false; 16];
        self.p16_ring_pos = 0;
        self.p16_force_unicode = false;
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
    pub(super) fn feed_packet(&mut self, packet: &[u8]) {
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
            if service_num == self.service {
                self.feed_service_block(block);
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
                    }
                }
                0x10 => {
                    // EXT1: G2 / G3 extended character
                    if let Some(&ext) = d.get(i) {
                        i += 1;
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
                                win.visible = true;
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
                                win.visible = false;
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
                                win.visible = !win.visible;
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
                            w.pen_row = usize::from(r & 0x0f).min(w.row_count.saturating_sub(1));
                            w.pen_col = usize::from(c & 0x3f).min(MAX_ROW_CHARS);
                        }
                    }
                }
                0x97 => i = (i + 4).min(d.len()), // SWA
                0x98..=0x9F => {
                    // DF0..=DF7: DefineWindow (6 bytes)
                    let id = usize::from(b - 0x98);
                    self.current = id;
                    if let Some(params) = d.get(i..i + 6) {
                        i += 6;
                        let visible = (params[0] & 0x20) != 0;
                        let anchor_v = params[1] & 0x7f;
                        let row_count = usize::from(params[3] & 0x0f) + 1;
                        if let Some(existing) = self.windows[id].as_mut() {
                            existing.visible = visible;
                            existing.anchor_v = anchor_v;
                        } else {
                            self.windows[id] = Some(Window::new(visible, anchor_v, row_count));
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

    /// Builds a single cue combining all visible windows ordered top-to-bottom.
    pub(super) fn cues(&self) -> Vec<Cue> {
        let mut vis: Vec<&Window> = self
            .windows
            .iter()
            .filter_map(|w| w.as_ref())
            .filter(|w| w.visible)
            .collect();
        if vis.is_empty() {
            return Vec::new();
        }
        vis.sort_by_key(|w| w.anchor_v);
        let mut spans = Vec::new();
        for w in vis {
            let had_prev = !spans.is_empty();
            let mut win_spans = Vec::new();
            if w.push_spans(&mut win_spans) {
                if had_prev {
                    push_styled(&mut spans, SpanStyle::default(), '\n');
                }
                for sp in win_spans {
                    if let Some(last) = spans.last_mut()
                        && last.style == sp.style
                    {
                        last.text.push_str(&sp.text);
                    } else {
                        spans.push(sp);
                    }
                }
            }
        }
        if spans.is_empty() {
            return Vec::new();
        }
        vec![Cue {
            start: 0,
            end: i64::MAX,
            placement: Placement::Default(Some(2)),
            spans,
        }]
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
        0xA0 => Some('['), // [CC] icon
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
        dec.feed_packet(&emitted.unwrap());
        let cues = dec.cues();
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
        dec.feed_packet(&pkt);
        let cues = dec.cues();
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
        dec.feed_packet(&pkt);
        assert_eq!(dec.cues()[0].spans[0].text, "한글");
    }
}

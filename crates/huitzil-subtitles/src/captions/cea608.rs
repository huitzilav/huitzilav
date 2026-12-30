// SPDX-License-Identifier: MPL-2.0
//! The two caption memories of one channel, 47 CFR 15.119.
use super::{chars, odd};
use crate::text::SpanStyle;

const COLORS: [[u8; 3]; 8] = [
    [255; 3],
    [0, 255, 0],
    [0, 0, 255],
    [0, 255, 255],
    [255, 0, 0],
    [255, 255, 0],
    [255, 0, 255],
    [0; 3],
];

#[derive(Clone, Copy, Default)]
pub(super) struct Cell {
    pub ch: char,
    pub style: SpanStyle,
    pub flash: bool,
}
type Row = [Cell; 32];
/// CC-D12
const SILENCE: i64 = 16_000_000;
fn empty() -> Row {
    [Cell::default(); 32]
}

#[derive(Default, Clone)]
pub(super) struct Screen {
    pub rows: [Row; 15],
    pub pop: bool,
}

#[derive(Default, PartialEq, Clone)]
enum Mode {
    #[default]
    Pop,
    Paint,
    Roll(usize),
}

#[derive(Default, Clone)]
pub(super) struct Decoder {
    pub screen: Screen,
    hidden: Screen,
    mode: Mode,
    row: usize,
    col: usize,
    pen: Cell,
    second: bool,
    text: bool,
    xds: bool,
    repeat: Option<(u8, u8, i64)>,
    /// When the last pair for this channel came.
    last: i64,
}

impl Decoder {
    pub fn new() -> Self {
        Self {
            row: 14,
            ..Self::default()
        }
    }

    /// CC-D12: when what types along goes if nothing follows.
    pub fn silence(&self) -> Option<i64> {
        let empty = self.screen.rows.iter().flatten().all(|c| c.ch == '\0');
        (!self.screen.pop && !empty).then_some(self.last.saturating_add(SILENCE))
    }

    fn hear(&mut self, time: i64) {
        if self.silence().is_some_and(|end| end <= time) {
            self.screen = Screen::default();
        }
        self.last = time;
    }

    // CC-D04: a bad first byte may still be the redundant copy of a good command.
    pub fn pair(&mut self, [a, b]: [u8; 2], time: i64, field: u8, second: bool) {
        let (a, b) = (odd(a), odd(b));
        if let Some((x, y, t)) = self.repeat.take()
            && time.abs_diff(t) <= 100_000
            && a.is_none_or(|v| v == x)
            && b == Some(y)
        {
            return;
        }
        if let Some(x @ 0x10..=0x1f) = a {
            let Some(y @ 0x20..=0x7f) = b else { return };
            let code = x & !8;
            let misc = code == 0x14 || field == 1 && code == 0x15;
            let assigned = match (code, y) {
                (0x10, 0x60..=0x7f) => false,
                (_, 0x40..=0x7f)
                | (0x10, 0x20..=0x2f)
                | (0x11..=0x13, 0x20..=0x3f)
                | (0x17, 0x21..=0x23 | 0x2d..=0x2f) => true,
                _ => misc && matches!(y, 0x20 | 0x21 | 0x24..=0x2f),
            };
            if !assigned {
                return;
            }
            self.repeat = Some((x, y, time));
            self.xds = false;
            let interrupted = self.second != second || self.text;
            self.second = x & 8 != 0;
            if self.second == second {
                self.hear(time);
                self.command(code, y, misc, interrupted)
            }
            return;
        }
        // CC-D05: field two shares the line with programme information.
        if field == 1
            && let Some(x @ 1..=15) = a
        {
            self.xds = x != 15;
            return;
        }
        if self.second == second && !self.text && !self.xds {
            self.hear(time);
            for value in [a, b] {
                let byte = value.unwrap_or(127);
                if byte >= 32 {
                    self.write(chars::basic(byte))
                }
            }
        }
    }

    fn command(&mut self, a: u8, b: u8, misc: bool, interrupted: bool) {
        if misc && b < 0x30 {
            if matches!(b, 0x20 | 0x25..=0x27 | 0x29 | 0x2f) {
                self.text = false
            }
            if !self.text {
                self.control(b, interrupted)
            }
            return;
        }
        if self.text {
            return;
        }
        if b >= 64 {
            self.address(a, b);
        } else if a == 0x11 && b < 0x30 {
            self.attributes(b);
            self.write(' ');
        } else if (0x11..=0x13).contains(&a) {
            if a != 0x11 {
                self.col = self.col.saturating_sub(1)
            }
            self.write(chars::double(a, b));
        } else if a == 0x17 && b <= 0x23 {
            self.col = (self.col + usize::from(b - 32)).min(31);
        } else {
            // CC-D09: replace the preceding space with a change of background or ink.
            if a == 0x10 {
                let [r, g, bl] = COLORS[(b as usize >> 1) & 7];
                let alpha = if b & 1 == 0 { 255 } else { 128 };
                self.pen.style.background = Some([r, g, bl, alpha]);
            } else if b == 0x2d {
                self.pen.style.background = None
            } else {
                self.pen.style.color = Some([0; 3]);
                self.pen.style.underline = b == 0x2f;
                self.pen.style.italic = false;
                self.pen.flash = false;
            }
            let col = self.col.saturating_sub(1);
            if self.line()[col].ch == ' ' {
                self.line()[col].style = self.pen.style
            }
        }
    }

    fn line(&mut self) -> &mut Row {
        if self.mode == Mode::Pop {
            &mut self.hidden.rows[self.row]
        } else {
            &mut self.screen.rows[self.row]
        }
    }

    fn write(&mut self, ch: char) {
        let col = self.col;
        self.line()[col] = Cell { ch, ..self.pen };
        if self.mode != Mode::Pop {
            self.screen.pop = false
        }
        self.col = (col + 1).min(31);
    }

    fn control(&mut self, b: u8, interrupted: bool) {
        let col = self.col;
        match b {
            0x20 => self.mode = Mode::Pop,
            0x21 if col > 0 => {
                self.col -= 1;
                // BS can remove a spacing attribute, but never the row preamble.
                let erased = std::mem::take(&mut self.line()[col - 1]);
                self.pen = if erased.ch == ' ' && col > 1 {
                    self.line()[col - 2]
                } else {
                    erased
                };
            }
            0x24 => self.line()[col..].fill(Cell::default()),
            0x25..=0x27 => self.roll(usize::from(b - 35), interrupted),
            0x28 => {
                self.pen.flash = true;
                self.write(' ')
            }
            0x29 => self.mode = Mode::Paint,
            0x2a | 0x2b => self.text = true,
            0x2c => self.screen = Screen::default(),
            0x2d => {
                if let Mode::Roll(n) = self.mode {
                    let rows = &mut self.screen.rows[self.row + 1 - n..=self.row];
                    rows.rotate_left(1);
                    rows[n - 1] = empty();
                    self.col = 0;
                    self.pen = Cell::default();
                }
            }
            0x2e => self.hidden = Screen::default(),
            0x2f => {
                std::mem::swap(&mut self.screen, &mut self.hidden);
                self.screen.pop = true;
                self.mode = Mode::Pop;
                self.col = 0;
                self.pen = Cell::default();
            }
            _ => {}
        }
    }

    // CC-D07. Shrinking the window loses the rows outside it.
    fn roll(&mut self, n: usize, interrupted: bool) {
        if let Mode::Roll(old) = self.mode {
            if n < old {
                self.screen.rows[..self.row + 1 - n].fill(empty())
            }
            self.move_base(self.row.max(n - 1), old.min(n));
            if interrupted {
                self.mode = Mode::Roll(n);
                return;
            }
        } else {
            self.screen = Screen::default();
            self.hidden = Screen::default();
            self.row = 14;
        }
        self.mode = Mode::Roll(n);
        self.col = 0;
        self.pen = Cell::default();
    }

    fn move_base(&mut self, row: usize, n: usize) {
        if self.row == row {
            return;
        }
        let rows = &mut self.screen.rows;
        rows.copy_within(self.row + 1 - n..=self.row, row + 1 - n);
        rows[..row + 1 - n].fill(empty());
        rows[row + 1..].fill(empty());
        self.row = row;
    }

    // CC-D09: italics can follow a colour. A new colour ends italics.
    fn attributes(&mut self, b: u8) {
        let index = (b as usize >> 1) & 7;
        self.pen.flash = false;
        self.pen.style.underline = b & 1 != 0;
        self.pen.style.italic = index == 7;
        if index != 7 {
            self.pen.style.color = (index != 0).then_some(COLORS[index])
        }
    }

    fn address(&mut self, a: u8, b: u8) {
        let row = [10, 0, 2, 11, 13, 4, 6, 8][a as usize & 7] + usize::from(b >> 5 & 1);
        if let Mode::Roll(n) = self.mode {
            self.move_base(row.max(n - 1), n)
        } else {
            self.row = row
        }
        let indent = b & 16 != 0;
        self.col = if indent { usize::from(b & 14) * 2 } else { 0 };
        let col = self.col;
        if col > 0 && self.line()[col - 1].ch != '\0' {
            self.pen = self.line()[col - 1];
        } else {
            self.pen = Cell::default();
            self.attributes(if indent { b & 1 } else { b });
        }
    }
}

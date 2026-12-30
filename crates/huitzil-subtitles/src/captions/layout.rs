// SPDX-License-Identifier: MPL-2.0
//! CC-D11. Anchor whole runs of letters so the viewer can choose a proportional font.
use super::cea608::{Cell, Screen};
use crate::text::{Cue, Placement, Span};

struct Part<'a> {
    row: usize,
    column: usize,
    cells: &'a [Cell],
}

fn parts(screen: &Screen) -> Vec<Part<'_>> {
    let mut parts = vec![];
    for (row, line) in screen.rows.iter().enumerate() {
        let mut column = 0;
        for run in line.split(|c| c.ch == '\0') {
            if let Some(first) = run.iter().position(|c| c.ch != ' ') {
                let last = run.iter().rposition(|c| c.ch != ' ').unwrap();
                parts.push(Part {
                    row,
                    column: column + first,
                    cells: &run[first..=last],
                });
            }
            column += run.len() + 1;
        }
    }
    parts
}

fn center(parts: &[Part<'_>]) -> Option<f32> {
    let middle = |p: &Part<'_>| p.column as f32 + p.cells.len() as f32 / 2.0;
    if let [part] = parts {
        return ((middle(part) - 16.).abs() <= 1.5).then_some(16.);
    }
    if parts.windows(2).any(|p| p[0].row == p[1].row) {
        return None;
    }
    let min = parts.iter().map(middle).fold(32., f32::min);
    let max = parts.iter().map(middle).fold(0., f32::max);
    (max - min <= 1.).then_some((max + min) / 2.)
}

/// The caption, and whether some of it flashes.
pub(super) fn cues(screen: &Screen, time: i64, size: (u32, u32), font: f32) -> (Vec<Cue>, bool) {
    let parts = parts(screen);
    let Some(last) = parts.last() else {
        return (vec![], false);
    };
    let middle = if screen.pop { center(&parts) } else { None };
    let (w, h) = (size.0 as f32, size.1 as f32);
    let grid = h * 0.8 / 15.;
    let mut bottom = [0.; 15];
    let mut edge = h * 0.1 + grid * (last.row + 1) as f32;
    let mut previous = last.row;
    for part in parts.iter().rev() {
        if part.row != previous {
            edge -= font.max(grid * (previous - part.row) as f32)
        }
        bottom[part.row] = edge;
        previous = part.row;
    }
    let shift = (h * 0.05 + font - edge).max(0.);
    let mut flashes = false;
    let mut cues = vec![];
    for part in parts {
        let column = middle.unwrap_or(part.column as f32);
        let placement = Placement::Caption {
            align: if middle.is_some() { 2 } else { 1 },
            x: (0.1 + column * 0.025) * w,
            bottom: bottom[part.row] + shift,
        };
        let mut spans = vec![];
        for run in part
            .cells
            .chunk_by(|a, b| a.style == b.style && a.flash == b.flash)
        {
            let flash = run[0].flash;
            flashes |= flash;
            spans.push(Span {
                style: run[0].style,
                hidden: flash && time.rem_euclid(1_000_000) >= 500_000,
                reveal_at: None,
                text: run.iter().map(|c| c.ch).collect(),
            });
        }
        if spans.iter().any(|s| !s.hidden && !s.text.trim().is_empty()) {
            cues.push(Cue {
                start: 0,
                end: i64::MAX,
                placement,
                spans,
            });
        }
    }
    (cues, flashes)
}

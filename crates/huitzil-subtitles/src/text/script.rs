// SPDX-License-Identifier: MPL-2.0
//! Builds an ASS v4.00+ script from active text cues.
use super::{Cue, Placement, Span, vtt};
use crate::TextStyle;
use std::fmt::Write as _;

/// Builds a complete ASS v4.00+ script for `cues` at the requested `size`.
pub(crate) fn build<'a>(
    cues: impl IntoIterator<Item = &'a Cue>,
    style: &TextStyle,
    size: (u32, u32),
) -> String {
    let (w, h) = size;
    let wf = w as f32;
    let hf = h as f32;

    // TXT-D04: clamp non-finite or negative style lengths to sensible defaults.
    let font_size = line_height(style, h);
    let outline_px = finite_nonneg(style.outline, 0.0028) * hf;
    let shadow_px = finite_nonneg(style.shadow, 0.0009) * hf;
    let margin_v = (finite_nonneg(style.margin, 0.05) * hf).round() as u32;
    let margin_lr = (wf * 0.05).round() as u32;

    let (border_style, outline_val, shadow_val, outline_color) = match style.background {
        Some(bg) => (3, outline_px.max(1.0), 0.0, bg),
        None => (1, outline_px, shadow_px, style.outline_color),
    };

    let mut out = String::with_capacity(1024);
    let _ = writeln!(out, "[Script Info]");
    let _ = writeln!(out, "ScriptType: v4.00+");
    let _ = writeln!(out, "PlayResX: {w}");
    let _ = writeln!(out, "PlayResY: {h}");
    let _ = writeln!(out, "WrapStyle: 0");
    let _ = writeln!(out, "ScaledBorderAndShadow: yes");
    let _ = writeln!(out);
    let _ = writeln!(out, "[V4+ Styles]");
    let _ = writeln!(
        out,
        "Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, \
         BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, \
         BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding"
    );
    let font = sanitize_font(&style.font);
    let primary = ass_style_color(style.color);
    let outline_col = ass_style_color(outline_color);
    let bold_flag = if style.bold { -1 } else { 0 };
    let _ = writeln!(
        out,
        "Style: Default,{font},{font_size:.0},{primary},{primary},{outline_col},{outline_col},\
         {bold_flag},0,0,0,100,100,0,0,{border_style},{outline_val:.2},{shadow_val:.2},2,\
         {margin_lr},{margin_lr},{margin_v},1"
    );
    let _ = writeln!(out);
    let _ = writeln!(out, "[Events]");
    let _ = writeln!(
        out,
        "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text"
    );

    let base_state = EmittedStyle {
        bold: style.bold,
        italic: false,
        underline: false,
        strike: false,
        color: style.color,
        bg: outline_color,
    };

    for cue in cues {
        write_dialogue(&mut out, cue, base_state, size, font_size, margin_v);
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct EmittedStyle {
    bold: bool,
    italic: bool,
    underline: bool,
    strike: bool,
    color: [u8; 4],
    bg: [u8; 4],
}

fn write_dialogue(
    out: &mut String,
    cue: &Cue,
    base: EmittedStyle,
    size: (u32, u32),
    font_size: f32,
    default_margin_v: u32,
) {
    let layout = compute_layout(cue.placement, size, font_size, default_margin_v);
    let _ = write!(
        out,
        "Dialogue: 0,0:00:00.00,9:59:59.99,Default,,{},{},{},,",
        layout.margin_l, layout.margin_r, layout.margin_v
    );

    // Emit initial placement override if needed.
    if layout.align.is_some() || layout.pos.is_some() {
        out.push('{');
        if let Some(an) = layout.align {
            let _ = write!(out, "\\an{an}");
        }
        if let Some((x, y)) = layout.pos {
            let _ = write!(out, "\\pos({x},{y})");
        }
        if matches!(cue.placement, Placement::Caption { .. }) {
            out.push_str(r"\q2");
        }
        out.push('}');
    }

    write_spans(out, &cue.spans, base);
    out.push('\n');
}

struct DialogueLayout {
    /// 0 means inherit from Style.
    margin_l: u32,
    margin_r: u32,
    margin_v: u32,
    align: Option<u8>,
    pos: Option<(u32, u32)>,
}

fn compute_layout(
    placement: Placement,
    size: (u32, u32),
    font_size: f32,
    default_margin_v: u32,
) -> DialogueLayout {
    match placement {
        Placement::Default(an) => DialogueLayout {
            margin_l: 0,
            margin_r: 0,
            margin_v: 0,
            align: an.filter(|&a| a != 2),
            pos: None,
        },
        // CC-D11: caption lines sit on the lower edge of their grid row.
        Placement::Caption {
            center,
            column,
            bottom,
        } => DialogueLayout {
            margin_l: 0,
            margin_r: 0,
            margin_v: 0,
            align: Some(if center { 2 } else { 1 }),
            pos: Some((
                ((0.1 + column * 0.025) * size.0 as f32).round() as u32,
                bottom.round() as u32,
            )),
        },
        Placement::Vtt(s) => compute_vtt_layout(s, size, font_size, default_margin_v),
    }
}

// TXT-D13: map WebVTT align, line, position, and size into ASS margins, \an, and \pos.
fn compute_vtt_layout(
    s: vtt::Settings,
    size: (u32, u32),
    font_size: f32,
    default_margin_v: u32,
) -> DialogueLayout {
    let (w, h) = size;
    let wf = w as f32;
    let hf = h as f32;
    let line_h = (font_size * 1.2).max(1.0);

    // Horizontal column: 0 = left, 1 = center, 2 = right.
    let h_col: u8 = match s.align {
        vtt::TextAlign::Left => 0,
        vtt::TextAlign::Center => 1,
        vtt::TextAlign::Right => 2,
    };

    // Horizontal box from position + size per WebVTT §7.2.
    let (margin_l, margin_r, box_left_px, box_right_px) =
        if s.position.is_some() || s.size.is_some() {
            let pos_align = s.position_align.unwrap_or(match s.align {
                vtt::TextAlign::Left => vtt::PosAlign::LineLeft,
                vtt::TextAlign::Center => vtt::PosAlign::Center,
                vtt::TextAlign::Right => vtt::PosAlign::LineRight,
            });
            let pos = s.position.unwrap_or(match s.align {
                vtt::TextAlign::Left => 0.0,
                vtt::TextAlign::Center => 50.0,
                vtt::TextAlign::Right => 100.0,
            });
            let max_size = match pos_align {
                vtt::PosAlign::LineLeft => 100.0 - pos,
                vtt::PosAlign::LineRight => pos,
                vtt::PosAlign::Center => 2.0 * pos.min(100.0 - pos),
            };
            let eff_size = s.size.unwrap_or(100.0).min(max_size).max(0.0);
            let x_start = match pos_align {
                vtt::PosAlign::LineLeft => pos,
                vtt::PosAlign::Center => pos - eff_size * 0.5,
                vtt::PosAlign::LineRight => pos - eff_size,
            }
            .clamp(0.0, 100.0);
            let x_end = (x_start + eff_size).clamp(x_start, 100.0);

            let mut ml = (x_start / 100.0 * wf).round() as u32;
            let mut mr = ((100.0 - x_end) / 100.0 * wf).round() as u32;
            // Ensure enough room inside the picture for at least one character width.
            let min_box = (font_size.ceil() as u32).min(w);
            let max_margins = w.saturating_sub(min_box);
            if ml.saturating_add(mr) > max_margins {
                let mut excess = ml.saturating_add(mr) - max_margins;
                let take_l = (excess / 2).min(ml);
                ml -= take_l;
                excess -= take_l;
                let take_r = excess.min(mr);
                mr -= take_r;
                excess -= take_r;
                ml = ml.saturating_sub(excess);
            }
            // In ASS, Dialogue MarginL/R = 0 means "inherit Style margin", so use >= 1.
            let ass_ml = ml.max(1);
            let ass_mr = mr.max(1);
            (ass_ml, ass_mr, ml, w.saturating_sub(mr))
        } else {
            let def_lr = (wf * 0.05).round() as u32;
            (0, 0, def_lr, w.saturating_sub(def_lr))
        };

    // Vertical placement from `line` and `line_align`.
    let max_v = h.saturating_sub(line_h.ceil() as u32);
    match s.line {
        None => {
            let an = 1 + h_col; // bottom row: 1, 2, 3
            DialogueLayout {
                margin_l,
                margin_r,
                margin_v: 0,
                align: (an != 2).then_some(an),
                pos: None,
            }
        }
        Some(vtt::LinePos::Percent(pct)) => {
            let pct = pct.clamp(0.0, 100.0);
            match s.line_align {
                vtt::LineAlign::Start => {
                    let an = 7 + h_col; // top row: 7, 8, 9
                    let mv = ((pct / 100.0 * hf).round() as u32).min(max_v).max(1);
                    DialogueLayout {
                        margin_l,
                        margin_r,
                        margin_v: mv,
                        align: Some(an),
                        pos: None,
                    }
                }
                vtt::LineAlign::End => {
                    let an = 1 + h_col; // bottom row: 1, 2, 3
                    let mv = (((100.0 - pct) / 100.0 * hf).round() as u32)
                        .min(max_v)
                        .max(1);
                    DialogueLayout {
                        margin_l,
                        margin_r,
                        margin_v: mv,
                        align: Some(an),
                        pos: None,
                    }
                }
                vtt::LineAlign::Center => {
                    let an = 4 + h_col; // middle row: 4, 5, 6
                    let half_line = ((line_h * 0.5).ceil() as u32).min(h / 2);
                    let y = ((pct / 100.0 * hf).round() as u32)
                        .clamp(half_line, h.saturating_sub(half_line));
                    let x = match s.align {
                        vtt::TextAlign::Left => box_left_px,
                        vtt::TextAlign::Center => (box_left_px + box_right_px) / 2,
                        vtt::TextAlign::Right => box_right_px,
                    };
                    DialogueLayout {
                        margin_l,
                        margin_r,
                        margin_v: 0,
                        align: Some(an),
                        pos: Some((x, y)),
                    }
                }
            }
        }
        Some(vtt::LinePos::Number(n)) => {
            let rounded = (n + 0.5).floor();
            if rounded >= 0.0 {
                let an = 7 + h_col; // top row
                let mv = ((rounded * line_h).round() as u32).min(max_v).max(1);
                DialogueLayout {
                    margin_l,
                    margin_r,
                    margin_v: mv,
                    align: Some(an),
                    pos: None,
                }
            } else {
                let an = 1 + h_col; // bottom row; line:-1 is bottom line
                let lines_up = (-rounded - 1.0).max(0.0);
                let mv = ((lines_up * line_h).round() as u32)
                    .saturating_add(default_margin_v)
                    .min(max_v)
                    .max(1);
                DialogueLayout {
                    margin_l,
                    margin_r,
                    margin_v: mv,
                    align: Some(an),
                    pos: None,
                }
            }
        }
    }
}

fn write_spans(out: &mut String, spans: &[Span], base: EmittedStyle) {
    let mut current = base;
    let mut line_has_text = false;
    let mut hidden = false;

    for span in spans {
        if span.text.is_empty() {
            continue;
        }
        let mut target = EmittedStyle {
            bold: base.bold || span.style.bold,
            italic: span.style.italic,
            underline: span.style.underline,
            strike: span.style.strike,
            color: span
                .style
                .color
                .map_or(base.color, |[r, g, b]| [r, g, b, 255]),
            bg: span.style.background.unwrap_or(base.bg),
        };

        // TXT-D06: emit explicit values for every changed attribute, never tagless resets.
        // CC-D12. Keep the exact advance of flashing letters, even in proportional fonts.
        if hidden && !span.hidden {
            out.push_str(r"{\alpha&H00&}");
            current.color[3] = 255;
            current.bg[3] = 255;
            if base.bg[3] != 255 {
                let _ = write!(out, "{{\\4a&H{:02X}&}}", 255 - base.bg[3]);
            }
        }
        // TXT-D18: any opacity would make them visible. What counts afterwards is written when they appear.
        if hidden && span.hidden {
            target.color[3] = current.color[3];
            target.bg[3] = current.bg[3];
        }
        if target != current {
            write_style_diff(out, current, target);
            current = target;
        }

        if span.hidden && !hidden {
            out.push_str(r"{\alpha&HFF&}");
        }
        hidden = span.hidden;

        // TXT-D05: escape literal characters so subtitle text cannot inject overrides or events.
        let mut chars = span.text.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    if !line_has_text {
                        out.push_str("\\h");
                    }
                    out.push_str("\\N");
                    line_has_text = false;
                }
                '\n' => {
                    if !line_has_text {
                        out.push_str("\\h");
                    }
                    out.push_str("\\N");
                    line_has_text = false;
                }
                '{' => {
                    out.push('(');
                    line_has_text = true;
                }
                '}' => {
                    out.push(')');
                    line_has_text = true;
                }
                '\\' => {
                    out.push('\\');
                    out.push('\u{2060}');
                    line_has_text = true;
                }
                '\0' => {
                    out.push('\u{FFFD}');
                    line_has_text = true;
                }
                _ => {
                    out.push(ch);
                    line_has_text = true;
                }
            }
        }
    }
}

fn write_style_diff(out: &mut String, cur: EmittedStyle, next: EmittedStyle) {
    out.push('{');
    if next.bold != cur.bold {
        let _ = write!(out, "\\b{}", u8::from(next.bold));
    }
    if next.italic != cur.italic {
        let _ = write!(out, "\\i{}", u8::from(next.italic));
    }
    if next.underline != cur.underline {
        let _ = write!(out, "\\u{}", u8::from(next.underline));
    }
    if next.strike != cur.strike {
        let _ = write!(out, "\\s{}", u8::from(next.strike));
    }
    if next.color[..3] != cur.color[..3] {
        let [r, g, b, _] = next.color;
        let _ = write!(out, "\\1c&H{b:02X}{g:02X}{r:02X}&");
    }
    if next.color[3] != cur.color[3] {
        let a = 255 - next.color[3];
        let _ = write!(out, "\\1a&H{a:02X}&");
    }
    if next.bg[..3] != cur.bg[..3] {
        let [r, g, b, _] = next.bg;
        let _ = write!(out, "\\3c&H{b:02X}{g:02X}{r:02X}&");
    }
    if next.bg[3] != cur.bg[3] {
        let a = 255 - next.bg[3];
        let _ = write!(out, "\\3a&H{a:02X}&");
    }
    out.push('}');
}

/// Formats `[r, g, b, a]` as ASS `&HAABBGGRR` (inverted alpha: `00` = opaque, `FF` = transparent).
fn ass_style_color([r, g, b, a]: [u8; 4]) -> String {
    let aa = 255 - a;
    format!("&H{aa:02X}{b:02X}{g:02X}{r:02X}")
}

fn finite_nonneg(value: f32, default: f32) -> f32 {
    if value.is_finite() && value >= 0.0 {
        value
    } else {
        default
    }
}

fn sanitize_font(font: &str) -> String {
    let cleaned: String = font
        .chars()
        .map(|c| match c {
            ',' | '\r' | '\n' | '\0' => ' ',
            _ => c,
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        "sans-serif".to_owned()
    } else {
        trimmed.to_owned()
    }
}

pub(crate) fn line_height(style: &TextStyle, height: u32) -> f32 {
    (finite_nonneg(style.size, 0.053) * height as f32)
        .round()
        .max(1.0)
}

// SPDX-License-Identifier: MPL-2.0
//! WebVTT cue settings and cue text parser per <https://www.w3.org/TR/webvtt1/>.
use super::{Placement, Span, SpanStyle, push_span_at};
use std::collections::HashMap;

/// Style overrides parsed from a WebVTT `STYLE` block (`::cue(.class) { ... }`).
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct ClassStyle {
    pub color: Option<[u8; 3]>,
    pub background: Option<[u8; 4]>,
    pub bold: Option<bool>,
    pub italic: Option<bool>,
    pub underline: Option<bool>,
}

/// Parses `::cue(.class)` rules from WebVTT `STYLE` blocks in track extradata.
pub(super) fn parse_style_blocks(extradata: &[u8]) -> HashMap<String, ClassStyle> {
    let mut map = HashMap::new();
    let text = String::from_utf8_lossy(extradata);
    let mut in_style = false;
    let mut block = String::new();

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            if in_style {
                parse_css_rules(&block, &mut map);
                block.clear();
                in_style = false;
            }
            continue;
        }
        if !in_style {
            if line == "STYLE" {
                in_style = true;
            }
            continue;
        }
        block.push_str(line);
        block.push('\n');
    }
    if in_style && !block.is_empty() {
        parse_css_rules(&block, &mut map);
    }
    map
}

fn parse_css_rules(css: &str, out: &mut HashMap<String, ClassStyle>) {
    let mut rest = css;
    while let Some(open) = rest.find('{') {
        let selector = rest[..open].trim();
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else {
            break;
        };
        let body = &after[..close];
        rest = &after[close + 1..];

        let mut parsed = ClassStyle::default();
        for decl in body.split(';') {
            let Some((k, v)) = decl.split_once(':') else {
                continue;
            };
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match key.as_str() {
                "color" => {
                    if let Some([r, g, b, _]) = parse_css_color(val) {
                        parsed.color = Some([r, g, b]);
                    }
                }
                "background" | "background-color" => {
                    if let Some(rgba) = parse_css_color(val) {
                        parsed.background = Some(rgba);
                    }
                }
                "font-weight" => {
                    if val.eq_ignore_ascii_case("bold")
                        || val.parse::<u16>().is_ok_and(|w| w >= 600)
                    {
                        parsed.bold = Some(true);
                    } else if val.eq_ignore_ascii_case("normal") {
                        parsed.bold = Some(false);
                    }
                }
                "font-style" => {
                    if val.eq_ignore_ascii_case("italic") || val.eq_ignore_ascii_case("oblique") {
                        parsed.italic = Some(true);
                    } else if val.eq_ignore_ascii_case("normal") {
                        parsed.italic = Some(false);
                    }
                }
                "text-decoration" => {
                    if val.to_ascii_lowercase().contains("underline") {
                        parsed.underline = Some(true);
                    } else if val.eq_ignore_ascii_case("none") {
                        parsed.underline = Some(false);
                    }
                }
                _ => {}
            }
        }

        for sel in selector.split(',') {
            let sel = sel.trim();
            let Some(inner) = sel.strip_prefix("::cue(").and_then(|s| s.strip_suffix(')')) else {
                continue;
            };
            let inner = inner.trim();
            let class = inner.strip_prefix("c.").or_else(|| inner.strip_prefix('.'));
            if let Some(name) = class
                && !name.is_empty()
                && !name.contains([' ', '.', ':', '#'])
            {
                let entry = out.entry(name.to_owned()).or_default();
                if parsed.color.is_some() {
                    entry.color = parsed.color;
                }
                if parsed.background.is_some() {
                    entry.background = parsed.background;
                }
                if parsed.bold.is_some() {
                    entry.bold = parsed.bold;
                }
                if parsed.italic.is_some() {
                    entry.italic = parsed.italic;
                }
                if parsed.underline.is_some() {
                    entry.underline = parsed.underline;
                }
            }
        }
    }
}

fn parse_css_color(val: &str) -> Option<[u8; 4]> {
    let v = val.trim();
    if let Some(hex) = v.strip_prefix('#') {
        if hex.len() == 3 {
            let b = hex.as_bytes();
            let d = |c: u8| -> Option<u8> {
                let n = (c as char).to_digit(16)? as u8;
                Some(n * 17)
            };
            return Some([d(b[0])?, d(b[1])?, d(b[2])?, 255]);
        }
        if hex.len() == 6 || hex.len() == 8 {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            let a = if hex.len() == 8 {
                u8::from_str_radix(&hex[6..8], 16).ok()?
            } else {
                255
            };
            return Some([r, g, b, a]);
        }
        return None;
    }
    if let Some(inner) = v
        .strip_prefix("rgb(")
        .or_else(|| v.strip_prefix("rgba("))
        .and_then(|s| s.strip_suffix(')'))
    {
        let parts: Vec<&str> = inner.split(',').map(str::trim).collect();
        if parts.len() == 3 || parts.len() == 4 {
            let r: u8 = parts[0].parse().ok()?;
            let g: u8 = parts[1].parse().ok()?;
            let b: u8 = parts[2].parse().ok()?;
            let a = if parts.len() == 4 {
                (parts[3].parse::<f32>().ok()?.clamp(0.0, 1.0) * 255.0).round() as u8
            } else {
                255
            };
            return Some([r, g, b, a]);
        }
        return None;
    }
    let lower = v.to_ascii_lowercase();
    if lower == "transparent" {
        return Some([0, 0, 0, 0]);
    }
    let [r, g, b] = default_color_class(&lower)?;
    Some([r, g, b, 255])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum TextAlign {
    Left,
    #[default]
    Center,
    Right,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PosAlign {
    LineLeft,
    Center,
    LineRight,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum LineAlign {
    #[default]
    Start,
    Center,
    End,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum LinePos {
    Number(f32),
    Percent(f32),
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub(crate) struct Settings {
    pub(super) align: TextAlign,
    pub(super) line: Option<LinePos>,
    pub(super) line_align: LineAlign,
    pub(super) position: Option<f32>,
    pub(super) position_align: Option<PosAlign>,
    pub(super) size: Option<f32>,
}

pub(super) fn parse(
    input: &str,
    settings_line: Option<&str>,
    styles: &HashMap<String, ClassStyle>,
) -> (Placement, Vec<Span>) {
    let settings = settings_line.map(parse_settings).unwrap_or_default();
    let spans = parse_cue_text(input, styles);
    (Placement::Vtt(settings), spans)
}

/// Parses WebVTT cue settings per §6.3.
fn parse_settings(input: &str) -> Settings {
    let mut s = Settings::default();
    for token in input.split([' ', '\t']) {
        let Some((name, value)) = token.split_once(':') else {
            continue;
        };
        if name.is_empty() || value.is_empty() {
            continue;
        }
        match name {
            "align" => match value {
                "start" | "left" => s.align = TextAlign::Left,
                "center" => s.align = TextAlign::Center,
                "end" | "right" => s.align = TextAlign::Right,
                _ => {}
            },
            "size" => {
                if let Some(pct) = parse_percentage(value) {
                    s.size = Some(pct);
                }
            }
            "position" => {
                let (colpos, colalign) = match value.split_once(',') {
                    Some((p, a)) => (p, Some(a)),
                    None => (value, None),
                };
                let Some(pct) = parse_percentage(colpos) else {
                    continue;
                };
                let align = match colalign {
                    None => None,
                    Some("line-left") => Some(PosAlign::LineLeft),
                    Some("center") => Some(PosAlign::Center),
                    Some("line-right") => Some(PosAlign::LineRight),
                    Some(_) => continue,
                };
                s.position = Some(pct);
                if align.is_some() {
                    s.position_align = align;
                }
            }
            "line" => {
                let (linepos, linealign) = match value.split_once(',') {
                    Some((p, a)) => (p, Some(a)),
                    None => (value, None),
                };
                let align = match linealign {
                    None => LineAlign::Start,
                    Some("start") => LineAlign::Start,
                    Some("center") => LineAlign::Center,
                    Some("end") => LineAlign::End,
                    Some(_) => continue,
                };
                if linepos.ends_with('%') {
                    if let Some(pct) = parse_percentage(linepos) {
                        s.line = Some(LinePos::Percent(pct));
                        s.line_align = align;
                    }
                } else if let Some(num) = parse_line_number(linepos) {
                    s.line = Some(LinePos::Number(num));
                    s.line_align = align;
                }
            }
            // Regions and vertical writing are intentionally ignored (TXT-D09).
            _ => {}
        }
    }
    s
}

/// WebVTT percentage string: digits, optional `.digits`, `%`, value in `0..=100`.
fn parse_percentage(s: &str) -> Option<f32> {
    let body = s.strip_suffix('%')?;
    if !is_unsigned_decimal(body) {
        return None;
    }
    let v: f32 = body.parse().ok()?;
    (v.is_finite() && (0.0..=100.0).contains(&v)).then_some(v)
}

/// WebVTT line number: optional `-`, digits, optional `.digits`.
fn parse_line_number(s: &str) -> Option<f32> {
    let body = s.strip_prefix('-').unwrap_or(s);
    if !is_unsigned_decimal(body) {
        return None;
    }
    let v: f32 = s.parse().ok()?;
    v.is_finite().then_some(v)
}

fn is_unsigned_decimal(s: &str) -> bool {
    if s.is_empty() {
        return false;
    }
    let mut parts = s.split('.');
    let int_part = parts.next().unwrap_or("");
    if int_part.is_empty() || !int_part.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    match parts.next() {
        None => true,
        Some(frac) => {
            !frac.is_empty() && frac.bytes().all(|b| b.is_ascii_digit()) && parts.next().is_none()
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TagKind {
    C,
    I,
    B,
    U,
    Ruby,
    Rt,
    V,
    Lang,
}

struct Node {
    kind: TagKind,
    color: Option<[u8; 3]>,
    background: Option<[u8; 4]>,
    bold: Option<bool>,
    italic: Option<bool>,
    underline: Option<bool>,
}

fn stack_style(stack: &[Node]) -> SpanStyle {
    let mut style = SpanStyle::default();
    for node in stack {
        match node.kind {
            TagKind::B => style.bold = true,
            TagKind::I => style.italic = true,
            TagKind::U => style.underline = true,
            _ => {}
        }
        if let Some(b) = node.bold {
            style.bold = b;
        }
        if let Some(i) = node.italic {
            style.italic = i;
        }
        if let Some(u) = node.underline {
            style.underline = u;
        }
        if node.color.is_some() {
            style.color = node.color;
        }
        if node.background.is_some() {
            style.background = node.background;
        }
    }
    style
}

/// Parses a WebVTT inline cue timestamp (`MM:SS.mmm` or `HH:MM:SS.mmm`) into microseconds.
fn parse_vtt_timestamp_us(tag: &str) -> Option<i64> {
    let (hms, ms_str) = tag.trim().split_once('.')?;
    if ms_str.len() != 3 || !ms_str.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let ms: i64 = ms_str.parse().ok()?;
    let mut parts = hms.split(':');
    let a = parts.next()?;
    let b = parts.next()?;
    let (h, m, s) = match parts.next() {
        None => {
            if a.len() < 2 || b.len() != 2 {
                return None;
            }
            (0i64, a.parse::<i64>().ok()?, b.parse::<i64>().ok()?)
        }
        Some(c) => {
            if parts.next().is_some() || a.len() < 2 || b.len() != 2 || c.len() != 2 {
                return None;
            }
            (
                a.parse::<i64>().ok()?,
                b.parse::<i64>().ok()?,
                c.parse::<i64>().ok()?,
            )
        }
    };
    if h < 0 || !(0..60).contains(&s) || (h > 0 && !(0..60).contains(&m)) || m < 0 {
        return None;
    }
    let total_ms = h
        .checked_mul(3_600_000)?
        .checked_add(m.checked_mul(60_000)?)?
        .checked_add(s * 1_000)?
        .checked_add(ms)?;
    total_ms.checked_mul(1_000)
}

/// Parses WebVTT cue text per §6.4, including inline `<MM:SS.mmm>` / `<HH:MM:SS.mmm>` reveal tags.
fn parse_cue_text(mut input: &str, styles: &HashMap<String, ClassStyle>) -> Vec<Span> {
    let mut stack: Vec<Node> = Vec::new();
    let mut spans: Vec<Span> = Vec::new();
    let mut text = String::new();
    let mut reveal_at: Option<i64> = None;

    while !input.is_empty() {
        let next = input.find(['<', '&']).unwrap_or(input.len());
        if next > 0 {
            text.push_str(&input[..next]);
            input = &input[next..];
            continue;
        }

        if let Some(after_amp) = input.strip_prefix('&') {
            // TXT-D12: decode HTML character reference.
            if let Some((decoded, rest)) = decode_char_ref(after_amp) {
                text.push(decoded);
                input = rest;
            } else {
                text.push('&');
                input = after_amp;
            }
            continue;
        }

        // Start of a tag `<...>`.
        let after_lt = &input[1..];
        let (tag_body, rest) = match after_lt.find('>') {
            Some(i) => (&after_lt[..i], &after_lt[i + 1..]),
            None => (after_lt, ""),
        };
        input = rest;

        if tag_body.is_empty() {
            continue;
        }
        // Inline WebVTT cue timestamp `<MM:SS.mmm>` / `<HH:MM:SS.mmm>` (karaoke / word reveal).
        if tag_body.as_bytes()[0].is_ascii_digit() {
            if let Some(ts_us) = parse_vtt_timestamp_us(tag_body) {
                push_span_at(&mut spans, stack_style(&stack), &text, reveal_at);
                text.clear();
                reveal_at = Some(ts_us);
            }
            continue;
        }

        if let Some(end_name) = tag_body.strip_prefix('/') {
            let Some(kind) = tag_kind(end_name) else {
                continue;
            };
            // TXT-D10: closing `rt` (directly or via `</ruby>`) appends `)`.
            if let Some(top) = stack.last() {
                if top.kind == kind {
                    if kind == TagKind::Rt {
                        text.push(')');
                    }
                    push_span_at(&mut spans, stack_style(&stack), &text, reveal_at);
                    text.clear();
                    stack.pop();
                } else if kind == TagKind::Ruby && top.kind == TagKind::Rt {
                    text.push(')');
                    push_span_at(&mut spans, stack_style(&stack), &text, reveal_at);
                    text.clear();
                    stack.pop();
                    stack.pop();
                }
            }
            continue;
        }

        // Start tag: `<name.class1.class2 annotation>`
        let head_end = tag_body
            .find([' ', '\t', '\n', '\x0c'])
            .unwrap_or(tag_body.len());
        let head = &tag_body[..head_end];
        let mut parts = head.split('.');
        let name = parts.next().unwrap_or("");
        let Some(kind) = tag_kind(name) else {
            continue;
        };
        // Per §6.4: `<rt>` only attaches when the current node is `<ruby>`.
        if kind == TagKind::Rt && stack.last().map(|n| n.kind) != Some(TagKind::Ruby) {
            continue;
        }

        // TXT-D11: default colour classes (clause 5) and STYLE block rules; last match wins.
        let mut color = None;
        let mut background = None;
        let mut bold = None;
        let mut italic = None;
        let mut underline = None;
        for class in parts {
            if let Some(c) = default_color_class(class) {
                color = Some(c);
            } else if let Some([r, g, b]) = default_bg_class(class) {
                background = Some([r, g, b, 255]);
            }
            if let Some(cs) = styles.get(class) {
                if cs.color.is_some() {
                    color = cs.color;
                }
                if cs.background.is_some() {
                    background = cs.background;
                }
                if cs.bold.is_some() {
                    bold = cs.bold;
                }
                if cs.italic.is_some() {
                    italic = cs.italic;
                }
                if cs.underline.is_some() {
                    underline = cs.underline;
                }
            }
        }

        push_span_at(&mut spans, stack_style(&stack), &text, reveal_at);
        text.clear();
        stack.push(Node {
            kind,
            color,
            background,
            bold,
            italic,
            underline,
        });
        if kind == TagKind::Rt {
            text.push('(');
        }
    }

    // Close any unclosed `<rt>` with `)`.
    if stack.iter().any(|n| n.kind == TagKind::Rt) {
        text.push(')');
    }
    push_span_at(&mut spans, stack_style(&stack), &text, reveal_at);
    spans
}

fn tag_kind(name: &str) -> Option<TagKind> {
    Some(match name {
        "c" => TagKind::C,
        "i" => TagKind::I,
        "b" => TagKind::B,
        "u" => TagKind::U,
        "ruby" => TagKind::Ruby,
        "rt" => TagKind::Rt,
        "v" => TagKind::V,
        "lang" => TagKind::Lang,
        _ => return None,
    })
}

// WebVTT Clause 5.1 default text colors.
fn default_color_class(class: &str) -> Option<[u8; 3]> {
    Some(match class {
        "white" => [255, 255, 255],
        "lime" => [0, 255, 0],
        "cyan" => [0, 255, 255],
        "red" => [255, 0, 0],
        "yellow" => [255, 255, 0],
        "magenta" => [255, 0, 255],
        "blue" => [0, 0, 255],
        "black" => [0, 0, 0],
        _ => return None,
    })
}

// WebVTT Clause 5.2 default text background colors.
fn default_bg_class(class: &str) -> Option<[u8; 3]> {
    let rest = class.strip_prefix("bg_")?;
    default_color_class(rest)
}

fn decode_char_ref(s: &str) -> Option<(char, &str)> {
    let semi = s.find(';')?;
    if semi == 0 || semi > 16 {
        return None;
    }
    let entity = &s[..semi];
    let rest = &s[semi + 1..];
    if let Some(num) = entity.strip_prefix('#') {
        let code = if let Some(hex) = num.strip_prefix(['x', 'X']) {
            if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                return None;
            }
            u32::from_str_radix(hex, 16).ok()?
        } else {
            if num.is_empty() || !num.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            num.parse::<u32>().ok()?
        };
        let ch = match code {
            0 => '\u{FFFD}',
            c => char::from_u32(c).unwrap_or('\u{FFFD}'),
        };
        return Some((ch, rest));
    }
    let ch = match entity {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "nbsp" => '\u{00A0}',
        "lrm" => '\u{200E}',
        "rlm" => '\u{200F}',
        "quot" => '"',
        "apos" => '\'',
        "copy" => '\u{00A9}',
        "mdash" => '\u{2014}',
        "ndash" => '\u{2013}',
        "hellip" => '\u{2026}',
        "lsquo" => '\u{2018}',
        "rsquo" => '\u{2019}',
        "ldquo" => '\u{201C}',
        "rdquo" => '\u{201D}',
        _ => return None,
    };
    Some((ch, rest))
}

// SPDX-License-Identifier: MPL-2.0
//! WebVTT cue settings and cue text parser per <https://www.w3.org/TR/webvtt1/>.
use super::{Placement, Span, SpanStyle, push_span};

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

pub(super) fn parse(input: &str, settings_line: Option<&str>) -> (Placement, Vec<Span>) {
    let settings = settings_line.map(parse_settings).unwrap_or_default();
    let spans = parse_cue_text(input);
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
    background: Option<[u8; 3]>,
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
        if node.color.is_some() {
            style.color = node.color;
        }
        if let Some([r, g, b]) = node.background {
            style.background = Some([r, g, b, 255]);
        }
    }
    style
}

/// Parses WebVTT cue text per §6.4.
fn parse_cue_text(mut input: &str) -> Vec<Span> {
    let mut stack: Vec<Node> = Vec::new();
    let mut spans: Vec<Span> = Vec::new();
    let mut text = String::new();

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
        // TXT-D10: timestamp tags `<00:01.000>` start with an ASCII digit and are ignored.
        if tag_body.as_bytes()[0].is_ascii_digit() {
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
                    push_span(&mut spans, stack_style(&stack), &text);
                    text.clear();
                    stack.pop();
                } else if kind == TagKind::Ruby && top.kind == TagKind::Rt {
                    text.push(')');
                    push_span(&mut spans, stack_style(&stack), &text);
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

        // TXT-D11: default colour classes (clause 5); last matching class wins.
        let mut color = None;
        let mut background = None;
        for class in parts {
            if let Some(c) = default_color_class(class) {
                color = Some(c);
            } else if let Some(bg) = default_bg_class(class) {
                background = Some(bg);
            }
        }

        push_span(&mut spans, stack_style(&stack), &text);
        text.clear();
        stack.push(Node {
            kind,
            color,
            background,
        });
        if kind == TagKind::Rt {
            text.push('(');
        }
    }

    // Close any unclosed `<rt>` with `)`.
    if stack.iter().any(|n| n.kind == TagKind::Rt) {
        text.push(')');
    }
    push_span(&mut spans, stack_style(&stack), &text);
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

// SPDX-License-Identifier: MPL-2.0
//! SRT cue text parser.
use super::{Placement, Span, SpanStyle, push_span};

#[derive(Default)]
struct State {
    bold: usize,
    italic: usize,
    underline: usize,
    strike: usize,
    colors: Vec<Option<[u8; 3]>>,
}

impl State {
    fn style(&self) -> SpanStyle {
        SpanStyle {
            bold: self.bold > 0,
            italic: self.italic > 0,
            underline: self.underline > 0,
            strike: self.strike > 0,
            color: self.colors.iter().rev().find_map(|&c| c),
            background: None,
        }
    }
}

pub(super) fn parse(mut input: &str) -> (Placement, Vec<Span>) {
    let mut state = State::default();
    let mut spans = Vec::new();
    let mut align: Option<u8> = None;
    let mut text = String::new();

    while !input.is_empty() {
        let next_special = input.find(['<', '{']).unwrap_or(input.len());
        if next_special > 0 {
            text.push_str(&input[..next_special]);
            input = &input[next_special..];
            continue;
        }

        // TXT-D08: `{\an1}`..`{\an9}` sets alignment; other `{\...}` blocks are removed.
        if input.starts_with("{\\")
            && let Some((block, rest)) = input[1..].split_once('}')
        {
            if align.is_none() {
                align = parse_an(block);
            }
            input = rest;
            continue;
        }

        // TXT-D07: SRT tags `<b> <i> <u> <s> <font color="...">`; unknown tags stay as text.
        if let Some(after_lt) = input.strip_prefix('<')
            && let Some((tag, rest)) = after_lt.split_once(['<', '>'])
            && after_lt.as_bytes()[tag.len()] == b'>'
            && let Some(action) = parse_tag(tag)
        {
            push_span(&mut spans, state.style(), &text);
            text.clear();
            apply_action(&mut state, action);
            input = rest;
            continue;
        }

        // Literal `<` or `{`.
        let ch = input.chars().next().unwrap();
        text.push(ch);
        input = &input[ch.len_utf8()..];
    }

    push_span(&mut spans, state.style(), &text);
    (Placement::Default(align), spans)
}

enum Action {
    Bold(bool),
    Italic(bool),
    Underline(bool),
    Strike(bool),
    FontOpen(Option<[u8; 3]>),
    FontClose,
}

fn apply_action(state: &mut State, action: Action) {
    match action {
        Action::Bold(true) => state.bold = state.bold.saturating_add(1),
        Action::Bold(false) => state.bold = state.bold.saturating_sub(1),
        Action::Italic(true) => state.italic = state.italic.saturating_add(1),
        Action::Italic(false) => state.italic = state.italic.saturating_sub(1),
        Action::Underline(true) => state.underline = state.underline.saturating_add(1),
        Action::Underline(false) => state.underline = state.underline.saturating_sub(1),
        Action::Strike(true) => state.strike = state.strike.saturating_add(1),
        Action::Strike(false) => state.strike = state.strike.saturating_sub(1),
        Action::FontOpen(color) => state.colors.push(color),
        Action::FontClose => {
            state.colors.pop();
        }
    }
}

fn parse_tag(raw: &str) -> Option<Action> {
    let s = raw.trim_ascii();
    let (closing, rest) = match s.strip_prefix('/') {
        Some(r) => (true, r.trim_ascii_start()),
        None => (false, s),
    };
    let name_len = rest
        .find(|c: char| c.is_ascii_whitespace() || c == '/')
        .unwrap_or(rest.len());
    let (name, attrs) = rest.split_at(name_len);
    let attrs_trimmed = attrs.trim_ascii();

    if name.eq_ignore_ascii_case("b") && attrs_trimmed.is_empty() {
        return Some(Action::Bold(!closing));
    }
    if name.eq_ignore_ascii_case("i") && attrs_trimmed.is_empty() {
        return Some(Action::Italic(!closing));
    }
    if name.eq_ignore_ascii_case("u") && attrs_trimmed.is_empty() {
        return Some(Action::Underline(!closing));
    }
    if name.eq_ignore_ascii_case("s") && attrs_trimmed.is_empty() {
        return Some(Action::Strike(!closing));
    }
    if name.eq_ignore_ascii_case("font") {
        if closing {
            return attrs_trimmed.is_empty().then_some(Action::FontClose);
        }
        return Some(Action::FontOpen(parse_font_color(attrs_trimmed)));
    }
    None
}

fn parse_font_color(mut attrs: &str) -> Option<[u8; 3]> {
    while !attrs.is_empty() {
        attrs = attrs.trim_ascii_start();
        let name_end = attrs
            .find(|c: char| c == '=' || c.is_ascii_whitespace())
            .unwrap_or(attrs.len());
        let name = &attrs[..name_end];
        attrs = attrs[name_end..].trim_ascii_start();
        let Some(after_eq) = attrs.strip_prefix('=') else {
            // Attribute without value: skip it.
            continue;
        };
        attrs = after_eq.trim_ascii_start();
        let (val, rest) = if let Some(q) = attrs.strip_prefix('"') {
            match q.split_once('"') {
                Some((v, r)) => (v, r),
                None => (q, ""),
            }
        } else if let Some(q) = attrs.strip_prefix('\'') {
            match q.split_once('\'') {
                Some((v, r)) => (v, r),
                None => (q, ""),
            }
        } else {
            let end = attrs
                .find(|c: char| c.is_ascii_whitespace())
                .unwrap_or(attrs.len());
            (&attrs[..end], &attrs[end..])
        };
        attrs = rest;
        if name.eq_ignore_ascii_case("color") {
            return parse_color(val.trim_ascii());
        }
    }
    None
}

fn parse_color(s: &str) -> Option<[u8; 3]> {
    if let Some(hex) = s.strip_prefix('#') {
        if hex.len() == 6 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            let r = u8::from_str_radix(&hex[0..2], 16).ok()?;
            let g = u8::from_str_radix(&hex[2..4], 16).ok()?;
            let b = u8::from_str_radix(&hex[4..6], 16).ok()?;
            return Some([r, g, b]);
        }
        if hex.len() == 3 && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
            let r = u8::from_str_radix(&hex[0..1], 16).ok()? * 17;
            let g = u8::from_str_radix(&hex[1..2], 16).ok()? * 17;
            let b = u8::from_str_radix(&hex[2..3], 16).ok()? * 17;
            return Some([r, g, b]);
        }
        return None;
    }
    named_color(s)
}

fn named_color(s: &str) -> Option<[u8; 3]> {
    let lower = s.to_ascii_lowercase();
    Some(match lower.as_str() {
        "black" => [0x00, 0x00, 0x00],
        "silver" => [0xC0, 0xC0, 0xC0],
        "gray" | "grey" => [0x80, 0x80, 0x80],
        "white" => [0xFF, 0xFF, 0xFF],
        "maroon" => [0x80, 0x00, 0x00],
        "red" => [0xFF, 0x00, 0x00],
        "purple" => [0x80, 0x00, 0x80],
        "fuchsia" | "magenta" => [0xFF, 0x00, 0xFF],
        "green" => [0x00, 0x80, 0x00],
        "lime" => [0x00, 0xFF, 0x00],
        "olive" => [0x80, 0x80, 0x00],
        "yellow" => [0xFF, 0xFF, 0x00],
        "navy" => [0x00, 0x00, 0x80],
        "blue" => [0x00, 0x00, 0xFF],
        "teal" => [0x00, 0x80, 0x80],
        "aqua" | "cyan" => [0x00, 0xFF, 0xFF],
        "orange" => [0xFF, 0xA5, 0x00],
        "pink" => [0xFF, 0xC0, 0xCB],
        "gold" => [0xFF, 0xD7, 0x00],
        "brown" => [0xA5, 0x2A, 0x2A],
        "violet" => [0xEE, 0x82, 0xEE],
        "indigo" => [0x4B, 0x00, 0x82],
        "lightblue" => [0xAD, 0xD8, 0xE6],
        "lightgreen" => [0x90, 0xEE, 0x90],
        "lightgray" | "lightgrey" => [0xD3, 0xD3, 0xD3],
        "darkgray" | "darkgrey" => [0xA9, 0xA9, 0xA9],
        "darkred" => [0x8B, 0x00, 0x00],
        "darkblue" => [0x00, 0x00, 0x8B],
        "darkgreen" => [0x00, 0x64, 0x00],
        _ => return None,
    })
}

fn parse_an(block: &str) -> Option<u8> {
    for cmd in block.split('\\').skip(1) {
        if let Some(rest) = cmd.strip_prefix("an") {
            let trimmed = rest.trim_ascii();
            if trimmed.len() == 1 {
                let b = trimmed.as_bytes()[0];
                if (b'1'..=b'9').contains(&b) {
                    return Some(b - b'0');
                }
            }
        }
    }
    None
}

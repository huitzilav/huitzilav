// SPDX-License-Identifier: MPL-2.0
//! Plain ASS text extractor: strips override blocks and drawings, keeping only the words.
use super::{Placement, Span, SpanStyle, push_span};

// TXT-D14: matches `clean()` in `player/src/subtitles.rs`.
pub(super) fn parse(input: &str) -> (Placement, Vec<Span>) {
    let mut input = input.splitn(9, ',').nth(8).unwrap_or_default();
    let mut out = String::new();
    let mut drawing = false;
    let mut braces = true;

    while let Some(ch) = input.chars().next() {
        input = &input[ch.len_utf8()..];
        if braces && ch == '{' {
            if let Some((block, rest)) = input.split_once('}') {
                for cmd in block.split('\\').skip(1) {
                    if let Some(n) = cmd
                        .strip_prefix('p')
                        .and_then(|s| s.trim().parse::<u32>().ok())
                    {
                        drawing = n > 0;
                    }
                }
                input = rest;
                continue;
            }
            braces = false;
        }
        if drawing {
            continue;
        }
        if ch == '\\'
            && let Some(&c @ (b'N' | b'n' | b'h')) = input.as_bytes().first()
        {
            out.push(if c == b'h' { ' ' } else { '\n' });
            input = &input[1..];
            continue;
        }
        out.push(ch);
    }

    let mut spans = Vec::new();
    push_span(&mut spans, SpanStyle::default(), &out);
    (Placement::Default(None), spans)
}

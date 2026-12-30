// SPDX-License-Identifier: MPL-2.0
//! Plain ASS text extractor: strips override blocks and drawings, keeping only the words,
//! plus lifting `[Events]` `Dialogue:` lines embedded inside Matroska `CodecPrivate`.
use super::{Placement, Span, SpanStyle, push_span};

/// Maximum bytes of `[Events]` dialogue text lifted from `CodecPrivate` (4 MiB).
const MAX_HEADER_EVENT_BYTES: usize = 4 << 20;

/// One `Dialogue:` line lifted from an ASS track's `[Events]` header, in Matroska block form.
pub(crate) struct HeaderEvent {
    pub start_us: i64,
    pub end_us: i64,
    pub block: Vec<u8>,
}

/// Lifts `[Events]` `Dialogue:` lines embedded in an ASS track's `CodecPrivate` header.
pub(crate) fn lift_header_events(extradata: &[u8]) -> Vec<HeaderEvent> {
    let text = String::from_utf8_lossy(extradata);
    let mut in_events = false;
    let mut fields: Vec<&str> = Vec::new();
    let mut out = Vec::new();
    let mut lifted_bytes = 0usize;

    for raw_line in text.lines() {
        let line = raw_line.trim();
        if line.starts_with('[') && line.ends_with(']') {
            in_events = line.eq_ignore_ascii_case("[Events]");
            continue;
        }
        if !in_events {
            continue;
        }
        if let Some(fmt) = line
            .strip_prefix("Format:")
            .or_else(|| line.strip_prefix("format:"))
        {
            fields = fmt.split(',').map(str::trim).collect();
            continue;
        }
        let Some(body) = line
            .strip_prefix("Dialogue:")
            .or_else(|| line.strip_prefix("dialogue:"))
        else {
            continue;
        };
        if fields.is_empty() {
            fields = vec![
                "Layer", "Start", "End", "Style", "Name", "MarginL", "MarginR", "MarginV",
                "Effect", "Text",
            ];
        }
        let cols: Vec<&str> = body.trim_start().splitn(fields.len(), ',').collect();
        if cols.len() < fields.len() {
            continue;
        }
        let col = |name: &str| {
            fields
                .iter()
                .position(|f| f.eq_ignore_ascii_case(name))
                .and_then(|i| cols.get(i).copied())
                .map(str::trim)
                .unwrap_or("")
        };
        let (Some(start_us), Some(end_us)) =
            (parse_ass_time(col("Start")), parse_ass_time(col("End")))
        else {
            continue;
        };
        if end_us <= start_us {
            continue;
        }
        // Matroska ASS block format: ReadOrder,Layer,Style,Name,MarginL,MarginR,MarginV,Effect,Text
        let text_col = fields
            .iter()
            .position(|f| f.eq_ignore_ascii_case("Text"))
            .and_then(|i| cols.get(i).copied())
            .unwrap_or("");
        let block = format!(
            "{},{},{},{},{},{},{},{},{}",
            out.len(),
            col("Layer"),
            col("Style"),
            col("Name"),
            col("MarginL"),
            col("MarginR"),
            col("MarginV"),
            col("Effect"),
            text_col
        );
        lifted_bytes += block.len();
        if lifted_bytes > MAX_HEADER_EVENT_BYTES {
            break;
        }
        out.push(HeaderEvent {
            start_us,
            end_us,
            block: block.into_bytes(),
        });
    }
    out
}

fn parse_ass_time(s: &str) -> Option<i64> {
    let mut parts = s.split(':');
    let h: i64 = parts.next()?.trim().parse().ok()?;
    let m: i64 = parts.next()?.trim().parse().ok()?;
    let sec_part = parts.next()?.trim();
    let (s_str, cs_str) = sec_part.split_once('.').unwrap_or((sec_part, "0"));
    let sec: i64 = s_str.parse().ok()?;
    let cs: i64 = cs_str.get(..cs_str.len().min(2))?.parse().ok()?;
    let cs_scaled = if cs_str.len() == 1 { cs * 10 } else { cs };
    Some(((h * 3600 + m * 60 + sec) * 100 + cs_scaled) * 10_000)
}

// TXT-D14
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
                    // Bare `\p` (no digits) ends drawing; `\p1` or `\p 1` (even inside `\t(...)`)
                    // enables drawing.
                    let clean = cmd.trim_end_matches(')');
                    if let Some(arg) = clean.strip_prefix('p') {
                        let arg = arg.trim();
                        if arg.is_empty() {
                            drawing = false;
                        } else if let Ok(n) = arg.parse::<u32>() {
                            drawing = n > 0;
                        }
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

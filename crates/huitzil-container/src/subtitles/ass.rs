// SPDX-License-Identifier: MPL-2.0
use super::*;
mod fonts;
mod names;
pub(super) use fonts::Fonts;
pub use names::{event_font_names, header_font_names};

pub(super) fn signature<'a>(mut lines: impl Iterator<Item = &'a str>) -> bool {
    lines
        .find(|l| !l.trim().is_empty() && !l.trim().starts_with(';'))
        .is_some_and(|l| l.trim().eq_ignore_ascii_case("[Script Info]"))
}
fn styles(s: &str) -> bool {
    s.eq_ignore_ascii_case("[V4 Styles]") || s.eq_ignore_ascii_case("[V4+ Styles]")
}
fn section(s: &str) -> bool {
    styles(s)
        || [
            "[Script Info]",
            "[Events]",
            "[Fonts]",
            "[Graphics]",
            "[Aegisub Project Garbage]",
            "[Aegisub Extradata]",
        ]
        .iter()
        .any(|x| s.eq_ignore_ascii_case(x))
}
fn field(line: &str) -> (&str, &str) {
    line.split_once(':')
        .map_or(("", ""), |(k, v)| (k.trim(), v.trim_start()))
}

const STANDARD: &str = "Layer,Start,End,Style,Name,MarginL,MarginR,MarginV,Effect,Text";
struct Layout {
    // Canonical field to file column. A missing column never matches a file index.
    indices: [usize; 10],
    marked: bool,
}
impl Layout {
    fn new(format: &str) -> Self {
        let mut indices = [usize::MAX; 10];
        let mut marked = false;
        for (i, name) in format.split(',').map(str::trim).enumerate() {
            if name.eq_ignore_ascii_case("Marked") {
                marked = true;
                indices[0] = i
            } else if let Some(j) = STANDARD
                .split(',')
                .position(|n| n.eq_ignore_ascii_case(name))
            {
                indices[j] = i
            }
        }
        Self { indices, marked }
    }
    fn dialogue(&self, line: &str, order: usize, pos: u64) -> Result<Option<Event>, Error> {
        let mut values = [""; 10];
        let mut rest = line;
        for i in 0..self.indices[9] {
            let Some((value, next)) = rest.split_once(',') else {
                return Ok(None);
            };
            if let Some(j) = self.indices.iter().position(|n| *n == i) {
                values[j] = value.trim()
            }
            rest = next;
        }
        values[9] = rest;
        if self.marked || values[0].starts_with("Marked=") || values[0].is_empty() {
            values[0] = "0"
        }
        let time = |s: &str| {
            parse::timestamp(s, false)
                .filter(|(_, tail)| tail.is_empty())
                .map(|x| x.0)
        };
        let (Some(start), Some(end)) = (time(values[1]), time(values[2])) else {
            return Ok(None);
        };
        if end < start {
            return Ok(None);
        }
        let mut data = Vec::new();
        data.try_reserve(line.len() + 32).map_err(oom)?;
        use std::io::Write;
        write!(data, "{order}").map_err(|_| Error::Alloc("read order".into()))?;
        for i in [0, 3, 4, 5, 6, 7, 8, 9] {
            data.push(b',');
            data.extend_from_slice(values[i].as_bytes())
        }
        Ok(Some(Event {
            addition: Vec::new(),
            start,
            end,
            pos,
            data,
        }))
    }
}

fn header(out: &mut Vec<u8>, line: &str) -> Result<(), Error> {
    out.try_reserve(line.len() + 1).map_err(oom)?;
    out.extend_from_slice(line.as_bytes());
    out.push(b'\n');
    Ok(())
}

pub(super) fn parse(text: &Text<'_>, limits: Limits) -> Result<Parsed, Error> {
    if !signature(text.lines().map(|x| x.1)) {
        return Err(Error::Data("missing Script Info".into()));
    }
    let mut result = Parsed::default();
    if let Some(rule) = text.fallback {
        result.diagnostic(rule, 0)?
    }
    // Keep the Events preamble separate until all later style sections have arrived.
    let mut events_header = Vec::new();
    let mut current = "";
    let ssa = text
        .lines()
        .any(|(_, l)| l.trim().eq_ignore_ascii_case("[V4 Styles]"));
    let mut layout = Layout::new(STANDARD);
    let mut order = 0;
    let mut before_event = true;
    let mut font = fonts::Pending::default();
    for (pos, line) in text.lines() {
        let s = line.trim();
        let is_section = section(s)
            || (!current.eq_ignore_ascii_case("[Fonts]") && s.starts_with('[') && s.ends_with(']'));
        if is_section {
            font.finish(&mut result, &limits)?;
            current = s;
            if current.eq_ignore_ascii_case("[Events]") {
                before_event = true;
                layout = Layout::new(STANDARD);
                layout.marked = ssa;
            }
        }
        if current.eq_ignore_ascii_case("[Fonts]") {
            if !is_section {
                font.line(line, pos, &mut result, &limits)?
            }
        } else if current.eq_ignore_ascii_case("[Graphics]") {
            continue;
        } else if current.eq_ignore_ascii_case("[Events]") {
            let (key, value) = field(line);
            if key.eq_ignore_ascii_case("Format") {
                layout = Layout::new(value)
            } else if !is_section && !s.is_empty() && !s.starts_with(';') {
                before_event = false
            }
            if before_event {
                header(&mut events_header, line)?
            }
            if key.eq_ignore_ascii_case("Dialogue") {
                let event = layout.dialogue(value, order, pos)?;
                order += 1;
                if let Some(event) = event {
                    if result.events.len() >= limits.max_text_subtitle_events
                        || event.data.len() as u64 > limits.max_packet_size
                    {
                        return Err(Error::Limit("ASS events".into()));
                    }
                    result.events.try_reserve(1).map_err(oom)?;
                    result.events.push(event)
                } else {
                    result.diagnostic("SUB-D13", pos)?
                }
            }
        } else {
            header(&mut result.extra, line)?
        }
    }
    font.finish(&mut result, &limits)?;
    result.extra.try_reserve(events_header.len()).map_err(oom)?;
    result.extra.extend(events_header);
    Ok(result)
}

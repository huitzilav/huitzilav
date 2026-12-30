// SPDX-License-Identifier: MPL-2.0
use super::*;

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}
fn pair(s: &str) -> Option<i64> {
    (s.len() == 2 && digits(s)).then_some(())?;
    s.parse().ok().filter(|n| *n < 60)
}
pub(super) fn timestamp(s: &str, vtt: bool) -> Option<(i64, &str)> {
    let (clock, tail) = if vtt {
        s.split_once('.')?
    } else {
        s.split_once([',', '.'])?
    };
    let n = tail.bytes().take_while(u8::is_ascii_digit).count();
    if !(1..=3).contains(&n) || vtt && n != 3 {
        return None;
    }
    let ms = tail[..n].parse::<i64>().ok()? * 10i64.pow(3 - n as u32);
    let (left, seconds) = clock.rsplit_once(':')?;
    let (hours, minutes) = if let Some((h, m)) = left.split_once(':') {
        if !digits(h) {
            return None;
        }
        (h.parse::<i64>().ok()?, pair(m)?)
    } else if vtt {
        (0, pair(left)?)
    } else {
        return None;
    };
    let time = hours
        .checked_mul(3600000)?
        .checked_add(minutes * 60000 + pair(seconds)? * 1000 + ms)?;
    Some((time, &tail[n..]))
}

fn timing(line: &str, vtt: bool) -> Option<(i64, i64, &str)> {
    let (left, right) = line.split_once("-->")?;
    let (start, rest) = timestamp(left.trim_ascii(), vtt)?;
    if !rest.is_empty() {
        return None;
    }
    let (end, settings) = timestamp(right.trim_ascii(), vtt)?;
    if !vtt && !settings.is_empty() && !settings.starts_with(char::is_whitespace) {
        return None;
    }
    Some((start, end, settings.trim_ascii()))
}
fn signature(line: &str) -> bool {
    line.strip_prefix("WEBVTT")
        .is_some_and(|s| s.is_empty() || s.starts_with([' ', '\t']))
}

pub(crate) fn detect(bytes: &[u8]) -> Option<&'static str> {
    let prefix = &bytes[..bytes.len().min(4096)];
    // Only ASCII grammar is inspected. Malformed payload bytes need no code-page guess.
    let text = Text::decode(prefix, true, None).ok()?;
    let lines = text.lines().map(|(_, line)| line);
    #[cfg(feature = "ass")]
    if ass::signature(lines.clone()) {
        return Some("ass");
    }
    #[cfg(any(feature = "webvtt", feature = "srt"))]
    let mut lines = lines;
    #[cfg(any(feature = "webvtt", feature = "srt"))]
    let first = lines.next()?;
    #[cfg(feature = "webvtt")]
    if signature(first) {
        return Some("webvtt");
    }
    #[cfg(feature = "srt")]
    {
        let mut lines = std::iter::once(first)
            .chain(lines)
            .skip_while(|s| s.trim_ascii().is_empty());
        let mut line = lines.next()?;
        if digits(line.trim_ascii()) {
            line = lines.next()?
        }
        timing(line, false)?;
        Some("srt")
    }
    #[cfg(not(feature = "srt"))]
    None
}

fn append(out: &mut Vec<u8>, line: &str) -> Result<(), Error> {
    out.try_reserve(line.len().saturating_add(1)).map_err(oom)?;
    if !out.is_empty() {
        out.push(b'\n')
    }
    out.extend_from_slice(line.as_bytes());
    Ok(())
}

/// SUB-D27: counts the times inside a cue from its start, as in Matroska. The result is never longer.
fn relative_word_times(data: Vec<u8>, start: i64) -> Result<Vec<u8>, Error> {
    let Some(mut text) = str::from_utf8(&data).ok().filter(|t| t.contains('<')) else {
        return Ok(data);
    };
    let mut out = String::new();
    out.try_reserve_exact(text.len()).map_err(oom)?;
    while let Some((before, rest)) = text.split_once('<') {
        out.push_str(before);
        out.push('<');
        text = rest;
        if let Some((tag, after)) = rest.split_once('>')
            && let Some((time, "")) = timestamp(tag, true)
        {
            let ms = (time - start).max(0);
            let (hours, minutes) = (ms / 3_600_000, ms / 60_000 % 60);
            if hours > 0 {
                out.push_str(&format!("{hours:02}:"));
            }
            out.push_str(&format!(
                "{minutes:02}:{:02}.{:03}>",
                ms / 1000 % 60,
                ms % 1000
            ));
            text = after;
        }
    }
    out.push_str(text);
    Ok(out.into_bytes())
}

pub(super) fn parse(text: &Text<'_>, vtt: bool, limits: Limits) -> Result<Parsed, Error> {
    let mut result = Parsed::default();
    let mut lines = text.lines().peekable();
    if let Some(rule) = text.fallback {
        result.diagnostic(rule, 0)?
    }
    if vtt {
        let (_, first) = lines
            .next()
            .filter(|(_, s)| signature(s))
            .ok_or_else(|| Error::Data("missing WEBVTT signature".into()))?;
        append(&mut result.extra, first)?;
        while let Some((pos, line)) = lines.next_if(|(_, s)| !s.is_empty() && !s.contains("-->")) {
            if line.starts_with("X-TIMESTAMP-MAP") {
                result.diagnostic("SUB-D05", pos)?
            } else {
                append(&mut result.extra, line)?
            }
        }
    }
    let mut seen_cue = false;
    let blank = |s: &str| {
        if vtt {
            s.is_empty()
        } else {
            s.trim_ascii().is_empty()
        }
    };
    while let Some((mut pos, mut line)) = lines.next() {
        if blank(line) {
            continue;
        }
        if vtt && !line.contains("-->") && !lines.peek().is_some_and(|(_, s)| s.contains("-->")) {
            let metadata = !seen_cue
                && matches!(line.trim_ascii_end(), "STYLE" | "REGION")
                && lines.peek().is_some_and(|(_, s)| !s.is_empty());
            if metadata {
                append(&mut result.extra, "")?;
                append(&mut result.extra, line)?;
            } else if line != "NOTE" && !line.starts_with("NOTE ") && !line.starts_with("NOTE\t") {
                result.diagnostic("SUB-D03", pos)?;
            }
            while let Some((_, s)) = lines.next_if(|(_, s)| !s.is_empty() && !s.contains("-->")) {
                if metadata {
                    append(&mut result.extra, s)?
                }
            }
            continue;
        }
        let identifier = if vtt && !line.contains("-->") {
            line
        } else {
            ""
        };
        if (vtt && !line.contains("-->")) || (!vtt && digits(line.trim_ascii())) {
            let Some(next) = lines.next() else {
                result.diagnostic("SUB-D03", pos)?;
                break;
            };
            (pos, line) = next;
        }
        let Some((start, end, settings)) = timing(line, vtt).filter(|(a, b, _)| b >= a) else {
            result.diagnostic("SUB-D03", pos)?;
            continue;
        };
        seen_cue = true;
        let mut data = Vec::new();
        while let Some(&(_, s)) = lines.peek() {
            if blank(s) || (vtt && s.contains("-->")) {
                break;
            }
            if !vtt
                && digits(s.trim_ascii())
                && lines
                    .clone()
                    .nth(1)
                    .is_some_and(|(_, t)| timing(t, false).is_some())
            {
                break;
            }
            if (data.len() as u64)
                .saturating_add(s.len() as u64)
                .saturating_add(u64::from(!data.is_empty()))
                > limits.max_packet_size
            {
                return Err(Error::Limit("subtitle packet size".into()));
            }
            append(&mut data, s)?;
            lines.next();
        }
        if data.is_empty() {
            continue;
        }
        if vtt {
            data = relative_word_times(data, start)?;
        }
        if result.events.len() >= limits.max_text_subtitle_events {
            return Err(Error::Limit("text subtitle events".into()));
        }
        result.events.try_reserve(1).map_err(oom)?;
        // SUB-D04: draft-ietf-cellar-codec §5.4.4.
        let mut addition = Vec::new();
        if vtt && (!identifier.is_empty() || !settings.is_empty()) {
            let size = settings.len() + identifier.len() + 2;
            if size as u64 > limits.max_packet_size || limits.max_block_additions == 0 {
                return Err(Error::Limit("subtitle addition".into()));
            }
            addition.try_reserve_exact(size).map_err(oom)?;
            for field in [settings, identifier] {
                addition.extend_from_slice(field.as_bytes());
                addition.push(b'\n');
            }
        }
        result.events.push(Event {
            addition,
            start,
            end,
            pos,
            data,
        });
    }
    Ok(result)
}

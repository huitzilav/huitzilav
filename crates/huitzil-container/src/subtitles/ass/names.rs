// SPDX-License-Identifier: MPL-2.0
use super::{field, styles};
use std::collections::HashSet;
#[derive(Default)]
struct Names {
    seen: HashSet<String>,
    names: Vec<String>,
}
impl Names {
    fn add(&mut self, s: &str) {
        let s = s.trim();
        let s = s.strip_prefix('@').unwrap_or(s).trim();
        if s.is_empty()
            || s.contains('\0')
            || self.seen.try_reserve(1).is_err()
            || self.names.try_reserve(1).is_err()
        {
            return;
        }
        let mut key = String::new();
        let mut name = String::new();
        if key.try_reserve(s.len().saturating_mul(12)).is_err()
            || name.try_reserve(s.len()).is_err()
        {
            return;
        }
        key.extend(s.chars().flat_map(char::to_lowercase));
        if self.seen.insert(key) {
            name.push_str(s);
            self.names.push(name)
        }
    }
}
/// Families referenced by ASS or SSA styles, in first-use order.
pub fn header_font_names(extradata: &[u8]) -> Vec<String> {
    let mut names = Names::default();
    let mut active = false;
    let mut column = Some(1);
    for line in str::from_utf8(extradata)
        .unwrap_or_default()
        .trim_start_matches('\u{feff}')
        .split(['\r', '\n'])
        .map(str::trim)
    {
        if line.starts_with('[') && line.ends_with(']') {
            active = styles(line);
            column = Some(1)
        } else if active {
            let (key, value) = field(line);
            if key.eq_ignore_ascii_case("Format") {
                column = value
                    .split(',')
                    .position(|x| x.trim().eq_ignore_ascii_case("Fontname"))
            } else if key.eq_ignore_ascii_case("Style")
                && let Some(i) = column
                && let Some(name) = value.split(',').nth(i)
            {
                names.add(name)
            }
        }
    }
    names.names
}
/// Families selected by override tags in a Matroska-format ASS packet.
pub fn event_font_names(packet: &[u8]) -> Vec<String> {
    let mut names = Names::default();
    if let Some(mut text) = str::from_utf8(packet)
        .unwrap_or_default()
        .splitn(9, ',')
        .nth(8)
    {
        while let Some((_, tail)) = text.split_once('{') {
            let Some((block, next)) = tail.split_once('}') else {
                break;
            };
            for tag in block.split('\\').skip(1) {
                if let Some(name) = tag.strip_prefix("fn") {
                    names.add(name.split(')').next().unwrap_or_default())
                }
            }
            text = next;
        }
    }
    names.names
}

// SPDX-License-Identifier: MPL-2.0
use crate::{Failure, Result, State, reader::seconds, report::Report};
use huitzil_core::{CodecId, Packet, Track, TrackKind};

fn srt_tag(tag: &str) -> bool {
    let mut words = tag.trim_start_matches('/').split_whitespace();
    let Some(name) = words.next() else {
        return false;
    };
    name.eq_ignore_ascii_case("font")
        || (words.next().is_none() && ["i", "b", "u"].iter().any(|s| name.eq_ignore_ascii_case(s)))
}

fn clean(codec: CodecId, mut input: &str) -> String {
    use CodecId::*;
    if codec == Ass {
        input = input.splitn(9, ',').nth(8).unwrap_or_default();
    }
    let mut out = String::new();
    let mut drawing = false;
    let mut braces = true;
    let mut angles = true;
    while let Some(ch) = input.chars().next() {
        input = &input[ch.len_utf8()..];
        if braces && ch == '{' && (codec == Ass || (codec == SubRip && input.starts_with('\\'))) {
            if let Some((block, rest)) = input.split_once('}') {
                if codec == Ass {
                    for cmd in block.split('\\').skip(1) {
                        if let Some(n) = cmd
                            .strip_prefix('p')
                            .and_then(|s| s.trim().parse::<u32>().ok())
                        {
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
        if angles && ch == '<' && codec != Ass {
            if let Some((tag, rest)) = input.split_once(['<', '>']) {
                if input.as_bytes()[tag.len()] == b'>' && (codec == WebVtt || srt_tag(tag)) {
                    input = rest;
                    continue;
                }
            } else {
                angles = false
            }
        }
        if codec == Ass
            && ch == '\\'
            && let Some(&c @ (b'N' | b'n' | b'h')) = input.as_bytes().first()
        {
            out.push(if c == b'h' { ' ' } else { '\n' });
            input = &input[1..];
            continue;
        }
        if codec == WebVtt
            && ch == '&'
            && let Some((value, rest)) = [
                ("amp;", '&'),
                ("lt;", '<'),
                ("gt;", '>'),
                ("nbsp;", '\u{a0}'),
                ("lrm;", '\u{200e}'),
                ("rlm;", '\u{200f}'),
            ]
            .into_iter()
            .find_map(|(name, value)| Some((value, input.strip_prefix(name)?)))
        {
            out.push(value);
            input = rest;
            continue;
        }
        out.push(ch);
    }
    out
}

const LIMIT: usize = 1 << 20;

struct Cue {
    start: f64,
    end: f64,
    text: String,
    shown: bool,
}

#[derive(Default)]
pub struct Cues {
    lines: Vec<Cue>,
    bytes: usize,
    redraw: bool,
    delay: Option<f64>,
}

impl Cues {
    fn push(&mut self, start: f64, duration: f64, text: String) {
        let cost = text.capacity() + 128;
        if self.bytes + cost > LIMIT || text.trim().is_empty() {
            return;
        }
        let end = start + if duration > 0. { duration } else { 3. };
        let i = self.lines.partition_point(|c| c.start <= start);
        self.lines.insert(
            i,
            Cue {
                start,
                end,
                text,
                shown: false,
            },
        );
        self.bytes += cost;
    }

    pub fn clear(&mut self) {
        self.redraw |= self.lines.iter().any(|c| c.shown);
        self.lines.clear();
        self.bytes = 0;
    }

    fn update(&mut self, time: f64, seek: Option<f64>, report: &mut Report) -> Option<String> {
        self.delay = None;
        let mut changed = std::mem::take(&mut self.redraw);
        self.lines.retain_mut(|c| {
            if time >= c.end {
                self.bytes -= c.text.capacity() + 128;
                changed |= c.shown;
                return false;
            }
            if time >= c.start && !c.shown {
                c.shown = true;
                changed = true;
                report.subtitles_shown += 1;
                if seek.is_none_or(|t| c.start > t) {
                    // Lines are in start order, so the first new one is the latest.
                    let delay = self.delay.get_or_insert((time - c.start) * 1000.);
                    report.subtitle_late_ms = report.subtitle_late_ms.max(*delay);
                }
            }
            true
        });
        changed.then(|| {
            self.lines
                .iter()
                .filter(|c| c.shown)
                .map(|c| c.text.as_str())
                .collect::<Vec<_>>()
                .join("\n")
        })
    }
}

pub fn tracks(tracks: &[Track]) -> Vec<Track> {
    tracks
        .iter()
        .filter(|t| {
            t.kind == TrackKind::Subtitle
                && matches!(
                    t.codec.codec,
                    CodecId::SubRip | CodecId::Ass | CodecId::WebVtt
                )
        })
        .cloned()
        .collect()
}

impl State {
    pub fn select_subtitle(&mut self, id: Option<u32>) -> Result<()> {
        self.subtitle = match id {
            None => None,
            Some(id) => Some(
                self.text_tracks
                    .iter()
                    .position(|t| t.id == id)
                    .ok_or(Failure::Unsupported(None))?,
            ),
        };
        self.report.subtitle_codec = self.subtitle.map(|i| self.text_tracks[i].codec.codec);
        self.cues.clear();
        Ok(())
    }

    pub fn subtitle_packet(&mut self, p: &Packet) {
        let Some(i) = self.subtitle else { return };
        let t = &self.text_tracks[i];
        if t.id == p.track_id
            && p.data.len() <= LIMIT
            && let Some(start) = p.pts
        {
            self.cues.push(
                seconds(t, start),
                seconds(t, p.duration),
                clean(t.codec.codec, &String::from_utf8_lossy(&p.data)),
            );
        }
    }

    pub fn subtitle_drawn(&mut self, elapsed: std::time::Duration) {
        if let Some(delay) = self.cues.delay.take() {
            self.report.subtitle_late_ms = self
                .report
                .subtitle_late_ms
                .max(delay + elapsed.as_secs_f64() * 1000.);
        }
    }

    pub fn update_subtitles(&mut self, clock: f64) -> Option<String> {
        if self.video.track.is_some() && !self.video.shown {
            return None;
        }
        // Keep packet times absolute, as text can arrive before the first sound or picture.
        let origin = self.origin.unwrap_or_default();
        let seek = (self.generation > 0).then_some(self.target + origin);
        self.cues.update(clock + origin, seek, &mut self.report)
    }
}

#[cfg(test)]
#[path = "../tests/support/subtitles.rs"]
mod tests;

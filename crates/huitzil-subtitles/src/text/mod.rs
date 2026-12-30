// SPDX-License-Identifier: MPL-2.0
//! Text subtitles (SRT, WebVTT, and plain ASS) turned into ASS scripts for an external renderer.
use crate::{Error, Format, Image, Page, Waiting};
use huitzil_core::{CodecId, SideData, SideDataKind};
use std::borrow::Cow;

pub(crate) mod ass;
mod charset;
pub(crate) mod script;
mod srt;
#[cfg(test)]
mod tests;
mod vtt;

/// Draws text. The app brings one along, so this crate needs no font library.
pub trait TextRenderer: Send {
    /// Draw all lines of a complete ASS script (UTF-8, `v4.00+`) as they look at time zero, in a picture of this size.
    /// The first image lies at the bottom.
    fn draw(&mut self, script: &str, size: (u32, u32)) -> Result<Vec<Image>, Error>;
}

/// How text looks when the subtitle doesn't say. Lengths are parts of the picture's height.
#[derive(Debug, Clone, PartialEq)]
pub struct TextStyle {
    /// Font family name, e.g. `"sans-serif"`.
    pub font: String,
    /// Height of a line's font size as a fraction of picture height.
    pub size: f32,
    /// Whether text is bold by default.
    pub bold: bool,
    /// Text colour (RGBA, not premultiplied, alpha 255 = opaque).
    pub color: [u8; 4],
    /// Outline thickness as a fraction of picture height.
    pub outline: f32,
    /// Outline and shadow colour (RGBA, not premultiplied).
    pub outline_color: [u8; 4],
    /// Shadow depth as a fraction of picture height.
    pub shadow: f32,
    /// A box behind the text instead of outline and shadow.
    pub background: Option<[u8; 4]>,
    /// Distance from the lower edge as a fraction of picture height.
    pub margin: f32,
}
impl Default for TextStyle {
    fn default() -> Self {
        Self {
            font: "sans-serif".into(),
            size: 0.053,
            bold: false,
            color: [255, 255, 255, 255],
            outline: 0.0028,
            outline_color: [0, 0, 0, 255],
            shadow: 0.0009,
            background: None,
            margin: 0.05,
        }
    }
}

// TXT-D01: a line without an end stays for 5 seconds.
const DEFAULT_DURATION_US: i64 = 5_000_000;
// TXT-D02: bounded memory and time on untrusted packets.
pub(crate) const MAX_ACTIVE_LINES: usize = 64;
pub(crate) const MAX_LINE_BYTES: usize = 16 * 1024;
const MAX_SETTINGS_BYTES: usize = 4 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Srt,
    Vtt,
    Ass,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) struct SpanStyle {
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike: bool,
    pub color: Option<[u8; 3]>,
    pub background: Option<[u8; 4]>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Span {
    pub hidden: bool,
    /// While parsing it counts from the start of the cue, afterwards like the times of the packets.
    pub reveal_at: Option<i64>,
    pub style: SpanStyle,
    pub text: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Placement {
    /// Default bottom-center placement, or an explicit ASS numpad alignment (`\an1`..`\an9`).
    Default(Option<u8>),
    /// WebVTT cue box settings.
    Vtt(vtt::Settings),
    /// One row of a caption: which side of it stands at `x` (`\an1` to `\an3`), and its lower edge.
    Caption { align: u8, x: f32, bottom: f32 },
}

pub(crate) struct Cue {
    pub start: i64,
    pub end: i64,
    pub placement: Placement,
    pub spans: Vec<Span>,
}

pub(crate) struct Text {
    kind: Kind,
    language: Option<String>,
    vtt_styles: std::collections::HashMap<String, vtt::ClassStyle>,
    picture: LastPicture,
    style: TextStyle,
    cues: Vec<Cue>,
}

/// TXT-D03, CC-D13: asks the renderer only for what isn't on the screen already.
pub(crate) struct LastPicture {
    renderer: Box<dyn TextRenderer>,
    script: String,
    images: Vec<Image>,
}

impl LastPicture {
    pub fn new(renderer: Box<dyn TextRenderer>) -> Self {
        Self {
            renderer,
            script: String::new(),
            images: vec![],
        }
    }

    /// A reset frees the images. The renderer may draw differently afterwards, for example with other fonts.
    pub fn forget(&mut self) {
        self.script.clear();
        self.images.clear();
    }

    pub fn draw<'a>(
        &mut self,
        cues: impl IntoIterator<Item = &'a Cue>,
        style: &TextStyle,
        size: (u32, u32),
    ) -> Result<Vec<Image>, Error> {
        let mut cues = cues.into_iter().peekable();
        if cues.peek().is_none() || size.0 == 0 || size.1 == 0 {
            return Ok(vec![]);
        }
        // The size is part of the script.
        let script = script::build(cues, style, size);
        if self.script != script {
            self.script.clear();
            self.images = self.renderer.draw(&script, size)?;
            self.script = script;
        }
        Ok(self.images.clone())
    }
}

impl Text {
    pub(crate) fn new(
        codec: CodecId,
        language: Option<&str>,
        extradata: &[u8],
        renderer: Box<dyn TextRenderer>,
        style: TextStyle,
    ) -> Result<Self, Error> {
        let kind = match codec {
            CodecId::SubRip => Kind::Srt,
            CodecId::WebVtt => Kind::Vtt,
            CodecId::Ass => Kind::Ass,
            _ => return Err(Error::Unsupported),
        };
        let vtt_styles = if kind == Kind::Vtt && !extradata.is_empty() {
            vtt::parse_style_blocks(extradata)
        } else {
            std::collections::HashMap::new()
        };
        Ok(Self {
            kind,
            language: language.map(str::to_owned),
            vtt_styles,
            picture: LastPicture::new(renderer),
            style,
            cues: Vec::new(),
        })
    }

    /// TXT-D01. An ASS event without a duration shows nothing: karaoke templates leave such lines behind.
    fn end_of(&self, start: i64, end: Option<i64>) -> i64 {
        end.unwrap_or(match self.kind {
            Kind::Ass => start,
            Kind::Srt | Kind::Vtt => start.saturating_add(DEFAULT_DURATION_US),
        })
    }

    fn read_packet(
        &mut self,
        data: &[u8],
        side_data: &[SideData],
        start: i64,
        end: Option<i64>,
    ) -> Result<(), Error> {
        let end = self.end_of(start, end);
        if end <= start {
            return Ok(());
        }

        // TXT-D02: cut at a character boundary within MAX_LINE_BYTES.
        // WebVTT is UTF-8 by definition; SRT and ASS recover legacy Windows code pages.
        let raw = match self.kind {
            Kind::Vtt => truncate_utf8(data, MAX_LINE_BYTES),
            Kind::Srt | Kind::Ass => {
                charset::decode_text(data, MAX_LINE_BYTES, self.language.as_deref())
            }
        };
        let (placement, mut spans) = match self.kind {
            Kind::Srt => srt::parse(&raw),
            Kind::Vtt => {
                // TXT-D09: settings are on the first line of BlockAdditional ID 1 (SUB-D04).
                let settings = side_data
                    .iter()
                    .find(|s| s.kind == SideDataKind::BlockAdditional && s.id == 1)
                    .map(|s| truncate_utf8(&s.data, MAX_SETTINGS_BYTES));
                let settings_line = settings
                    .as_deref()
                    .map(|s| s.split('\n').next().unwrap_or("").trim_end_matches('\r'));
                vtt::parse(&raw, settings_line, &self.vtt_styles)
            }
            Kind::Ass => ass::parse(&raw),
        };

        // TXT-D15
        while let Some(last) = spans.last_mut() {
            last.text.truncate(last.text.trim_end().len());
            if !last.text.is_empty() {
                break;
            }
            spans.pop();
        }
        if spans.is_empty() {
            return Ok(());
        }
        for t in spans.iter_mut().filter_map(|s| s.reveal_at.as_mut()) {
            *t = t.saturating_add(start);
        }

        // Deduplicate identical cues (e.g. ASS events stored in both CodecPrivate and blocks).
        if self.cues.iter().any(|c| {
            c.start == start && c.end == end && c.placement == placement && c.spans == spans
        }) {
            return Ok(());
        }

        // TXT-D02: keep at most MAX_ACTIVE_LINES active cues.
        while self.cues.len() >= MAX_ACTIVE_LINES {
            self.cues.remove(0);
        }

        let at = self.cues.partition_point(|c| c.start <= start);
        self.cues.insert(
            at,
            Cue {
                start,
                end,
                placement,
                spans,
            },
        );
        Ok(())
    }
}

impl Format for Text {
    fn read(
        &mut self,
        data: &[u8],
        side_data: &[SideData],
        start: i64,
        end: Option<i64>,
    ) -> Result<(), Error> {
        // The time can go back, but not before this packet without all of them being read again.
        self.cues.retain(|c| c.end > start);
        self.read_packet(data, side_data, start, end)
    }

    fn show(&mut self, time: i64, size: (u32, u32)) -> Result<Page, Error> {
        // Everything that changes at some moment: words that appear and lines that end.
        let mut since = None;
        let mut until = None;
        let mut change = |t: i64| {
            if t <= time {
                since = since.max(Some(t));
            } else {
                until = Some(until.map_or(t, |u: i64| u.min(t)));
            }
        };
        for cue in &mut self.cues {
            change(cue.end);
            if cue.end <= time {
                continue;
            }
            for span in &mut cue.spans {
                if let Some(t) = span.reveal_at {
                    change(t);
                    span.hidden = t > time;
                }
            }
        }
        let active = self.cues.iter().filter(|c| c.end > time);
        Ok(Page {
            canvas: size,
            images: self.picture.draw(active, &self.style, size)?,
            since,
            until,
        })
    }

    fn scales(&self) -> bool {
        true
    }

    fn end(&self, packet: &Waiting) -> Option<i64> {
        Some(self.end_of(packet.start, packet.end))
    }

    fn reset(&mut self) {
        self.rewind();
        self.picture.forget();
    }

    fn rewind(&mut self) {
        self.cues.clear();
    }
}

/// Decodes up to `max` bytes as lossy UTF-8 without splitting a valid multi-byte character.
fn truncate_utf8(bytes: &[u8], max: usize) -> Cow<'_, str> {
    if bytes.len() <= max {
        return String::from_utf8_lossy(bytes);
    }
    let mut end = max;
    // Step back over UTF-8 continuation bytes (10xxxxxx), at most 3 bytes.
    let floor = max.saturating_sub(3);
    while end > floor && (bytes[end] & 0xC0) == 0x80 {
        end -= 1;
    }
    String::from_utf8_lossy(&bytes[..end])
}

/// Appends text to `spans`, coalescing consecutive spans with the same style.
fn push_span(spans: &mut Vec<Span>, style: SpanStyle, text: &str) {
    push_span_at(spans, style, text, None);
}

/// Appends text to `spans` with an optional inline reveal timestamp (WebVTT karaoke).
fn push_span_at(spans: &mut Vec<Span>, style: SpanStyle, text: &str, reveal_at: Option<i64>) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = spans.last_mut()
        && last.style == style
        && last.reveal_at == reveal_at
    {
        last.text.push_str(text);
        return;
    }
    spans.push(Span {
        hidden: false,
        reveal_at,
        style,
        text: text.to_owned(),
    });
}

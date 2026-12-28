// SPDX-License-Identifier: MPL-2.0
//! Turns the subtitle packets of a demuxer into images to lay over the film.
//!
//! ```no_run
//! # fn upload(image: &huitzil_subtitles::Image) {}
//! # fn subtitles(track: &huitzil_core::Track, packets: Vec<huitzil_core::Packet>, now_us: i64) -> Result<(), huitzil_subtitles::Error> {
//! let mut subtitles = huitzil_subtitles::Subtitles::new(track)?;
//! for packet in &packets {
//!     subtitles.push(packet)?; // ahead of time, as they come out of the demuxer
//! }
//! // For every picture of the film:
//! let picture = subtitles.draw(now_us, (1920, 1080))?;
//! if picture.changed {
//!     picture.images.iter().for_each(upload);
//! }
//! # Ok(()) }
//! ```
//!
//! Packets wait undecoded until their time has come, so a track costs little memory and nothing at all while the
//! subtitle stays the same.
#![forbid(unsafe_code)]
use huitzil_core::{CodecId, Packet, Rational, SideData, Track};
use std::{collections::VecDeque, fmt, sync::Arc};

mod colour;
mod dvd;
mod pgs;
#[cfg(test)]
mod tests;
mod text;

#[derive(Debug, PartialEq, Eq)]
pub enum Error {
    /// Not a subtitle format of this crate, or its settings can't be used.
    Unsupported,
    /// Nothing of this packet can be used. The next one can be fine.
    Damaged,
    /// Too much is waiting to be shown. Push the packet again later.
    Full,
    /// From a renderer that isn't part of this crate, in its own words.
    Foreign(String),
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Unsupported => "unsupported subtitle track",
            Self::Damaged => "damaged subtitle packet",
            Self::Full => "too many subtitles are waiting",
            Self::Foreign(s) => s,
        })
    }
}
impl std::error::Error for Error {}

/// Pixels in rows from top to bottom without gaps. Images that stay the same keep the same allocation.
#[derive(Debug, Clone)]
pub enum Pixels {
    /// Red, green, blue and alpha, the first three already multiplied by alpha.
    Rgba(Arc<Vec<u8>>),
    /// One byte per pixel that says how much of the colour covers it.
    Mask {
        coverage: Arc<Vec<u8>>,
        /// Red, green, blue and alpha, not multiplied.
        color: [u8; 4],
    },
}
impl PartialEq for Pixels {
    /// Compares the allocations, not what is in them.
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Rgba(a), Self::Rgba(b)) => Arc::ptr_eq(a, b),
            (
                Self::Mask { coverage, color },
                Self::Mask {
                    coverage: c,
                    color: d,
                },
            ) => Arc::ptr_eq(coverage, c) && color == d,
            _ => false,
        }
    }
}

/// Part of a subtitle. Colours are those of normal (SDR) video. Over HDR the app chooses how bright white is.
#[derive(Debug, Clone, PartialEq)]
pub struct Image {
    /// Left edge on the canvas. Images can reach beyond it.
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub pixels: Pixels,
    /// To be shown even if the viewer has turned subtitles off, for example for signs or a foreign language.
    pub forced: bool,
}

/// What to lay over the film.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Picture<'a> {
    /// The size that places relate to. Scale it to the whole picture of the film, including black bars that were cut
    /// off. For text it is the size that was asked for.
    pub canvas: (u32, u32),
    /// From bottom to top.
    pub images: &'a [Image],
    /// Whether anything differs from the picture before.
    pub changed: bool,
}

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

/// What a format shows from one moment on.
#[derive(Debug, Default)]
struct Page {
    canvas: (u32, u32),
    images: Vec<Image>,
    /// When it has to be asked again, in microseconds, if no packet comes first.
    until: Option<i64>,
}

/// One subtitle format. All times are in microseconds.
trait Format: Send {
    /// Take in a packet whose time has come. The end is only known if the container says so.
    fn read(&mut self, data: &[u8], start: i64, end: Option<i64>) -> Result<(), Error>;
    /// Take in a packet along with its side data. Formats that ignore side data can leave the default.
    fn read_with_side_data(
        &mut self,
        data: &[u8],
        side_data: &[SideData],
        start: i64,
        end: Option<i64>,
    ) -> Result<(), Error> {
        let _ = side_data;
        self.read(data, start, end)
    }
    /// What the packets so far show at this time, which never goes back without a reset.
    fn show(&mut self, time: i64, size: (u32, u32)) -> Result<Page, Error>;
    /// Whether the picture depends on the size.
    fn scales(&self) -> bool {
        false
    }
    /// Forget the packets so far.
    fn reset(&mut self);
}

struct Waiting {
    start: i64,
    end: Option<i64>,
    data: Vec<u8>,
    side_data: Vec<SideData>,
}

// IMG-D01
const MAX_WAITING_BYTES: usize = 32 << 20;
const MAX_WAITING_PACKETS: usize = 1 << 16;

/// Draws one subtitle track.
pub struct Subtitles {
    format: Box<dyn Format>,
    time_base: Rational,
    waiting: VecDeque<Waiting>,
    bytes: usize,
    page: Page,
    size: (u32, u32),
    /// The page is another one and the app doesn't know yet.
    changed: bool,
}
impl Subtitles {
    /// For the formats that are images: PGS and DVD.
    pub fn new(track: &Track) -> Result<Self, Error> {
        Self::with(
            track,
            match track.codec.codec {
                CodecId::HdmvPgs => Box::new(pgs::Pgs::default()),
                CodecId::DvdSubtitle => Box::new(dvd::Dvd::new(&track.codec.extradata)),
                _ => return Err(Error::Unsupported),
            },
        )
    }

    /// For the formats that are text: SRT, WebVTT, and the bare words of ASS without styles and effects.
    pub fn text(
        track: &Track,
        renderer: Box<dyn TextRenderer>,
        style: TextStyle,
    ) -> Result<Self, Error> {
        let format = text::Text::new(track.codec.codec, renderer, style)?;
        Self::with(track, Box::new(format))
    }

    fn with(track: &Track, format: Box<dyn Format>) -> Result<Self, Error> {
        if track.time_base.num == 0 || track.time_base.den == 0 {
            return Err(Error::Unsupported);
        }
        Ok(Self {
            format,
            time_base: track.time_base,
            waiting: VecDeque::new(),
            bytes: 0,
            page: Page::default(),
            size: (0, 0),
            changed: false,
        })
    }

    fn time(&self, ticks: i64) -> i64 {
        let us = i128::from(ticks) * 1_000_000 * i128::from(self.time_base.num);
        us.div_euclid(self.time_base.den.into())
            .clamp(i64::MIN.into(), i64::MAX.into()) as i64
    }

    /// Hand over a packet, usually well before its time.
    pub fn push(&mut self, packet: &Packet) -> Result<(), Error> {
        let pts = packet.pts.ok_or(Error::Damaged)?;
        let data = packet.data.as_slice();
        let side_bytes: usize = packet.side_data.iter().map(|s| s.data.len()).sum();
        let packet_bytes = data.len().saturating_add(side_bytes);
        if self.waiting.len() == MAX_WAITING_PACKETS
            || self.bytes.saturating_add(packet_bytes) > MAX_WAITING_BYTES
                && !self.waiting.is_empty()
        {
            return Err(Error::Full);
        }
        let start = self.time(pts);
        let end = (packet.duration > 0).then(|| self.time(pts.saturating_add(packet.duration)));
        let at = self.waiting.partition_point(|w| w.start <= start);
        self.bytes = self.bytes.saturating_add(packet_bytes);
        self.waiting.insert(
            at,
            Waiting {
                start,
                end,
                data: data.to_vec(),
                side_data: packet.side_data.clone(),
            },
        );
        Ok(())
    }

    /// The subtitles at a time in microseconds, counted like the packets' times. The size is that of the picture on
    /// the screen, for text. Time only goes forward, see [`reset`](Self::reset).
    ///
    /// After an error nothing is shown until the next subtitle.
    pub fn draw(&mut self, time_us: i64, size: (u32, u32)) -> Result<Picture<'_>, Error> {
        let mut stale = self.page.until.is_some_and(|t| t <= time_us)
            || size != self.size && self.format.scales();
        let mut result = Ok(());
        // IMG-D02
        while self.waiting.front().is_some_and(|w| w.start <= time_us)
            && let Some(w) = self.waiting.pop_front()
        {
            let side_bytes: usize = w.side_data.iter().map(|s| s.data.len()).sum();
            self.bytes = self
                .bytes
                .saturating_sub(w.data.len().saturating_add(side_bytes));
            result = self
                .format
                .read_with_side_data(&w.data, &w.side_data, w.start, w.end);
            stale = true;
        }
        self.size = size;
        if stale {
            let page = result
                .and_then(|()| self.format.show(time_us, size))
                .inspect_err(|_| self.drop_page())?;
            self.changed |= page.images != self.page.images
                || !page.images.is_empty() && page.canvas != self.page.canvas;
            self.page = page;
        }
        Ok(Picture {
            canvas: self.page.canvas,
            images: &self.page.images,
            changed: std::mem::take(&mut self.changed),
        })
    }

    fn drop_page(&mut self) {
        self.changed |= !self.page.images.is_empty();
        self.page = Page::default();
    }

    /// When the picture changes next as far as is known, so that an app can sleep until then.
    pub fn next_change(&self) -> Option<i64> {
        let next = self.waiting.front().map(|w| w.start);
        self.page.until.into_iter().chain(next).min()
    }

    /// Forget all packets, for example after a seek. Nothing is shown until new ones arrive.
    pub fn reset(&mut self) {
        self.format.reset();
        self.waiting.clear();
        self.bytes = 0;
        self.drop_page();
    }
}

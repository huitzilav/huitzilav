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

mod captions;
pub use captions::{CaptionChannel, caption_channels};
mod colour;
mod dvb;
mod dvd;
mod pgs;
#[cfg(test)]
mod tests;
mod text;
pub use text::{TextRenderer, TextStyle};
mod vobsub;
pub use vobsub::{VobSubIter, VobSubTrackInfo, vobsub_tracks};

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

impl Image {
    fn bounds(width: usize, pixels: &[[u8; 4]]) -> Option<(usize, usize, usize, usize)> {
        // IMG-D03
        let ink = |p: &[u8; 4]| p[3] != 0;
        let first = pixels.iter().position(ink)?;
        let last = pixels.iter().rposition(ink)?;
        let (top, bottom) = (first / width, last / width + 1);
        let rows = &pixels[top * width..bottom * width];
        let (mut left, mut right) = (width, 0);
        for row in rows.chunks_exact(width) {
            left = row[..left].iter().position(ink).unwrap_or(left);
            right += row[right..].iter().rposition(ink).map_or(0, |i| i + 1);
        }
        Some((top, bottom, left, right))
    }

    /// From premultiplied pixels, without transparent edges. None if nothing is left.
    fn trimmed(x: i32, y: i32, width: usize, pixels: Vec<[u8; 4]>, forced: bool) -> Option<Self> {
        let (top, bottom, left, right) = Self::bounds(width, &pixels)?;
        let rows = &pixels[top * width..bottom * width];
        let out_width = right - left;
        let out_height = bottom - top;
        let pixels = if out_width == width && rows.len() == pixels.len() {
            pixels.into_flattened()
        } else {
            let mut out = Vec::with_capacity(out_width * out_height * 4);
            for row in rows.chunks_exact(width) {
                out.extend_from_slice(row[left..right].as_flattened());
            }
            out
        };
        Some(Self {
            x: x + left as i32,
            y: y + top as i32,
            width: out_width as u32,
            height: out_height as u32,
            pixels: Pixels::Rgba(Arc::new(pixels)),
            forced,
        })
    }

    /// Like [`Self::trimmed`], borrowing a reusable scratch pixel buffer.
    fn trimmed_slice(
        x: i32,
        y: i32,
        width: usize,
        pixels: &[[u8; 4]],
        forced: bool,
    ) -> Option<Self> {
        let (top, bottom, left, right) = Self::bounds(width, pixels)?;
        let rows = &pixels[top * width..bottom * width];
        let out_width = right - left;
        let out_height = bottom - top;
        let mut out = Vec::with_capacity(out_width * out_height * 4);
        for row in rows.chunks_exact(width) {
            out.extend_from_slice(row[left..right].as_flattened());
        }
        Some(Self {
            x: x + left as i32,
            y: y + top as i32,
            width: out_width as u32,
            height: out_height as u32,
            pixels: Pixels::Rgba(Arc::new(out)),
            forced,
        })
    }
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

impl Picture<'_> {
    /// Where the canvas belongs: left, top, width and height, measured from the upper left corner of the film's picture,
    /// which has the given size on the screen. It can reach beyond the film into the black bars.
    pub fn place(&self, width: f64, height: f64) -> [f64; 4] {
        let (w, h) = (f64::from(self.canvas.0), f64::from(self.canvas.1));
        // IMG-D06: on DVDs and in television the pixels of the canvas aren't square, just like those of the film.
        if w <= 720.0 && h <= 576.0 || w * h == 0.0 {
            return [0.0, 0.0, width, height];
        }
        let full = width * h / w;
        [0.0, (height - full) / 2.0, width, full]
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
    /// Keep only what the format will read when the picture is due, in order.
    fn keep(
        &self,
        packet: &Packet,
        pts: Option<i64>,
        end: Option<i64>,
    ) -> Result<Vec<Waiting>, Error> {
        Ok(vec![Waiting {
            start: pts.ok_or(Error::Damaged)?,
            end,
            data: packet.data.as_slice().to_vec(),
            side_data: packet.side_data.clone(),
        }])
    }
    /// Even pictures without captions tell us how far ahead we may draw.
    fn accepted(&mut self, _pts: Option<i64>, _dts: Option<i64>, _end: Option<i64>) {}
    fn complete(&self, _time: i64) -> bool {
        true
    }

    /// Take in a packet whose time has come. The end is only known if the container says so.
    fn read(
        &mut self,
        data: &[u8],
        side_data: &[SideData],
        start: i64,
        end: Option<i64>,
    ) -> Result<(), Error>;
    /// What the packets so far show at this time, which never goes back without a reset.
    fn show(&mut self, time: i64, size: (u32, u32)) -> Result<Page, Error>;
    /// Whether the picture depends on the size.
    fn scales(&self) -> bool {
        false
    }
    /// Forget the packets so far.
    fn reset(&mut self);
    /// Enable or disable BT.2020 PQ palette conversion (for UHD Blu-ray PGS tracks).
    fn set_pq_palette(&mut self, _pq: bool) {}
}

struct Waiting {
    start: i64,
    end: Option<i64>,
    data: Vec<u8>,
    side_data: Vec<SideData>,
}
impl Waiting {
    fn bytes(&self) -> usize {
        self.data.len() + self.side_data.iter().map(|s| s.data.len()).sum::<usize>()
    }
}

// IMG-D01
const MAX_WAITING_BYTES: usize = 32 << 20;
const MAX_WAITING_PACKETS: usize = 1 << 16;

const MAX_PLAYED_BYTES: usize = 4 << 20;
const MAX_PLAYED_PACKETS: usize = 4096;

/// Draws one subtitle track.
pub struct Subtitles {
    format: Box<dyn Format>,
    time_base: Rational,
    waiting: VecDeque<Waiting>,
    bytes: usize,
    /// Already-read packets since the last reset, so draw() can recover if the clock moves back.
    played: VecDeque<Waiting>,
    played_bytes: usize,
    /// Earliest time at which the current `page` is known to be valid without replaying.
    page_since: i64,
    page: Page,
    size: (u32, u32),
    /// The page is another one and the app doesn't know yet.
    changed: bool,
    /// Force `format.show()` on the next `draw()` (e.g. after toggling PQ palette mode).
    redraw: bool,
}
/// Maximum bytes accepted by [`Subtitles::from_sup`] when loading a whole `.sup` file at once.
const MAX_SUP_BYTES: usize = 128 << 20;

/// Streaming iterator over display sets inside a Blu-ray `.sup` file.
///
/// Yields `Ok((pts_90k, display_set_bytes))` for each complete display set (ending at `0x80`),
/// so callers with very large or incrementally-loaded `.sup` files can feed packets on demand.
///
/// Damage gives one `Err(Damaged)`. The next call goes on with the next complete display set.
pub struct SupIter<'a> {
    bytes: &'a [u8],
    first_pts: Option<u32>,
    /// How much was left at the last header that couldn't be read.
    failed: Option<usize>,
}

/// The segment type and the body of the `.sup` segment that `bytes` begins with.
fn sup_segment(bytes: &[u8]) -> Option<(u8, &[u8])> {
    let head = bytes.get(..13).filter(|h| h.starts_with(b"PG"))?;
    let kind = head[10];
    // The end of a set never has a body, so another length is damage.
    let len = if kind == 0x80 {
        0
    } else {
        usize::from(u16::from_be_bytes([head[11], head[12]]))
    };
    Some((kind, bytes.get(13..13 + len)?))
}

impl<'a> SupIter<'a> {
    /// Creates a new iterator over raw `.sup` bytes.
    #[must_use]
    pub fn new(bytes: &'a [u8]) -> Self {
        Self {
            bytes,
            first_pts: None,
            failed: None,
        }
    }

    /// Goes on at the next display set. `before` begins with the segment before the unreadable header:
    /// a wrong length there hides the headers inside. The second time at the same place it isn't tried again.
    fn resync(&mut self, before: &'a [u8]) {
        let left = self.bytes.len();
        let from = if self.failed.replace(left) == Some(left) {
            self.bytes
        } else {
            before
        };
        self.bytes = (1..from.len())
            .map(|at| &from[at..])
            .find(|b| {
                matches!(sup_segment(b), Some((0x16, body))
                    if b.len() == 13 + body.len() || sup_segment(&b[13 + body.len()..]).is_some())
            })
            .unwrap_or(&[]);
    }
}

impl Iterator for SupIter<'_> {
    type Item = Result<(i64, Vec<u8>), Error>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut set_data = Vec::new();
        let mut set_pts: Option<i64> = None;
        let mut before = self.bytes;

        while self.bytes.len() >= 13 {
            let Some((kind, body)) = sup_segment(self.bytes) else {
                self.resync(before);
                return Some(Err(Error::Damaged));
            };
            before = self.bytes;
            let raw_pts =
                u32::from_be_bytes([self.bytes[2], self.bytes[3], self.bytes[4], self.bytes[5]]);
            let anchor = *self.first_pts.get_or_insert(raw_pts);
            let pts_90k = i64::from(anchor) + i64::from(raw_pts.wrapping_sub(anchor));
            set_pts.get_or_insert(pts_90k);

            set_data.push(kind);
            set_data.extend_from_slice(&(body.len() as u16).to_be_bytes());
            set_data.extend_from_slice(body);
            self.bytes = &self.bytes[13 + body.len()..];

            if kind == 0x80 {
                return Some(Ok((set_pts.unwrap_or(0), set_data)));
            }
        }
        if !set_data.is_empty() {
            return Some(Ok((set_pts.unwrap_or(0), set_data)));
        }
        None
    }
}

impl Subtitles {
    /// For the formats that are images: PGS, DVB and DVD.
    pub fn new(track: &Track) -> Result<Self, Error> {
        Self::with(
            track,
            match track.codec.codec {
                CodecId::HdmvPgs => Box::new(pgs::Pgs::default()),
                CodecId::DvbSubtitle => Box::new(dvb::Dvb::new(&track.codec.extradata)),
                CodecId::DvdSubtitle => Box::new(dvd::Dvd::new(&track.codec.extradata)),
                _ => return Err(Error::Unsupported),
            },
        )
    }

    /// Loads a standalone Blu-ray `.sup` sidecar file directly into a PGS [`Subtitles`] instance
    /// (up to 128 MiB). For larger or incrementally-streamed `.sup` files, use [`SupIter`].
    pub fn from_sup(bytes: &[u8]) -> Result<Self, Error> {
        if bytes.len() > MAX_SUP_BYTES {
            return Err(Error::Full);
        }
        let track = Track {
            id: 0,
            kind: huitzil_core::TrackKind::Subtitle,
            time_base: Rational::new(1, 90_000),
            codec: huitzil_core::CodecConfig {
                codec: CodecId::HdmvPgs,
                extradata: Vec::new(),
                video: None,
                audio: None,
                nal_format: None,
            },
            language: None,
            default: true,
            duration: None,
            name: None,
            forced: false,
            hearing_impaired: false,
            visual_impaired: false,
            original: false,
            commentary: false,
            codec_delay_ns: None,
            seek_preroll_ns: None,
            block_addition_mappings: Vec::new(),
        };
        let mut subs = Self::new(&track)?;
        let mut damaged = false;
        for item in SupIter::new(bytes) {
            let Ok((pts_90k, data)) = item else {
                damaged = true;
                continue;
            };
            let start = subs.time(pts_90k);
            let w = Waiting {
                start,
                end: None,
                data,
                side_data: Vec::new(),
            };
            let b = w.bytes();
            if subs.waiting.len() >= MAX_WAITING_PACKETS
                || subs.bytes.saturating_add(b) > MAX_SUP_BYTES
            {
                return Err(Error::Full);
            }
            subs.bytes += b;
            let at = subs.waiting.partition_point(|x| x.start <= w.start);
            subs.waiting.insert(at, w);
        }
        if damaged && subs.waiting.is_empty() {
            return Err(Error::Damaged);
        }
        Ok(subs)
    }

    /// Configures whether PGS palette entries should be decoded as BT.2020 PQ (for UHD Blu-ray
    /// HDR10/Dolby Vision discs) and mapped to sRGB against 203-nit graphics white.
    pub fn set_pq_palette(&mut self, pq: bool) {
        self.format.set_pq_palette(pq);
        self.redraw = true;
    }

    /// For the formats that are text: SRT, WebVTT, and the bare words of ASS without styles and effects.
    pub fn text(
        track: &Track,
        renderer: Box<dyn TextRenderer>,
        style: TextStyle,
    ) -> Result<Self, Error> {
        let format = text::Text::new(
            track.codec.codec,
            track.language.as_deref(),
            &track.codec.extradata,
            renderer,
            style,
        )?;
        let mut subs = Self::with(track, Box::new(format))?;
        if track.codec.codec == CodecId::Ass && !track.codec.extradata.is_empty() {
            for ev in text::ass::lift_header_events(&track.codec.extradata) {
                let w = Waiting {
                    start: ev.start_us,
                    end: Some(ev.end_us),
                    data: ev.block,
                    side_data: Vec::new(),
                };
                let b = w.bytes();
                if subs.waiting.len() < MAX_WAITING_PACKETS
                    && subs.bytes.saturating_add(b) <= MAX_WAITING_BYTES
                {
                    subs.bytes += b;
                    let at = subs.waiting.partition_point(|x| x.start <= w.start);
                    subs.waiting.insert(at, w);
                }
            }
        }
        Ok(subs)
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
            played: VecDeque::new(),
            played_bytes: 0,
            page_since: i64::MIN,
            page: Page::default(),
            size: (0, 0),
            changed: false,
            redraw: false,
        })
    }

    fn time(&self, ticks: i64) -> i64 {
        let us = i128::from(ticks) * 1_000_000 * i128::from(self.time_base.num);
        us.div_euclid(self.time_base.den.into())
            .clamp(i64::MIN.into(), i64::MAX.into()) as i64
    }

    /// Hand over a packet, usually well before its time.
    pub fn push(&mut self, packet: &Packet) -> Result<(), Error> {
        let pts = packet.pts.map(|t| self.time(t));
        let dts = packet.dts.map(|t| self.time(t));
        let end = packet
            .pts
            .filter(|_| packet.duration > 0)
            .map(|t| self.time(t.saturating_add(packet.duration)));
        let new = self.format.keep(packet, pts, end)?;
        let bytes = self.bytes + new.iter().map(Waiting::bytes).sum::<usize>();
        if !self.waiting.is_empty()
            && !new.is_empty()
            && (self.waiting.len() + new.len() > MAX_WAITING_PACKETS || bytes > MAX_WAITING_BYTES)
        {
            return Err(Error::Full);
        }
        self.format.accepted(pts, dts, end);
        self.bytes = bytes;
        for waiting in new {
            let at = self.waiting.partition_point(|w| w.start <= waiting.start);
            self.waiting.insert(at, waiting);
        }
        Ok(())
    }

    /// The subtitles at a time in microseconds, counted like the packets' times. The size is that of the picture on
    /// the screen, for text. If `time_us` moves backwards (for example right after a seek before the player's clock
    /// catches up), packets kept since the last [`reset`](Self::reset) (up to 4 MiB) are replayed automatically.
    ///
    /// After an error nothing is shown until the next subtitle.
    pub fn draw(&mut self, time_us: i64, size: (u32, u32)) -> Result<Picture<'_>, Error> {
        if time_us < self.page_since {
            self.format.reset();
            self.drop_page();
            self.page_since = i64::MIN;
            while let Some(w) = self.played.pop_back() {
                let b = w.bytes();
                self.played_bytes -= b;
                self.bytes += b;
                // Keep original order for packets with the same start time (e.g. split PGS/DVB sets).
                let at = self.waiting.partition_point(|x| x.start < w.start);
                self.waiting.insert(at, w);
            }
        }
        let expired_until = self.page.until.filter(|&t| t <= time_us);
        let mut stale = std::mem::take(&mut self.redraw)
            || expired_until.is_some()
            || size != self.size && self.format.scales();
        let mut last_start = None;
        let mut result = Ok(());
        // IMG-D02
        while self.waiting.front().is_some_and(|w| w.start <= time_us)
            && let Some(w) = self.waiting.pop_front()
        {
            let b = w.bytes();
            self.bytes -= b;
            last_start = Some(w.start);
            result = self.format.read(&w.data, &w.side_data, w.start, w.end);
            if b <= MAX_PLAYED_BYTES {
                while self.played_bytes + b > MAX_PLAYED_BYTES
                    || self.played.len() >= MAX_PLAYED_PACKETS
                {
                    let Some(old) = self.played.pop_front() else {
                        break;
                    };
                    self.played_bytes -= old.bytes();
                }
                self.played_bytes += b;
                self.played.push_back(w);
            }
            stale = true;
        }
        self.size = size;
        if stale {
            let page = result
                .and_then(|()| self.format.show(time_us, size))
                .inspect_err(|_| {
                    self.drop_page();
                    self.page_since = self.page_since.max(time_us);
                })?;
            self.changed |= page.images != self.page.images
                || !page.images.is_empty() && page.canvas != self.page.canvas;
            let empty = page.images.is_empty();
            self.page = page;
            if let Some(start) = last_start {
                // If the packet already produced an empty page at a later time_us (e.g. a late
                // post-seek clock past its timeout), anchor at time_us so stepping back replays it.
                let anchor = if empty && time_us > start {
                    time_us
                } else {
                    expired_until.map_or(start, |u| u.max(start))
                };
                self.page_since = self.page_since.max(anchor);
            } else if let Some(until) = expired_until {
                self.page_since = self.page_since.max(until);
            }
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
        self.page
            .until
            .into_iter()
            .chain(next)
            .min()
            .filter(|&t| self.format.complete(t))
    }

    /// The film has no more packets. Only captions inside the video need this: [`next_change`](Self::next_change) names
    /// a caption once no picture before it can come any more, which nothing else tells about the last ones.
    pub fn end(&mut self) {
        self.format.accepted(None, Some(i64::MAX), None);
    }

    /// Forget all packets, for example after a seek. Nothing is shown until new ones arrive.
    pub fn reset(&mut self) {
        self.format.reset();
        self.waiting.clear();
        self.bytes = 0;
        self.played.clear();
        self.played_bytes = 0;
        self.page_since = i64::MIN;
        self.drop_page();
    }
}

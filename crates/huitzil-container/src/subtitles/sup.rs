// SPDX-License-Identifier: MPL-2.0
//! Streamed PGS display sets. See docs/provenance.md for the framing facts.
use crate::{SeekOutcome, Timeline, any::Error};
use huitzil_core::{
    Allocator, ByteSource, CodecConfig, CodecId, Diagnostic, Limits, Packet, Rational, Track,
    TrackKind, TransportHint, VideoParams,
};

const WINDOW: usize = 8192;
const SEEK_WINDOW: u64 = 64 * 1024;
fn word(b: &[u8]) -> u16 {
    u16::from_be_bytes([b[0], b[1]])
}
fn len(b: &[u8]) -> usize {
    13 + usize::from(word(&b[11..]))
}
fn header(b: &[u8]) -> bool {
    b.len() >= 13
        && b.starts_with(b"PG")
        && match b[10] {
            0x16 => len(b) >= 21,
            0x80 => len(b) == 13,
            0x14 | 0x15 | 0x17 => true,
            _ => false,
        }
}
pub(crate) fn detect(b: &[u8]) -> bool {
    header(b) && b[10] == 0x16 && b.get(len(b)..len(b) + 2).is_none_or(|s| s == b"PG")
}
fn time(b: &[u8]) -> u32 {
    u32::from_be_bytes(b[2..6].try_into().unwrap())
}
// A sidecar spans less than one clock period. Anchor all probes to the first PTS.
fn pts(first: u32, t: u32) -> i64 {
    i64::from(first) + i64::from(t.wrapping_sub(first))
}
fn oom(_: std::collections::TryReserveError) -> Error {
    Error::Alloc("SUP storage".into())
}

#[derive(Default)]
struct Buffer {
    bytes: Vec<u8>,
    start: usize,
    pos: u64,
    eof: bool,
}
impl Buffer {
    fn data(&self) -> &[u8] {
        &self.bytes[self.start..]
    }
    fn advance(&mut self, n: usize) {
        self.start += n;
        self.pos += n as u64;
    }
    fn fill(&mut self, source: &mut impl ByteSource, n: usize) -> Result<bool, Error> {
        while self.data().len() < n && !self.eof {
            if self.start >= WINDOW {
                self.bytes.drain(..self.start);
                self.start = 0;
            }
            let mut tmp = [0; WINDOW];
            self.bytes.try_reserve(WINDOW).map_err(oom)?;
            let off = self
                .pos
                .checked_add(self.data().len() as u64)
                .ok_or_else(|| Error::Data("SUP offset".into()))?;
            let got = source.read_at(off, &mut tmp).map_err(Error::Io)?;
            self.eof = got == 0;
            self.bytes.extend_from_slice(&tmp[..got]);
        }
        Ok(self.data().len() >= n)
    }
}

pub struct SupDemuxer<S, A> {
    source: S,
    alloc: A,
    limits: Limits,
    tracks: [Track; 1],
    buf: Buffer,
    first: u32,
    shift: i64,
    packet: Vec<u8>,
    pos: u64,
    t: i64,
    diagnostics: Vec<Diagnostic>,
    scanned: u64,
}
impl<S: ByteSource, A: Allocator> SupDemuxer<S, A> {
    pub fn open(mut source: S, alloc: A, limits: Limits) -> Result<Self, Error> {
        let mut buf = Buffer::default();
        if !buf.fill(&mut source, 21)? || !header(buf.data()) || buf.data()[10] != 0x16 {
            return Err(Error::Data("SUP composition".into()));
        }
        let b = buf.data();
        let first = time(b);
        let (width, height) = (word(&b[13..]), word(&b[15..]));
        let video = (width != 0 && height != 0).then_some(VideoParams {
            width,
            height,
            color: None,
            mastering_display: None,
            content_light: None,
            dolby_vision_config: None,
            frame_rate: None,
            field_order: None,
            sample_aspect_ratio: None,
            rotation_degrees: None,
            fourcc: None,
        });
        let duration = if let Some(size) = source.size().filter(|_| source.seekable()) {
            let off = size.saturating_sub(65536);
            let mut tail = Vec::new();
            tail.try_reserve_exact((size - off) as usize).map_err(oom)?;
            tail.resize((size - off) as usize, 0);
            let n = source.read_at(off, &mut tail).map_err(Error::Io)?;
            if n == tail.len() {
                compositions(&tail, off, size, first).last().map(|p| p.t)
            } else {
                None
            }
        } else {
            None
        };
        let track = Track {
            block_addition_mappings: Vec::new(),
            id: 1,
            kind: TrackKind::Subtitle,
            time_base: Rational::new(1, 90000),
            codec: CodecConfig {
                codec: CodecId::HdmvPgs,
                video,
                audio: None,
                nal_format: None,
                extradata: vec![],
            },
            language: None,
            default: true,
            duration,
            name: None,
            forced: false,
            hearing_impaired: false,
            visual_impaired: false,
            original: false,
            commentary: false,
            codec_delay_ns: None,
            seek_preroll_ns: None,
        };
        Ok(Self {
            source,
            alloc,
            limits,
            tracks: [track],
            buf,
            first,
            shift: 0,
            packet: vec![],
            pos: 0,
            t: 0,
            diagnostics: vec![],
            scanned: 0,
        })
    }
    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }
    pub fn take_diagnostics(&mut self) -> Vec<Diagnostic> {
        std::mem::take(&mut self.diagnostics)
    }
    fn drop_set(&mut self, rule: &'static str) -> Result<(), Error> {
        if self.diagnostics.len() < 1024 {
            self.diagnostics.try_reserve(1).map_err(oom)?;
            self.diagnostics.push(Diagnostic {
                rule,
                offset: self.buf.pos,
                track: Some(1),
            });
        }
        self.packet.clear();
        Ok(())
    }
    fn recover(&mut self) -> Result<(), Error> {
        if self.scanned == 0 {
            self.drop_set("SUB-D22")?;
            self.buf.advance(1);
            self.scanned = 1;
        }
        while self.buf.fill(&mut self.source, 13)? {
            if self.scanned > self.limits.max_resync_scan {
                return Err(Error::Limit("SUP resync".into()));
            }
            if header(self.buf.data()) {
                let n = len(self.buf.data());
                self.buf.fill(&mut self.source, n + 13)?;
                let b = self.buf.data();
                if b.len() == n || b.get(n..).is_some_and(header) {
                    self.scanned = 0;
                    return Ok(());
                }
            }
            self.buf.advance(1);
            self.scanned += 1;
        }
        self.buf.advance(self.buf.data().len());
        self.scanned = 0;
        Ok(())
    }
    pub fn read_packet(&mut self) -> Result<Option<Packet>, Error> {
        loop {
            if self.scanned != 0 {
                self.recover()?;
            }
            if !self.buf.fill(&mut self.source, 13)? {
                if !self.packet.is_empty() || !self.buf.data().is_empty() {
                    self.drop_set("SUB-D24")?;
                    self.buf.advance(self.buf.data().len());
                }
                return Ok(None);
            }
            let b = self.buf.data();
            let kind = b[10];
            let n = len(b);
            if !b.starts_with(b"PG")
                || (kind == 0x16 && n < 21)
                || (kind == 0x80 && n != 13)
                || !self.buf.fill(&mut self.source, n)?
                || (kind != 0x80
                    && self.buf.fill(&mut self.source, n + 2)?
                    && &self.buf.data()[n..n + 2] != b"PG")
            {
                self.recover()?;
                continue;
            }
            if kind == 0x16 {
                if !self.packet.is_empty() {
                    self.drop_set("SUB-D23")?;
                }
                self.pos = self.buf.pos;
                self.t = pts(self.first, time(self.buf.data())) + self.shift;
            } else if self.packet.is_empty() {
                self.buf.advance(n);
                continue;
            }
            if (self.packet.len() as u64) + (n - 10) as u64 > self.limits.max_packet_size {
                return Err(Error::Limit("SUP packet".into()));
            }
            self.packet.try_reserve(n - 10).map_err(oom)?;
            self.packet.extend_from_slice(&self.buf.data()[10..n]);
            self.buf.advance(n);
            if kind == 0x80 {
                let keyframe = matches!(self.packet[10], 0x40 | 0x80);
                let data = self
                    .alloc
                    .alloc_copy(&self.packet)
                    .map_err(|_| Error::Alloc("SUP packet".into()))?;
                self.packet.clear();
                return Ok(Some(Packet {
                    side_data: Vec::new(),
                    track_id: 1,
                    pts: Some(self.t),
                    dts: Some(self.t),
                    duration: 0,
                    keyframe,
                    pos: self.pos,
                    data,
                    trim_start_samples: 0,
                    trim_end_samples: 0,
                }));
            }
        }
    }
    pub fn resume(&mut self, source: S, timeline: Timeline) -> Result<(), Error>
    where
        A: Clone,
    {
        let mut next = Self::open(source, self.alloc.clone(), self.limits)?;
        if next.tracks[0].codec != self.tracks[0].codec {
            return Err(Error::NotContinuation);
        }
        next.shift = match timeline {
            Timeline::Continues => 0,
            Timeline::StartsAt(us) => ticks(us),
        };
        *self = next;
        Ok(())
    }
    pub fn seek(&mut self, time_us: i64) -> Result<SeekOutcome, Error> {
        let Some(size) = self.source.size().filter(|_| self.source.seekable()) else {
            return Ok(SeekOutcome::NeedsReopen { time_us });
        };
        self.source
            .hint(TransportHint::SeekTarget { offset: 0, len: 0 });
        let target = ticks(time_us) - self.shift;
        let best = self.find_landing(size, target)?;
        self.source.hint(TransportHint::SeekTarget {
            offset: best.pos,
            len: (size - best.pos).min(WINDOW as u64),
        });
        self.buf = Buffer {
            pos: best.pos,
            ..Buffer::default()
        };
        self.packet.clear();
        self.scanned = 0;
        Ok(SeekOutcome::Done {
            landed_us: ((best.t + self.shift) as i128 * 100 / 9)
                .clamp(i64::MIN as i128, i64::MAX as i128) as i64,
        })
    }
    // Probe independently of the read cursor so an interruption preserves pending data.
    fn find_landing(&mut self, size: u64, target: i64) -> Result<Point, Error> {
        let mut best = Point {
            pos: 0,
            t: self.first.into(),
            key: false,
        };
        let (mut low, mut high) = (0, size);
        let mut budget = self.limits.max_sup_seek_bytes;
        let mut bytes = Vec::new();
        // Interpolate once. Subsequent pivots halve the remaining byte interval
        // even when display sets vary widely in size.
        let first = i64::from(self.first);
        let mut estimate = self.tracks[0]
            .duration
            .filter(|&end| end > first)
            .map(|end| {
                let elapsed = (target - first).clamp(0, end - first);
                (u128::from(size) * elapsed as u128 / (end - first) as u128) as u64
            });
        let mut previous = None;
        let mut probes = self.limits.max_sup_seek_probes;
        while high > best.pos + 1 && probes > 0 {
            let mid = estimate.take().unwrap_or(low + (high - low) / 2);
            let end = mid
                .saturating_add(SEEK_WINDOW / 2)
                .max(SEEK_WINDOW)
                .min(high);
            let mut right = end;
            let mut backwards = end == high;
            let mut width = SEEK_WINDOW;
            // Empty windows tell us nothing about time. Extend the search
            // left without fetching their bytes again.
            loop {
                if probes == 0 {
                    return Ok(best);
                }
                probes -= 1;
                let left = right.saturating_sub(width);
                let adjacent = previous == Some(right);
                if !probe(
                    &mut self.source,
                    &mut bytes,
                    left..right,
                    size,
                    adjacent,
                    &mut budget,
                )? {
                    return Ok(best);
                }
                previous = Some(left);
                let mut found = false;
                let mut upper = false;
                for p in compositions(&bytes, left, size, self.first).take_while(|p| p.pos < right)
                {
                    if p.t > target {
                        upper = true;
                        break;
                    }
                    found = true;
                    if p.key && p.pos >= best.pos {
                        best = p;
                    }
                }
                if upper || backwards {
                    // Once the time boundary is known, only a standalone
                    // composition matters. Grow across normal sets too.
                    if best.pos >= left {
                        return Ok(best);
                    }
                    if upper && !found && left > low {
                        high = left;
                        break;
                    }
                    backwards = true;
                } else if found || left <= low {
                    low = end;
                    break;
                }
                right = left;
                width = (width * 2).min(512 * 1024);
            }
        }
        Ok(best)
    }
}
fn ticks(us: i64) -> i64 {
    (us as i128 * 9 / 100) as i64
}
#[derive(Clone, Copy)]
struct Point {
    pos: u64,
    t: i64,
    key: bool,
}
fn compositions(b: &[u8], off: u64, size: u64, first: u32) -> impl Iterator<Item = Point> + '_ {
    b.iter().enumerate().filter_map(move |(i, &c)| {
        if c != b'P' {
            return None;
        }
        let s = &b[i..];
        if !header(s) || s[10] != 0x16 || s.len() < 21 {
            return None;
        }
        let pos = off + i as u64;
        if size - pos != len(s) as u64 && !s.get(len(s)..).is_some_and(header) {
            return None;
        }
        Some(Point {
            pos,
            t: pts(first, time(s)),
            key: matches!(s[20], 0x40 | 0x80),
        })
    })
}

// Keep the beginning of the previous window for headers straddling a
// backwards step. A composition plus the next header needs at most 65561 bytes.
fn probe(
    source: &mut impl ByteSource,
    bytes: &mut Vec<u8>,
    range: std::ops::Range<u64>,
    size: u64,
    adjacent: bool,
    budget: &mut u64,
) -> Result<bool, Error> {
    let width = (range.end - range.start) as usize;
    let keep = if adjacent { bytes.len().min(65561) } else { 0 };
    bytes.truncate(keep);
    bytes.try_reserve(width).map_err(oom)?;
    bytes.resize(width + keep, 0);
    bytes.copy_within(..keep, width);
    let mut count = if adjacent {
        width
    } else {
        (size - range.start).min(width as u64 + 34) as usize
    };
    let mut used = 0;
    loop {
        let extra = count - used;
        if extra as u64 > *budget {
            return Ok(false);
        }
        *budget -= extra as u64;
        if count > bytes.len() {
            bytes.try_reserve(count - bytes.len()).map_err(oom)?;
            bytes.resize(count, 0);
        }
        while used < count {
            let n = source
                .read_at(range.start + used as u64, &mut bytes[used..count])
                .map_err(Error::Io)?;
            if n == 0 {
                return Ok(false);
            }
            used += n;
        }
        used = bytes.len();
        let mut needed = used;
        for (i, &c) in bytes[..width].iter().enumerate() {
            if c == b'P' && header(&bytes[i..]) && bytes[i + 10] == 0x16 {
                needed = needed.max(i + len(&bytes[i..]) + 13);
            }
        }
        count = (size - range.start).min(needed as u64) as usize;
        if count == used {
            return Ok(true);
        }
    }
}

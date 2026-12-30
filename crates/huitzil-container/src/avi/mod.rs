// SPDX-License-Identifier: MPL-2.0
//! AVI and chained OpenDML RIFF segments.
mod header;
mod index;
pub use crate::{SeekOutcome, Timeline, audio_io::Error};
use crate::{
    audio_io::*,
    wave_format::{long, word},
};
use huitzil_core::*;

type Id = [u8; 4];
// Called on a checked chunk or fixed-size field.
fn id(d: &[u8]) -> Id {
    d[..4].try_into().unwrap()
}
fn stream(tag: Id) -> Option<usize> {
    if !tag[..2].iter().all(u8::is_ascii_digit) || !matches!(&tag[2..], b"dc" | b"db" | b"wb") {
        return None;
    }
    Some(usize::from((tag[0] - b'0') * 10 + tag[1] - b'0'))
}
fn rescale(n: i64, b: Rational, hz: u32) -> i64 {
    (i128::from(n) * i128::from(b.num) * i128::from(hz) / i128::from(b.den))
        .clamp(i64::MIN.into(), i64::MAX.into()) as i64
}

// AVI-D03: accumulate bytes before rounding to sample ticks.
#[derive(Clone, Copy)]
struct Clock {
    start: i64,
    bytes: u32,
    rate: u32,
    next: i64,
}
impl Clock {
    fn time(self) -> i64 {
        self.start.saturating_add(if self.bytes == 0 {
            self.next
        } else {
            scale(self.next, self.rate, self.bytes)
        })
    }
    fn stamp(&mut self, n: u32, audio: bool) -> (i64, i64) {
        let t = self.time();
        self.next = self.next.saturating_add(if self.bytes != 0 {
            n.into()
        } else {
            i64::from(n != 0 || !audio)
        });
        (t, self.time().saturating_sub(t))
    }
}
#[derive(Clone, Copy)]
struct Entry {
    pos: u64,
    tag: Id,
    n: u32,
    key: bool,
    track: u8,
}
impl Entry {
    fn end(self) -> u64 {
        self.pos
            .saturating_add(8 + u64::from(self.n) + u64::from(self.n & 1))
    }
}
pub struct AviDemuxer<S, A> {
    r: Reader<S>,
    a: A,
    tracks: Vec<Track>,
    clocks: Vec<Clock>,
    super_indexes: Vec<Vec<u8>>,
    legacy: Vec<(u64, Vec<u8>)>,
    movies: Vec<(u64, u64)>,
    index: Vec<Entry>,
    cursor: usize,
    ends: Vec<u64>,
    pending_pad: bool,
    done: bool,
    skip: Vec<u64>,
}
impl<S: ByteSource, A: Allocator> AviDemuxer<S, A> {
    pub fn open(source: S, a: A, limits: Limits) -> Result<Self, Error> {
        let mut m = Self {
            r: Reader::new(source, limits),
            a,
            tracks: vec![],
            clocks: vec![],
            super_indexes: vec![],
            legacy: vec![],
            movies: vec![],
            index: vec![],
            cursor: 0,
            ends: vec![],
            pending_pad: false,
            done: false,
            skip: vec![],
        };
        m.r.fill(12)?;
        if !m.r.bytes().starts_with(b"RIFF")
            || !matches!(m.r.bytes().get(8..12), Some(b"AVI " | b"AVIX"))
        {
            return Err(Error::NoSync);
        }
        let seek = m.r.source.seekable();
        let mut budget = limits.max_box_size;
        let mut chunks = 0u64;
        while let Some(e) = m.chunk()? {
            chunks += 1;
            check("chunks", chunks, limits.max_mkv_index_entries as u64)?;
            let size = u64::from(e.n);
            match &e.tag {
                b"RIFF" => m.enter(e)?,
                b"LIST" if e.n >= 4 => {
                    let kind = m.r.take(4)?;
                    match kind.as_slice() {
                        b"hdrl" if m.tracks.is_empty() => {
                            check("header", size, budget)?;
                            budget -= size;
                            let d = m.r.take(e.n as usize - 4)?;
                            m.header(&d)?;
                        }
                        b"movi" => {
                            check(
                                "segments",
                                m.movies.len() as u64 + 1,
                                limits.max_mkv_index_entries as u64,
                            )?;
                            m.movies.push((m.r.pos, e.pos + 8 + size));
                            if !seek {
                                m.ends.push(e.pos + 8 + size);
                                break;
                            }
                        }
                        _ => (),
                    }
                }
                b"idx1" if seek && size > 0 => {
                    if let Some(&(start, _)) = m.movies.last() {
                        check("index", size, budget)?;
                        budget -= size;
                        m.legacy.push((start - 4, m.r.take(e.n as usize)?))
                    }
                }
                _ => (),
            }
            if &e.tag != b"RIFF" {
                m.forward(e.end())?
            }
            if m.movies.is_empty() {
                check("header", m.r.pos, limits.max_box_size)?
            }
        }
        if m.movies.is_empty() || m.tracks.is_empty() {
            return Err(Error::NoSync);
        }
        m.skip = vec![0; m.tracks.len()];
        if seek {
            m.load_index()?;
            m.legacy.clear();
            // Probe one indexed payload per compressed audio stream before
            // returning track metadata to the client.
            for t in &mut m.tracks {
                if matches!(t.codec.codec, CodecId::Dts | CodecId::Ac3)
                    && let Some(e) = m
                        .index
                        .iter()
                        .find(|e| e.n > 0 && stream(e.tag) == Some(t.id as usize))
                {
                    m.r.jump(e.pos + 8);
                    let n = u64::from(e.n).min(limits.max_packet_size).min(65536) as usize;
                    m.r.fill(n)?;
                    if let Some(d) = m.r.bytes().get(..n) {
                        profile(t, d)
                    }
                }
            }
        }
        Ok(m)
    }
    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }
    /// Returns the first packet time of each stream (in track ticks) and the earliest
    /// audio/video origin in microseconds.
    #[must_use]
    pub fn first_times(&self) -> crate::FirstTimes {
        let starts = self.clocks.iter().map(|c| Some(c.start)).collect();
        crate::FirstTimes::new(&self.tracks, starts)
    }
    pub fn take_diagnostics(&mut self) -> Vec<Diagnostic> {
        std::mem::take(&mut self.r.diagnostics)
    }
    fn forward(&mut self, to: u64) -> Result<(), Error> {
        let n = to.saturating_sub(self.r.pos);
        if n <= self.r.bytes().len() as u64 {
            self.r.advance(n as usize)
        } else if self.r.source.seekable() {
            self.r.jump(to)
        } else {
            check("skip", n, self.r.limits.max_raw_index_scan_bytes)?;
            while self.r.pos < to {
                self.r.fill(1)?;
                let count = (to - self.r.pos).min(self.r.bytes().len() as u64);
                if count == 0 {
                    self.r.warn("AVI-D07");
                    self.done = true;
                    break;
                }
                self.r.advance(count as usize)
            }
        }
        Ok(())
    }
    fn enter(&mut self, e: Entry) -> Result<(), Error> {
        if e.n < 4 || self.ends.len() >= 4 {
            return Err(Error::NoSync);
        }
        self.r.take(4)?;
        self.ends.push(e.pos + 8 + u64::from(e.n));
        Ok(())
    }
    // AVI-D01, AVI-D07. A LIST size includes its type but excludes its pad.
    fn chunk(&mut self) -> Result<Option<Entry>, Error> {
        while let Some(&end) = self.ends.last() {
            if self.r.pos < end {
                break;
            }
            self.ends.pop();
            self.forward(end.saturating_add(end & 1))?;
        }
        if self.done {
            return Ok(None);
        }
        self.r.fill(8)?;
        if self.r.bytes().len() < 8 {
            if !self.r.bytes().is_empty() || !self.ends.is_empty() {
                self.r.warn("AVI-D07")
            }
            return Ok(None);
        }
        let d = self.r.bytes();
        let mut e = Entry {
            pos: self.r.pos,
            tag: id(d),
            n: long(&d[4..]),
            key: false,
            track: u8::MAX,
        };
        let end = self
            .ends
            .last()
            .copied()
            .unwrap_or(u64::MAX)
            .min(self.r.source.size().unwrap_or(u64::MAX));
        if e.end() > end {
            self.r.warn("AVI-D07");
            if !matches!(&e.tag, b"RIFF" | b"LIST") || end.saturating_sub(e.pos) < 12 {
                return Ok(None);
            }
            e.n = (end - e.pos - 8).min(u64::from(e.n)) as u32;
        }
        self.r.advance(8);
        Ok(Some(e))
    }
    fn next_media(&mut self) -> Result<Option<Entry>, Error> {
        let start = self.r.pos;
        let mut chunks = 0u64;
        while !self.r.source.seekable() || self.ends.first().is_some_and(|&end| self.r.pos < end) {
            let Some(mut e) = self.chunk()? else { break };
            chunks += 1;
            check("chunks", chunks, self.r.limits.max_mkv_index_entries as u64)?;
            check(
                "scan",
                e.pos - start,
                self.r.limits.max_raw_index_scan_bytes,
            )?;
            if matches!(&e.tag, b"LIST" | b"RIFF") && e.n >= 4 {
                self.r.fill(4)?;
                if matches!(self.r.bytes().get(..4), Some(b"rec " | b"movi" | b"AVIX")) {
                    self.enter(e)?;
                    continue;
                }
            } else if let Some(i) = stream(e.tag)
                && let Some(t) = self.tracks.get(i)
            {
                e.key = t.kind == TrackKind::Audio || t.codec.codec == CodecId::Mjpeg;
                return Ok(Some(e));
            } else if !matches!(&e.tag, b"JUNK" | b"idx1" | b"indx") && !e.tag.starts_with(b"ix") {
                self.r.warn("AVI-D07")
            }
            self.forward(e.end())?;
        }
        Ok(None)
    }
    pub fn read_packet(&mut self) -> Result<Option<Packet>, Error> {
        loop {
            let e = if self.r.source.seekable() {
                let Some(&e) = self.index.get(self.cursor) else {
                    return Ok(None);
                };
                self.cursor += 1;
                if !self.matches_header(e)? {
                    self.r.warn("AVI-D07");
                    continue;
                }
                self.r.advance(8);
                e
            } else {
                if self.pending_pad {
                    self.forward(self.r.pos.saturating_add(1))?;
                    self.pending_pad = false
                }
                let Some(e) = self.next_media()? else {
                    return Ok(None);
                };
                self.pending_pad = e.n & 1 != 0;
                e
            };
            let i = stream(e.tag).ok_or(Error::NoSync)?;
            if e.pos < self.skip[i] {
                continue;
            }
            let t = &mut self.tracks[i];
            let audio = t.kind == TrackKind::Audio;
            let (ts, duration) = self.clocks[i].stamp(e.n, audio);
            if e.n == 0 {
                continue;
            }
            check("packet", e.n.into(), self.r.limits.max_packet_size)?;
            let n = e.n as usize;
            self.r.fill(n)?;
            let Some(d) = self.r.bytes().get(..n) else {
                self.r.warn("AVI-D07");
                self.done = true;
                self.cursor = self.index.len();
                return Ok(None);
            };
            if !self.r.source.seekable() {
                profile(t, d)
            }
            let mut p = packet(&mut self.a, d, self.r.pos, ts, duration)?;
            p.track_id = t.id;
            p.keyframe =
                audio || e.key || (!self.r.source.seekable() && ts == self.clocks[i].start);
            // AVI-D04. No composition offsets are present.
            if matches!(
                t.codec.codec,
                CodecId::H264
                    | CodecId::Hevc
                    | CodecId::Mpeg4Visual
                    | CodecId::Mpeg1Video
                    | CodecId::Mpeg2Video
                    | CodecId::Wmv3
            ) {
                p.pts = None
            }
            self.r.advance(n);
            return Ok(Some(p));
        }
    }
    fn forward_or_jump(&mut self, pos: u64) -> Result<(), Error> {
        if pos < self.r.pos {
            self.r.jump(pos);
            Ok(())
        } else {
            self.forward(pos)
        }
    }
    pub fn resume(&mut self, source: S, timeline: Timeline) -> Result<(), Error>
    where
        A: Clone,
    {
        let mut m = Self::open(source, self.a.clone(), self.r.limits)?;
        if m.tracks.len() != self.tracks.len() {
            return Err(Error::NotContinuation);
        }
        for (i, t) in m.tracks.iter().enumerate() {
            let mut previous = self.tracks[i].codec.clone();
            if !m.r.source.seekable()
                && let Some(a) = &mut previous.audio
            {
                a.profile = None;
                if previous.codec == CodecId::Eac3 {
                    previous.codec = CodecId::Ac3
                }
            }
            if t.codec != previous || t.time_base != self.tracks[i].time_base {
                return Err(Error::NotContinuation);
            }
            m.clocks[i].start = match timeline {
                Timeline::Continues => self.clocks[i].time(),
                Timeline::StartsAt(us) => (i128::from(us) * i128::from(t.time_base.den)
                    / (1000000 * i128::from(t.time_base.num)))
                .clamp(i64::MIN.into(), i64::MAX.into())
                    as i64,
            }
        }
        *self = m;
        Ok(())
    }
}

fn profile(t: &mut Track, d: &[u8]) {
    if let Some(a) = &mut t.codec.audio
        && a.profile.is_none()
    {
        if t.codec.codec == CodecId::Ac3
            && let Some(crate::audio_frames::FrameMatch::Complete(f)) =
                crate::audio_frames::parse_ac3_eac3_frame_mode::<true>(d)
        {
            t.codec.codec = f.refined_codec.unwrap_or(CodecId::Ac3)
        }
        a.profile = crate::audio_profile(t.codec.codec, d)
    }
}

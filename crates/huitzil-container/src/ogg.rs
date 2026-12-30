// SPDX-License-Identifier: MPL-2.0
//! Ogg physical pages and independent logical audio streams.
pub use crate::{SeekOutcome, Timeline, audio_io::Error};
use crate::{audio_io::*, flac, xiph::*};
use huitzil_core::*;
use std::collections::VecDeque;

struct Page {
    pos: u64,
    serial: u32,
    flags: u8,
    g: i64,
    data: Vec<u8>,
}
const CRC32: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0;
    while i < 256 {
        let mut c = (i as u32) << 24;
        let mut bit = 0;
        while bit < 8 {
            c = if c >> 31 != 0 {
                (c << 1) ^ 0x04c11db7
            } else {
                c << 1
            };
            bit += 1;
        }
        table[i] = c;
        i += 1;
    }
    table
};
fn crc32(mut c: u32, d: &[u8]) -> u32 {
    for &b in d {
        c = (c << 8) ^ CRC32[((c >> 24) as u8 ^ b) as usize];
    }
    c
}
fn valid(d: &[u8]) -> bool {
    let c = crc32(0, &d[..22]);
    let c = crc32(c, &[0; 4]);
    let c = crc32(c, &d[26..]);
    c.to_le_bytes() == d[22..26]
}
fn page<S: ByteSource>(r: &mut Reader<S>, budget: u64) -> Result<Option<Page>, Error> {
    let start = r.pos;
    while r.pos - start < budget {
        r.fill(27)?;
        let d = r.bytes();
        if d.len() < 27 {
            if !d.is_empty() {
                r.warn("OGG-D01");
                let n = r.bytes().len();
                r.advance(n)
            }
            return Ok(None);
        }
        if !d.starts_with(b"OggS\0") {
            if r.pos == start {
                r.warn("OGG-D01")
            }
            r.advance(1);
            continue;
        }
        let h = 27 + usize::from(d[26]);
        r.fill(h)?;
        let n = h + r
            .bytes()
            .get(27..h)
            .unwrap_or_default()
            .iter()
            .map(|&x| usize::from(x))
            .sum::<usize>();
        r.fill(n)?;
        if r.bytes().len() < n {
            r.warn("OGG-D01");
            let n = r.bytes().len();
            r.advance(n);
            return Ok(None);
        }
        if !valid(&r.bytes()[..n]) {
            r.warn("OGG-D01");
            r.advance(n);
            continue;
        }
        let pos = r.pos;
        let data = r.take(n)?;
        return Ok(Some(Page {
            pos,
            serial: u32::from_le_bytes(data[14..18].try_into().unwrap()),
            flags: data[5],
            g: i64::from_le_bytes(data[6..14].try_into().unwrap()),
            data,
        }));
    }
    Ok(None)
}
#[derive(Clone, Default)]
struct Stream {
    serial: u32,
    partial: Vec<u8>,
    headers: Vec<Vec<u8>>,
    vorbis: Option<VorbisState>,
    skip: i64,
    next: i64,
    base: i64,
    eos: bool,
    ready: bool,
    seq: Option<u32>,
}
impl Stream {
    fn for_each_packet(
        &mut self,
        p: &Page,
        limit: u64,
        mut on_packet: impl FnMut(&mut Self, &[u8]) -> Result<(), Error>,
    ) -> Result<(), Error> {
        let d = &p.data;
        let seq = u32::from_le_bytes(d[18..22].try_into().unwrap());
        if p.flags & 1 == 0 || self.seq != Some(seq) {
            self.partial.clear()
        }
        self.seq = Some(seq.wrapping_add(1));
        let mut discard = p.flags & 1 != 0 && self.partial.is_empty();
        let mut at = 27 + usize::from(d[26]);
        for &l in &d[27..at] {
            let end = at + usize::from(l);
            if !discard {
                if self.partial.is_empty() && l < 255 {
                    check("packet", u64::from(l), limit)?;
                    on_packet(self, &d[at..end])?;
                } else {
                    check("packet", self.partial.len() as u64 + u64::from(l), limit)?;
                    self.partial.extend_from_slice(&d[at..end]);
                    if l < 255 {
                        let pkt = std::mem::take(&mut self.partial);
                        let res = on_packet(self, &pkt);
                        self.partial = pkt;
                        self.partial.clear();
                        res?;
                    }
                }
            }
            if l < 255 {
                discard = false
            }
            at = end
        }
        Ok(())
    }
    fn config(&mut self) -> Result<Option<Track>, Error> {
        let h = &self.headers[0];
        let t = if h.starts_with(b"OpusHead") && h.len() >= 19 {
            if self.headers.len() < 2 {
                return Ok(None);
            }
            if !self.headers[1].starts_with(b"OpusTags") {
                return Err(Error::NoSync);
            }
            self.skip = i64::from(u16::from_le_bytes([h[10], h[11]]));
            let mut t = track(CodecId::Opus, 48000, h[9].into(), None, h.clone())?;
            t.codec_delay_ns = Some((self.skip * 1000000000 / 48000) as _);
            t.seek_preroll_ns = Some(80000000);
            t
        } else if h.starts_with(b"\x01vorbis") && h.len() >= 30 {
            if self.headers.len() < 3 {
                return Ok(None);
            }
            let mut extra = vec![2];
            for v in &self.headers[..2] {
                extra.extend(std::iter::repeat_n(255, v.len() / 255));
                extra.push((v.len() % 255) as u8)
            }
            for v in &self.headers {
                extra.extend(v)
            }
            self.vorbis = VorbisState::from_codec_private(&extra);
            track(
                CodecId::Vorbis,
                u32::from_le_bytes(h[12..16].try_into().unwrap()),
                h[11].into(),
                None,
                extra,
            )?
        } else if h.starts_with(b"\x7fFLAC\x01") && h.len() == 51 && &h[9..13] == b"fLaC" {
            if self.headers.len() < 2
                || self
                    .headers
                    .last()
                    .and_then(|v| v.first())
                    .is_none_or(|b| b & 128 == 0)
            {
                return Ok(None);
            }
            flac::info(&h[17..])?
        } else {
            return Err(Error::NoSync);
        };
        self.ready = true;
        self.next = self.base.saturating_sub(self.skip);
        self.headers.clear();
        Ok(Some(t))
    }
}
pub struct OggDemuxer<S, A> {
    r: Reader<S>,
    a: A,
    tracks: Vec<Track>,
    streams: Vec<Stream>,
    initial: Vec<Stream>,
    origin: u64,
    q: VecDeque<Packet>,
    stop: bool,
    chain: bool,
}
impl<S: ByteSource, A: Allocator> OggDemuxer<S, A> {
    pub fn open(source: S, a: A, limits: Limits) -> Result<Self, Error> {
        let mut m = Self {
            r: Reader::new(source, limits),
            a,
            tracks: vec![],
            streams: vec![],
            initial: vec![],
            origin: 0,
            q: VecDeque::new(),
            stop: false,
            chain: false,
        };
        loop {
            let p = page(&mut m.r, limits.max_resync_scan)?.ok_or(Error::NoSync)?;
            check("headers", m.r.pos, limits.max_ts_open_probe_bytes)?;
            let bos = p.flags & 2 != 0;
            m.process(p)?;
            if !bos && !m.streams.is_empty() && m.streams.iter().all(|s| s.ready) {
                break;
            }
        }
        m.origin = m.r.pos;
        m.initial = m.streams.clone();
        if m.r.source.seekable()
            && let Some(size) = m.r.source.size()
        {
            let warnings = m.r.diagnostics.len();
            m.r.jump(size.saturating_sub(limits.max_ts_tail_window_bytes));
            while let Some(p) = page(&mut m.r, limits.max_ts_tail_window_bytes)? {
                if p.flags & 4 != 0
                    && p.g >= 0
                    && let Some(i) = m.streams.iter().position(|s| s.serial == p.serial)
                {
                    m.tracks[i].duration = Some(p.g.saturating_sub(m.streams[i].skip))
                }
            }
            m.r.diagnostics.truncate(warnings);
            m.r.jump(m.origin)
        }
        Ok(m)
    }
    fn process(&mut self, p: Page) -> Result<(), Error> {
        if p.flags & 2 != 0 {
            let d = &p.data[27 + usize::from(p.data[26])..];
            if ![&b"OpusHead"[..], b"\x01vorbis", b"\x7fFLAC"]
                .iter()
                .any(|h| d.starts_with(h))
            {
                return Ok(());
            }
            if !self.streams.is_empty() && self.streams.iter().all(|s| s.eos) {
                self.chain = true
            }
            if self.chain {
                let Some(s) = self.streams.iter_mut().find(|s| s.eos) else {
                    return self.changed();
                };
                *s = Stream {
                    serial: p.serial,
                    base: s.next,
                    ..Default::default()
                };
            } else {
                check(
                    "tracks",
                    self.streams.len() as u64 + 1,
                    self.r.limits.max_tracks as u64,
                )?;
                self.streams.push(Stream {
                    serial: p.serial,
                    ..Default::default()
                });
                self.tracks.push(track(CodecId::Flac, 1, 1, None, vec![])?);
            }
        }
        let Some(i) = self
            .streams
            .iter()
            .position(|s| s.serial == p.serial && !s.eos)
        else {
            return Ok(());
        };
        let before = self.q.len();
        let mut changed = false;
        let limit = self.r.limits.max_packet_size;
        let tracks = &mut self.tracks;
        let alloc = &mut self.a;
        let q = &mut self.q;
        let chain = self.chain;
        let s = &mut self.streams[i];
        s.for_each_packet(&p, limit, |s, d| {
            if !s.ready {
                check("headers", s.headers.len() as u64 + 1, 65536)?;
                s.headers.push(d.to_vec());
                if let Some(mut t) = s.config()? {
                    t.id = i as u32 + 1;
                    t.default = i == 0;
                    if chain && tracks[i].codec != t.codec {
                        changed = true;
                        return Ok(());
                    }
                    tracks[i] = t
                }
                return Ok(());
            }
            if changed || d.is_empty() {
                return Ok(());
            }
            let t = &tracks[i];
            let len = match t.codec.codec {
                CodecId::Opus => opus_packet_samples(d).filter(|&n| n <= 5760).map(i64::from),
                CodecId::Vorbis => s.vorbis.as_mut().and_then(|v| {
                    let n = v.packet_samples(d)?;
                    Some(i64::from(if n == 0 { v.prev_blocksize? / 2 } else { n }))
                }),
                _ => flac::header(d, 1).map(|v| v.1),
            };
            let mut b = packet(alloc, d, p.pos, s.next, len.unwrap_or(0))?;
            b.track_id = t.id;
            if s.next < s.base {
                b.trim_start_samples = (s.base - s.next).min(b.duration) as u32
            }
            s.next = s.next.saturating_add(b.duration);
            q.push_back(b);
            Ok(())
        })?;
        if changed {
            return self.changed();
        }
        s.eos = p.flags & 4 != 0;
        if self.q.len() > before && p.g >= 0 {
            let end = s.base.saturating_add(p.g).saturating_sub(s.skip);
            let delta = end.saturating_sub(s.next);
            if s.eos && delta < 0 {
                let b = self.q.back_mut().unwrap();
                b.trim_end_samples = delta.saturating_neg().min(b.duration) as u32;
                b.duration -= i64::from(b.trim_end_samples)
            } else {
                for b in self.q.iter_mut().skip(before) {
                    b.pts = b.pts.map(|x| x.saturating_add(delta));
                    b.dts = b.pts
                }
            }
            s.next = end
        }
        Ok(())
    }
    fn changed(&mut self) -> Result<(), Error> {
        self.r.warn("OGG-D04");
        self.stop = true;
        Ok(())
    }
    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }
    pub fn take_diagnostics(&mut self) -> Vec<Diagnostic> {
        std::mem::take(&mut self.r.diagnostics)
    }
    pub fn read_packet(&mut self) -> Result<Option<Packet>, Error> {
        loop {
            if let Some(b) = self.q.pop_front() {
                return Ok(Some(b));
            }
            if self.stop {
                return Ok(None);
            }
            let budget = self.r.limits.max_resync_scan;
            let Some(p) = page(&mut self.r, budget)? else {
                if self.streams.iter().any(|s| !s.eos) {
                    self.r.warn("OGG-D01")
                }
                self.stop = true;
                return Ok(None);
            };
            self.process(p)?
        }
    }
    pub fn seek(&mut self, us: i64) -> Result<SeekOutcome, Error> {
        if !self.r.source.seekable() {
            return Ok(SeekOutcome::NeedsReopen { time_us: us });
        }
        let rate = self.tracks[0].time_base.den;
        let goal = scale(
            if self.tracks[0].codec.codec == CodecId::Opus {
                us.saturating_sub(80000)
            } else {
                us
            },
            rate,
            1000000,
        );
        self.streams = self.initial.clone();
        self.q.clear();
        self.stop = false;
        self.chain = false;
        let s = &mut self.streams[0];
        let mut lo = self.origin;
        let mut hi = self.r.source.size().unwrap_or(lo);
        let warnings = self.r.diagnostics.len();
        for _ in 0..self.r.limits.max_ts_seek_probes {
            if hi <= lo {
                break;
            }
            let mid = lo + (hi - lo) / 2;
            self.r.jump(mid);
            let budget = self.r.limits.max_ts_seek_probe_bytes;
            let mut found = false;
            while self.r.pos - mid < budget {
                let Some(p) = page(&mut self.r, budget)? else {
                    break;
                };
                if p.serial == s.serial && p.g >= 0 {
                    if p.g - s.skip <= goal && p.flags & 4 == 0 {
                        lo = self.r.pos;
                        s.next = p.g - s.skip;
                        found = true
                    }
                    break;
                }
            }
            if !found {
                hi = mid
            }
        }
        self.r.diagnostics.truncate(warnings);
        self.r.seek_to(lo);
        for s in &mut self.streams {
            if let Some(v) = &mut s.vorbis {
                v.reset()
            }
            s.partial.clear()
        }
        let mut best = None;
        for _ in 0..self.r.limits.max_ts_seek_drop_packets {
            let Some(p) = self.read_packet()? else { break };
            if p.track_id == 1 && p.pts.unwrap_or(0) <= goal {
                best = Some(p)
            } else if best.is_some() || p.track_id == 1 {
                self.q.push_front(p);
                break;
            }
        }
        let landed = best.as_ref().and_then(|p| p.pts).unwrap_or(0);
        if let Some(b) = best {
            self.q.push_front(b)
        }
        Ok(SeekOutcome::Done {
            landed_us: scale(landed, 1000000, rate),
        })
    }
    pub fn resume(&mut self, source: S, timeline: Timeline) -> Result<(), Error>
    where
        A: Clone,
    {
        let mut n = Self::open(source, self.a.clone(), self.r.limits)?;
        if !self
            .tracks
            .iter()
            .map(|t| &t.codec)
            .eq(n.tracks.iter().map(|t| &t.codec))
        {
            return Err(Error::NotContinuation);
        }
        for (i, s) in n.streams.iter_mut().enumerate() {
            s.base = match timeline {
                Timeline::Continues => self
                    .q
                    .iter()
                    .find(|p| p.track_id == i as u32 + 1)
                    .and_then(|p| p.pts)
                    .unwrap_or(self.streams[i].next),
                Timeline::StartsAt(t) => scale(t, n.tracks[i].time_base.den, 1000000),
            };
            s.next = s.base.saturating_sub(s.skip)
        }
        *self = n;
        Ok(())
    }
}

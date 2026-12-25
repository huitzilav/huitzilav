// SPDX-License-Identifier: MPL-2.0
//! Native FLAC (RFC 9639 §§8–9).
use crate::audio_io::*;
pub use crate::{SeekOutcome, Timeline, audio_io::Error};
use huitzil_core::*;
use std::collections::BTreeMap;

pub(crate) fn info(d: &[u8]) -> Result<Track, Error> {
    if d.len() != 34 {
        return Err(Error::NoSync);
    }
    let x = u64::from_be_bytes(d[10..18].try_into().unwrap());
    let mut t = track(
        CodecId::Flac,
        (x >> 44) as u32,
        1 + ((x >> 41) & 7) as u16,
        Some(1 + ((x >> 36) & 31) as u8),
        d.to_vec(),
    )?;
    let n = (x & 0xfffffffff) as i64;
    t.duration = (n != 0).then_some(n);
    Ok(t)
}
fn crc(d: &[u8], width: u32, poly: u16) -> u16 {
    let mut v = 0u16;
    for &b in d {
        v ^= (b as u16) << (width - 8);
        for _ in 0..8 {
            v = if v & (1 << (width - 1)) != 0 {
                (v << 1) ^ poly
            } else {
                v << 1
            }
        }
    }
    v & (u16::MAX >> (16 - width))
}
pub(crate) fn header(d: &[u8], fixed: i64) -> Option<(i64, i64)> {
    if d.len() < 6
        || d[0] != 255
        || d[1] & 254 != 248
        || d[3] & 1 != 0
        || d[3] >> 4 > 10
        || d[3] & 14 == 6
    {
        return None;
    }
    let n = d[4].leading_ones() as usize;
    if n == 1 || n > 7 || d.len() < 4 + n {
        return None;
    }
    let mut num = (d[4] & (255 >> n)) as i64;
    let mut i = 5;
    while i < 4 + n {
        if d[i] & 192 != 128 {
            return None;
        }
        num = num * 64 + i64::from(d[i] & 63);
        i += 1
    }
    let len = match d[2] >> 4 {
        0 => return None,
        1 => 192,
        b @ 2..=5 => 576 << (b - 2),
        6 => {
            i += 1;
            1 + i64::from(*d.get(i - 1)?)
        }
        7 => {
            i += 2;
            1 + i64::from(u16::from_be_bytes(d.get(i - 2..i)?.try_into().ok()?))
        }
        b => 256 << (b - 8),
    };
    i += match d[2] & 15 {
        12 => 1,
        13 | 14 => 2,
        15 => return None,
        _ => 0,
    };
    if crc(d.get(..=i)?, 8, 7) != 0 {
        return None;
    }
    Some((if d[1] & 1 == 0 { num * fixed } else { num }, len))
}
pub struct FlacDemuxer<S, A> {
    r: Reader<S>,
    a: A,
    t: Track,
    fixed: i64,
    index: BTreeMap<i64, u64>,
    base: i64,
    next: i64,
}
impl<S: ByteSource, A: Allocator> FlacDemuxer<S, A> {
    pub fn open(source: S, a: A, limits: Limits) -> Result<Self, Error> {
        check("tracks", 1, limits.max_tracks as u64)?;
        let mut r = Reader::new(source, limits);
        r.skip_id3()?;
        if r.take(4)? != b"fLaC" {
            return Err(Error::NoSync);
        }
        let mut t = None;
        let mut index = BTreeMap::new();
        loop {
            let h = r.take(4)?;
            let kind = h[0] & 127;
            let n = u32::from_be_bytes([0, h[1], h[2], h[3]]);
            check(
                "metadata",
                r.pos.saturating_add(n.into()),
                limits.max_box_size,
            )?;
            let d = r.take(n as usize)?;
            match kind {
                0 if t.is_none() => t = Some(info(&d)?),
                0 | 127 => return Err(Error::NoSync),
                _ if t.is_none() => return Err(Error::NoSync),
                3 => {
                    for p in d.as_chunks::<18>().0 {
                        let x = i64::from_be_bytes(p[..8].try_into().unwrap());
                        if x > 0 && index.len() < limits.max_mkv_index_entries {
                            index.insert(x, u64::from_be_bytes(p[8..16].try_into().unwrap()));
                        }
                    }
                }
                _ => (),
            }
            if h[0] & 128 != 0 {
                break;
            }
        }
        let t = t.ok_or(Error::NoSync)?;
        let fixed = i64::from(u16::from_be_bytes(
            t.codec.extradata[2..4].try_into().unwrap(),
        ));
        index.retain(|_, v| {
            if let Some(p) = r.pos.checked_add(*v) {
                *v = p;
                r.source.size().is_none_or(|s| p < s)
            } else {
                false
            }
        });
        index.insert(0, r.pos);
        Ok(Self {
            r,
            a,
            t,
            fixed,
            index,
            base: 0,
            next: 0,
        })
    }
    pub fn tracks(&self) -> &[Track] {
        std::slice::from_ref(&self.t)
    }
    pub fn take_diagnostics(&mut self) -> Vec<Diagnostic> {
        std::mem::take(&mut self.r.diagnostics)
    }
    fn sync(&mut self) -> Result<Option<(i64, i64)>, Error> {
        let start = self.r.pos;
        loop {
            self.r.fill(16)?;
            if self.r.bytes().is_empty() {
                return Ok(None);
            }
            if let Some(h) = header(self.r.bytes(), self.fixed) {
                return Ok(Some(h));
            }
            if self.r.pos == start {
                self.r.warn("FLAC-D02")
            }
            check(
                "sync",
                self.r.pos - start + 1,
                self.r.limits.max_resync_scan,
            )?;
            self.r.advance(1)
        }
    }
    pub fn read_packet(&mut self) -> Result<Option<Packet>, Error> {
        loop {
            let Some((x, len)) = self.sync()? else {
                return Ok(None);
            };
            let mut n = 6;
            loop {
                self.r.fill(n + 16)?;
                let d = self.r.bytes();
                if n >= d.len() || header(&d[n..], self.fixed).is_some() {
                    break;
                }
                n += 1;
                check("frame", n as u64, self.r.limits.max_packet_size)?
            }
            check("frame", n as u64, self.r.limits.max_packet_size)?;
            if crc(&self.r.bytes()[..n], 16, 0x8005) != 0 {
                self.r.warn("FLAC-D02");
                self.r.advance(n);
                continue;
            }
            if self.index.len() < self.r.limits.max_mkv_index_entries {
                self.index.insert(x, self.r.pos);
            }
            let pts = x.saturating_add(self.base);
            let p = packet(&mut self.a, &self.r.bytes()[..n], self.r.pos, pts, len)?;
            self.r.advance(n);
            self.next = pts.saturating_add(len);
            return Ok(Some(p));
        }
    }
    pub fn seek(&mut self, us: i64) -> Result<SeekOutcome, Error> {
        if !self.r.source.seekable() {
            return Ok(SeekOutcome::NeedsReopen { time_us: us });
        }
        let rate = self.t.time_base.den;
        let goal = scale(us, rate, 1000000);
        let (&mut_x, &start) = self.index.range(..=goal).next_back().ok_or(Error::NoSync)?;
        let mut best = (mut_x, start);
        self.r.jump(start);
        self.base = 0;
        while let Some((x, _)) = self.sync()? {
            if x > goal {
                break;
            }
            best = (x, self.r.pos);
            if x == goal || self.read_packet()?.is_none() {
                break;
            }
            check(
                "index scan",
                self.r.pos - start,
                self.r.limits.max_raw_index_scan_bytes,
            )?
        }
        self.r.seek_to(best.1);
        self.next = best.0;
        Ok(SeekOutcome::Done {
            landed_us: scale(best.0, 1000000, rate),
        })
    }
    pub fn resume(&mut self, source: S, timeline: Timeline) -> Result<(), Error>
    where
        A: Clone,
    {
        let mut n = Self::open(source, self.a.clone(), self.r.limits)?;
        if n.t.codec.audio != self.t.codec.audio {
            return Err(Error::NotContinuation);
        }
        n.base = match timeline {
            Timeline::Continues => self.next,
            Timeline::StartsAt(t) => scale(t, n.t.time_base.den, 1000000),
        };
        n.next = n.base;
        *self = n;
        Ok(())
    }
}

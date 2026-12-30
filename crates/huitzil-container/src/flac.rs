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
const CRC8: [u8; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        let mut v = i as u8;
        let mut bit = 0;
        while bit < 8 {
            v = (v << 1) ^ if v & 128 != 0 { 7 } else { 0 };
            bit += 1;
        }
        table[i] = v;
        i += 1;
    }
    table
};
fn crc8(d: &[u8]) -> u8 {
    d.iter().fold(0, |v, &b| CRC8[usize::from(v ^ b)])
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
    if crc8(d.get(..=i)?) != 0 {
        return None;
    }
    Some((if d[1] & 1 == 0 { num * fixed } else { num }, len))
}
const CRC16: [u16; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < 256 {
        let mut v = (i as u16) << 8;
        let mut bit = 0;
        while bit < 8 {
            v = (v << 1) ^ if v & 0x8000 != 0 { 0x8005 } else { 0 };
            bit += 1
        }
        table[i] = v;
        i += 1
    }
    table
};
pub struct FlacDemuxer<S, A> {
    r: Reader<S>,
    a: A,
    t: Track,
    fixed: i64,
    index: BTreeMap<i64, u64>,
    base: i64,
    next: i64,
    // Bytes read again because a frame had no valid end.
    reread: u64,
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
            // FLAC-D04. Load only what is used and step over the rest.
            let used = match kind {
                0 => n as usize,
                3 => (n as usize).min(limits.max_mkv_index_entries.saturating_mul(18)),
                _ => 0,
            };
            check("metadata", used as u64, limits.max_box_size)?;
            let d = r.take(used)?;
            r.skip(n as usize - used)?;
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
            reread: 0,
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
    /// FLAC-D02. Length of the frame at the cursor. Sound can look like a header, so the checksum decides which
    /// header ends the frame. None drops a damaged frame, up to the first header after it.
    fn frame_end(&mut self, len: i64) -> Result<Option<usize>, Error> {
        let audio = self.t.codec.audio.as_ref().ok_or(Error::NoSync)?;
        let bits = u64::from(audio.bits_per_sample.unwrap_or(32)) + 1;
        // Twice the size without compression.
        let longest = (len as u64 * u64::from(audio.channels) * bits / 4 + 1024)
            .min(self.r.limits.max_packet_size);
        let (mut n, mut sum, mut first) = (0usize, 0u16, None);
        let max_pkt = usize::try_from(self.r.limits.max_packet_size).unwrap_or(usize::MAX);
        loop {
            if self.r.bytes().len() < n + 16 {
                self.r.fill(n + 16)?;
            }
            let d = self.r.bytes();
            let end = n >= d.len();
            if n >= 6 && (end || (d[n] == 255 && header(&d[n..], self.fixed).is_some())) {
                if sum == 0 {
                    return Ok(Some(n));
                }
                first.get_or_insert(n);
            }
            if let Some(cut) = first {
                let more = (n - cut) as u64;
                // Junk full of headers must not be read over and over.
                let spent = self.reread + more > (1 << 20) + 4 * self.r.pos;
                if end || n as u64 >= longest || spent {
                    self.reread += more;
                    self.r.warn("FLAC-D02");
                    self.r.advance(cut);
                    return Ok(None);
                }
                sum = sum << 8 ^ CRC16[usize::from((sum >> 8) as u8 ^ d[n])];
                n += 1;
            } else {
                check("frame", n as u64 + 1, self.r.limits.max_packet_size)?;
                sum = sum << 8 ^ CRC16[usize::from((sum >> 8) as u8 ^ d[n])];
                n += 1;
                if n >= 6 {
                    let stop = d.len().saturating_sub(16).min(max_pkt);
                    while n < stop && d[n] != 255 {
                        sum = sum << 8 ^ CRC16[usize::from((sum >> 8) as u8 ^ d[n])];
                        n += 1;
                    }
                }
            }
        }
    }
    pub fn read_packet(&mut self) -> Result<Option<Packet>, Error> {
        loop {
            let Some((x, len)) = self.sync()? else {
                return Ok(None);
            };
            let Some(n) = self.frame_end(len)? else {
                continue;
            };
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

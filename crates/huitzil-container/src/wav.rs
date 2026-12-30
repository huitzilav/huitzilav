// SPDX-License-Identifier: MPL-2.0
//! RIFF, BWF and 64-bit WAVE.
use crate::wave_format::{WaveFormat, long, word};
pub use crate::{SeekOutcome, Timeline, audio_io::Error};
use crate::{audio_frames::*, audio_io::*};
use huitzil_core::*;
#[derive(Clone, Copy)]
enum Packing {
    Plain,
    Swap,
    Fourteen(bool),
}
impl Packing {
    fn decode(self, d: &[u8]) -> Vec<u8> {
        match self {
            Self::Plain => d.to_vec(),
            Self::Swap => d
                .as_chunks::<2>()
                .0
                .iter()
                .flat_map(|w| [w[1], w[0]])
                .collect(),
            Self::Fourteen(le) => {
                let mut out = vec![];
                let mut acc = 0u32;
                let mut bits = 0;
                for w in d.as_chunks::<2>().0 {
                    let x = if le { word(w) } else { word(w).swap_bytes() };
                    acc = (acc << 14) | u32::from(x & 0x3fff);
                    bits += 14;
                    while bits >= 8 {
                        bits -= 8;
                        out.push((acc >> bits) as u8)
                    }
                }
                out
            }
        }
    }
    fn size(self, n: usize) -> usize {
        match self {
            Self::Fourteen(_) => (n * 8).div_ceil(14) * 2,
            Self::Swap => n.next_multiple_of(2),
            _ => n,
        }
    }
}
fn dts(d: &[u8]) -> Option<Packing> {
    Some(match d.get(..4)? {
        [127, 254, 128, 1] => Packing::Plain,
        [254, 127, 1, 128] => Packing::Swap,
        [31, 255, 232, 0] => Packing::Fourteen(false),
        [255, 31, 0, 232] => Packing::Fourteen(true),
        _ => return None,
    })
}
fn frame(d: &[u8], ac3: bool) -> Option<FrameInfo> {
    match if ac3 {
        parse_ac3_eac3_frame_mode::<true>(d)
    } else {
        parse_dts_frame_mode::<true>(d)
    }? {
        FrameMatch::Complete(f) => Some(f),
        _ => None,
    }
}
pub struct WavDemuxer<S, A> {
    r: Reader<S>,
    a: A,
    t: Track,
    start: u64,
    end: u64,
    align: usize,
    packing: Option<Packing>,
    next: i64,
}
impl<S: ByteSource, A: Allocator> WavDemuxer<S, A> {
    pub fn open(source: S, a: A, limits: Limits) -> Result<Self, Error> {
        check("tracks", 1, limits.max_tracks as u64)?;
        let mut r = Reader::new(source, limits);
        let h = r.take(12)?;
        if !matches!(&h[..4], b"RIFF" | b"RF64" | b"BW64") || &h[8..] != b"WAVE" {
            return Err(Error::NoSync);
        }
        let mut fmt = None;
        let mut wide = None;
        let size = loop {
            let h = r.take(8)?;
            let n = long(&h[4..]);
            if &h[..4] == b"data" {
                break if n == u32::MAX {
                    wide.ok_or(Error::NoSync)?
                } else {
                    u64::from(n)
                };
            }
            check(
                "chunks",
                r.pos.saturating_add(n.into()),
                limits.max_box_size,
            )?;
            let d = r.take(n as usize)?;
            if n & 1 != 0 {
                r.take(1)?;
            }
            match &h[..4] {
                b"fmt " if d.len() >= 16 => fmt = Some(d),
                b"ds64" if d.len() >= 28 => {
                    wide = Some(u64::from_le_bytes(d[8..16].try_into().unwrap()))
                }
                _ => (),
            }
        };
        let end = r.pos.checked_add(size).ok_or(Error::NoSync)?;
        let d = fmt.ok_or(Error::NoSync)?;
        let WaveFormat {
            tag,
            channels,
            rate,
            align,
            bits,
        } = crate::wave_format::parse(&d)?;
        let mut packing = None;
        let probe = size.min(32768).min(limits.max_resync_scan) as usize;
        r.fill(probe)?;
        let data = &r.bytes()[..probe.min(r.bytes().len())];
        if tag == 1 && bits == 16 || matches!(tag, 0x2001 | 8) {
            for (i, w) in data.windows(16).enumerate() {
                if let Some(p) = dts(w)
                    && let Some(f) = frame(&p.decode(w), false)
                {
                    let next = i + p.size(f.total_len);
                    if tag != 1 || next == size as usize || data.get(next..).and_then(dts).is_some()
                    {
                        packing = Some(p);
                        r.advance(i);
                        break;
                    }
                }
            }
        } else if tag == 0x2000 {
            packing = Some(Packing::Plain)
        }
        let t = if let Some(p) = packing {
            let d = p.decode(&r.bytes()[..r.bytes().len().min(32)]);
            let f = frame(&d, tag == 0x2000).ok_or(Error::NoSync)?;
            let codec = f.refined_codec.unwrap_or(CodecId::Dts);
            let mut t = track(codec, f.sample_rate, f.channels, None, vec![])?;
            let n = p.size(f.total_len);
            r.fill(n)?;
            if let Some(b) = r.bytes().get(..n) {
                t.codec.audio.as_mut().unwrap().profile = crate::audio_profile(codec, &p.decode(b))
            }
            t.duration = Some(scale(
                (end - r.pos).min(i64::MAX as u64) as i64,
                f.samples as u32,
                n as u32,
            ));
            t
        } else {
            if !matches!((tag, bits), (1, 8 | 16 | 24 | 32 | 64) | (3, 32 | 64))
                || align != usize::from(channels) * usize::from(bits / 8)
                || align == 0
            {
                return Err(Error::NoSync);
            }
            let mut t = track(
                CodecId::Pcm {
                    bits,
                    float: tag == 3,
                    big_endian: false,
                },
                rate,
                channels,
                Some(bits),
                vec![],
            )?;
            t.duration = Some((size / align as u64).min(i64::MAX as u64) as i64);
            t
        };
        Ok(Self {
            start: r.pos,
            r,
            a,
            t,
            end,
            align,
            packing,
            next: 0,
        })
    }
    pub fn tracks(&self) -> &[Track] {
        std::slice::from_ref(&self.t)
    }
    pub fn take_diagnostics(&mut self) -> Vec<Diagnostic> {
        std::mem::take(&mut self.r.diagnostics)
    }
    fn truncated(&mut self) {
        self.r.warn("WAV-D03");
        self.end = self.r.pos
    }
    pub fn read_packet(&mut self) -> Result<Option<Packet>, Error> {
        let remain = self.end.saturating_sub(self.r.pos);
        if remain == 0 {
            return Ok(None);
        }
        let (n, samples, b) = if let Some(p) = self.packing {
            self.r.fill(16)?;
            let h = p.decode(&self.r.bytes()[..self.r.bytes().len().min(16)]);
            let Some(f) = frame(&h, self.t.codec.codec != CodecId::Dts) else {
                self.truncated();
                return Ok(None);
            };
            let n = p.size(f.total_len);
            check("frame", n as u64, self.r.limits.max_packet_size)?;
            self.r.fill(n)?;
            if n as u64 > remain || self.r.bytes().len() < n {
                self.truncated();
                return Ok(None);
            }
            let mut d = p.decode(&self.r.bytes()[..n]);
            d.truncate(f.total_len);
            let b = packet(&mut self.a, &d, self.r.pos, self.next, f.samples as i64)?;
            (n, f.samples as i64, b)
        } else {
            let a = self.align;
            check("block", a as u64, self.r.limits.max_packet_size)?;
            let n = (remain
                .min(self.r.limits.max_packet_size)
                .min((4096 * a) as u64) as usize
                / a)
                * a;
            self.r.fill(n)?;
            let n = n.min(self.r.bytes().len()) / a * a;
            if n == 0 {
                self.truncated();
                return Ok(None);
            }
            let samples = (n / a) as i64;
            let b = packet(
                &mut self.a,
                &self.r.bytes()[..n],
                self.r.pos,
                self.next,
                samples,
            )?;
            (n, samples, b)
        };
        self.next = self.next.saturating_add(samples);
        self.r.advance(n);
        Ok(Some(b))
    }
    pub fn seek(&mut self, us: i64) -> Result<SeekOutcome, Error> {
        if !self.r.source.seekable() {
            return Ok(SeekOutcome::NeedsReopen { time_us: us });
        }
        let rate = self.t.time_base.den;
        let goal = scale(us, rate, 1000000);
        if self.packing.is_none() {
            // WAV-D03: truncation can shorten the data without changing the header duration.
            let readable = self.end.saturating_sub(self.start) / self.align as u64;
            self.next = (goal.min(self.t.duration.unwrap_or(0)) as u64).min(readable) as i64;
            self.r
                .seek_to(self.start + self.next as u64 * self.align as u64)
        } else {
            self.r.jump(self.start);
            self.next = 0;
            while self.next < goal {
                check(
                    "scan",
                    self.r.pos - self.start,
                    self.r.limits.max_raw_index_scan_bytes,
                )?;
                let Some(b) = self.read_packet()? else { break };
                if self.next > goal {
                    self.next = b.pts.unwrap_or(0);
                    self.r.jump(b.pos);
                    break;
                }
            }
            self.r.seek_to(self.r.pos)
        }
        Ok(SeekOutcome::Done {
            landed_us: scale(self.next, 1000000, rate),
        })
    }
    pub fn resume(&mut self, source: S, timeline: Timeline) -> Result<(), Error>
    where
        A: Clone,
    {
        let mut n = Self::open(source, self.a.clone(), self.r.limits)?;
        if n.t.codec != self.t.codec {
            return Err(Error::NotContinuation);
        }
        n.next = match timeline {
            Timeline::Continues => self.next,
            Timeline::StartsAt(t) => scale(t, n.t.time_base.den, 1000000),
        };
        *self = n;
        Ok(())
    }
}

// SPDX-License-Identifier: MPL-2.0
//! Raw elementary audio streams (RAW-D01–RAW-D09).
mod frames;
mod index;
mod uhd;
use crate::bits::BitReader;
pub use crate::{SeekOutcome, Timeline};
use huitzil_core::{
    Allocator, AudioParams, AudioProfile, ByteSource, CodecConfig, CodecId, Diagnostic, IoError,
    Limits, Packet, Rational, Track, TrackKind, TransportHint,
};

const EXSS: [u8; 4] = [0x64, 0x58, 0x20, 0x25];
struct More(usize);
#[derive(Clone)]
struct Frame {
    codec: CodecId,
    rate: u32,
    channels: u16,
    samples: u64,
    len: usize,
    key: bool,
    hd: bool,
    extension: bool,
    substreams: u8,
    uhd: Option<uhd::State>,
}
impl Frame {
    fn same_ratio(&self, f: &Self) -> bool {
        self.len as u64 * f.samples == f.len as u64 * self.samples
    }
    fn matches(&self, f: &Self) -> bool {
        self.codec == f.codec
            && self.rate == f.rate
            && self.extension == f.extension
            && self.uhd.is_some() == f.uhd.is_some()
    }
}
pub use crate::audio_io::Error;
use crate::audio_io::{Reader, check};
impl<S: ByteSource> Reader<S> {
    fn frame(&mut self, at: usize, prev: Option<&Frame>) -> Result<Option<Frame>, Error> {
        loop {
            self.fill(at + 11)?;
            let d = &self.bytes()[at..];
            match frames::parse(d, prev, self.eof) {
                Some(Ok(f)) => {
                    if prev.is_some_and(|p| !p.matches(&f)) {
                        return Ok(None);
                    }
                    check("packet", f.len as u64, self.limits.max_packet_size)?;
                    self.fill(at + f.len)?;
                    return Ok((self.bytes().len() >= at + f.len).then_some(f));
                }
                Some(Err(_)) if !self.eof => {
                    check(
                        "frame buffer",
                        d.len() as u64,
                        self.limits.max_packet_size.saturating_add(11),
                    )?;
                    self.fill(at + d.len() + 1)?;
                }
                _ => return Ok(None),
            }
        }
    }
    fn find(&mut self, expected: Option<&Frame>, seeking: bool) -> Result<Option<Frame>, Error> {
        let start = self.pos;
        loop {
            let scan = seeking || self.pos != start;
            self.fill(11)?;
            if self.bytes().starts_with(b"TAG") {
                self.fill(129)?;
            }
            let d = self.bytes();
            if d.is_empty()
                || (d.starts_with(b"TAG") && self.eof && d.len() == 128)
                || d.starts_with(b"APETAGEX")
            {
                return Ok(None);
            }
            if (!scan || d.len() < 11 || frames::candidate(d))
                && let Some(f) = self.frame(0, if scan { None } else { expected })?
                && expected.is_none_or(|p| p.matches(&f))
                && (!scan || (f.key && self.frame(f.len, Some(&f))?.is_some()))
            {
                return Ok(Some(f));
            }
            if !scan && self.diagnostics.len() < 1024 {
                self.diagnostics.push(Diagnostic {
                    rule: "RAW-D03",
                    offset: start,
                    track: Some(1),
                })
            }
            check(
                "resync scan",
                (self.pos - start).saturating_add(1),
                self.limits.max_resync_scan,
            )?;
            // RAW-D03: leave ten bytes for the next fill and visit tags even
            // at the scan limit. The first byte already failed validation.
            let remaining = self.limits.max_resync_scan - (self.pos - start);
            let extra = self.bytes()[1..]
                .windows(11)
                .take(usize::try_from(remaining.saturating_sub(1)).unwrap_or(usize::MAX))
                .take_while(|w| !matches!(w[0], b'T' | b'A') && !frames::candidate(w))
                .count();
            self.advance(1 + extra);
        }
    }
}
pub struct RawAudioDemuxer<S, A> {
    reader: Reader<S>,
    alloc: A,
    track: Track,
    first: Frame,
    prev: Frame,
    origin: u64,
    pts: i64,
    index: index::Index,
    from_start: bool,
    probe_bytes: u64,
    probe_samples: u64,
}
fn scale(x: u64, num: u64, den: u64) -> i64 {
    (u128::from(x) * u128::from(num) / u128::from(den)).min(i64::MAX as u128) as i64
}
impl<S: ByteSource, A: Allocator> RawAudioDemuxer<S, A> {
    pub fn open(source: S, alloc: A, limits: Limits) -> Result<Self, Error> {
        check("tracks", 1, limits.max_tracks as u64)?;
        let mut reader = Reader::new(source, limits);
        reader.skip_id3()?;
        let first = reader.find(None, false)?.ok_or(Error::NoSync)?;
        let origin = reader.pos;
        let d = &reader.bytes()[..first.len];
        let codec = first.codec;
        let extradata = if codec == CodecId::Aac {
            let object = (d[2] >> 6) + 1;
            let index = d[2] >> 2 & 15;
            let channels = (d[2] & 1) << 2 | d[3] >> 6;
            vec![object << 3 | index >> 1, index << 7 | channels << 3]
        } else {
            vec![]
        };
        let mut profile = crate::audio_profile(codec, d);
        let mut index = index::Index::new(origin, &first);
        index.add(&first);
        let mut bytes = first.len;
        let mut samples = first.samples;
        let mut prev = first.clone();
        for i in 1..256 {
            if bytes >= 256 * 1024 {
                break;
            }
            let Some(f) = reader.frame(bytes, Some(&prev))? else {
                break;
            };
            if i < 8 && codec == CodecId::Eac3 && profile != Some(AudioProfile::Eac3Atmos) {
                profile =
                    crate::audio_profile(codec, &reader.bytes()[bytes..bytes + f.len]).or(profile)
            }
            index.add(&f);
            bytes += f.len;
            samples += f.samples;
            prev = f;
        }
        let duration = reader
            .source
            .size()
            .map(|n| scale(n.saturating_sub(origin), samples, bytes as u64));
        let track = Track {
            block_addition_mappings: Vec::new(),
            id: 1,
            kind: TrackKind::Audio,
            time_base: Rational::new(1, first.rate),
            codec: CodecConfig {
                codec,
                extradata,
                video: None,
                nal_format: None,
                audio: Some(AudioParams {
                    profile,
                    sample_rate: first.rate,
                    channels: first.channels,
                    bits_per_sample: None,
                }),
            },
            duration,
            language: None,
            name: None,
            default: true,
            forced: false,
            hearing_impaired: false,
            visual_impaired: false,
            original: false,
            commentary: false,
            codec_delay_ns: None,
            seek_preroll_ns: None,
        };
        Ok(Self {
            reader,
            alloc,
            track,
            prev: first.clone(),
            first,
            origin,
            pts: 0,
            index,
            from_start: true,
            probe_bytes: bytes as u64,
            probe_samples: samples,
        })
    }
    pub fn tracks(&self) -> &[Track] {
        std::slice::from_ref(&self.track)
    }
    pub fn take_diagnostics(&mut self) -> Vec<Diagnostic> {
        std::mem::take(&mut self.reader.diagnostics)
    }
    pub fn read_packet(&mut self) -> Result<Option<Packet>, Error> {
        let Some(f) = self.reader.find(Some(&self.prev), false)? else {
            if self.from_start && self.pts > 0 {
                self.index.done = self.index.ticks == self.pts as u64;
                self.track.duration = Some(self.pts);
                self.probe_samples = self.pts as u64;
                self.probe_bytes = self.reader.pos - self.origin;
            }
            return Ok(None);
        };
        let data = self
            .alloc
            .alloc_copy(&self.reader.bytes()[..f.len])
            .map_err(Error::Alloc)?;
        let pts = Some(self.pts);
        let duration = f.samples as i64;
        let pos = self.reader.pos;
        if self.reader.source.seekable()
            && pos == self.index.pos
            && self.pts as u64 == self.index.ticks
        {
            self.index.add(&f);
        }
        self.reader.advance(f.len);
        self.pts = self.pts.saturating_add(duration);
        let keyframe = f.key;
        self.prev = f;
        Ok(Some(Packet {
            side_data: Vec::new(),
            track_id: 1,
            pts,
            dts: pts,
            duration,
            pos,
            keyframe,
            data,
            trim_start_samples: 0,
            trim_end_samples: 0,
        }))
    }
    pub fn seek(&mut self, us: i64) -> Result<SeekOutcome, Error> {
        if !self.reader.source.seekable() {
            return Ok(SeekOutcome::NeedsReopen { time_us: us });
        }
        let rate = u64::from(self.first.rate);
        let requested = scale(us.max(0) as u64, rate, 1000000) as u64;
        if self.index.variable {
            self.scan(requested)?;
        }
        if let Some(key) = self.index.lookup(requested) {
            return Ok(self.land(key, rate));
        }
        // Count from the known origin when it fits the refinement budget.
        let nearby = requested <= 1024 * self.first.samples
            && scale(requested, self.probe_bytes, self.probe_samples) <= 4 * 1024 * 1024;
        let target = if nearby {
            requested
        } else {
            requested.min(self.track.duration.unwrap_or(i64::MAX) as u64)
        };
        let mut best = (self.origin, 0);
        // Back off before scanning so the next major sync can still precede the target.
        for back in [64, 256, 1024] {
            let ticks = if nearby {
                0
            } else {
                target.saturating_sub(back * self.first.samples)
            };
            let offset = scale(ticks, self.probe_bytes, self.probe_samples) as u64;
            self.reader.jump(self.origin.saturating_add(offset));
            let Some(mut frame) = self.reader.find(Some(&self.first), offset != 0)? else {
                continue;
            };
            let mut pts = scale(
                self.reader.pos - self.origin,
                self.probe_samples,
                self.probe_bytes,
            ) as u64;
            if self.index.variable {
                pts = pts
                    .div_ceil(self.first.samples)
                    .saturating_mul(self.first.samples);
            }
            if pts > target {
                continue;
            }
            for _ in 0..2048 {
                // A later sync can disprove a constant opening rate. Never
                // commit the provisional byte-derived time to the index.
                if !self.index.variable && (frame.hd || !frame.same_ratio(&self.first)) {
                    self.index.variable = true;
                    self.scan(requested)?;
                    if let Some(key) = self.index.lookup(requested) {
                        return Ok(self.land(key, rate));
                    }
                }
                if frame.key {
                    best = (self.reader.pos, pts)
                }
                pts = pts.saturating_add(frame.samples);
                if pts > target {
                    break;
                }
                self.reader.advance(frame.len);
                let Some(next) = self.reader.frame(0, Some(&frame))? else {
                    break;
                };
                frame = next;
            }
            break;
        }
        Ok(self.land(best, rate))
    }
    fn land(&mut self, best: (u64, u64), rate: u64) -> SeekOutcome {
        self.from_start = best.0 == self.origin;
        self.reader.jump(best.0);
        self.prev = self.first.clone();
        self.pts = best.1 as i64;
        self.reader.source.hint(TransportHint::SeekTarget {
            offset: best.0,
            len: self.first.len as u64,
        });
        SeekOutcome::Done {
            landed_us: scale(best.1, 1000000, rate),
        }
    }
    pub fn resume(&mut self, source: S, timeline: Timeline) -> Result<(), Error>
    where
        A: Clone,
    {
        let mut next = Self::open(source, self.alloc.clone(), self.reader.limits)?;
        if !self.first.matches(&next.first) {
            return Err(Error::NotContinuation);
        }
        next.from_start = false;
        next.pts = match timeline {
            Timeline::Continues => self.pts,
            Timeline::StartsAt(t) => scale(t.max(0) as u64, u64::from(self.first.rate), 1000000),
        };
        *self = next;
        Ok(())
    }
}

/// Recognise a prefix, checking the next frame when the sniff window contains it.
pub fn sniff(prefix: &[u8]) -> bool {
    if prefix.starts_with(b"ID3") {
        return true;
    }
    for i in 0..prefix.len().saturating_sub(7) {
        let d = &prefix[i..];
        if !frames::candidate(d) {
            continue;
        }
        let strong = d.starts_with(&EXSS)
            || d.starts_with(&[127, 254, 128, 1])
            || d.starts_with(&[0x40, 0x41, 0x1b, 0xf2])
            || matches!(&d[4..8], [248, 114, 111, 186 | 187]);
        match frames::parse(d, None, true) {
            Some(Ok(f)) => {
                if let Some(next) = d.get(f.len..)
                    && next.len() >= 7
                {
                    match frames::parse(next, Some(&f), true) {
                        Some(Ok(g)) if f.matches(&g) => return true,
                        Some(Err(_))
                            if strong
                                || (matches!(f.codec, CodecId::Ac3 | CodecId::Eac3)
                                    && next.starts_with(&[11, 119])
                                    && next[5] >> 3 <= 16) =>
                        {
                            return true;
                        }
                        _ => {}
                    }
                } else if strong {
                    return true;
                }
            }
            Some(Err(_)) if strong && d.len() >= 11 => return true,
            _ => {}
        }
    }
    false
}

#[cfg(test)]
mod tests;

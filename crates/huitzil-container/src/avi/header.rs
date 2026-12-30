// SPDX-License-Identifier: MPL-2.0
use super::*;
use crate::wave_format;

// AVI-D02. The handler can name a decoder rather than the bitstream.
fn video_codec(tag: Id) -> CodecId {
    use CodecId::*;
    match &tag.map(|c| c.to_ascii_uppercase()) {
        b"H264" | b"X264" | b"AVC1" | b"DAVC" => H264,
        b"HEVC" | b"HEV1" | b"HVC1" | b"H265" => Hevc,
        b"XVID" | b"DIVX" | b"DX50" | b"FMP4" | b"MP4V" | b"M4S2" | b"MP4S" | b"3IV2" => {
            Mpeg4Visual
        }
        b"DIV3" | b"MP43" => MsMpeg4V3,
        b"MJPG" => Mjpeg,
        b"MPG1" => Mpeg1Video,
        b"MPG2" => Mpeg2Video,
        b"WMV3" => Wmv3,
        b"VP80" => Vp8,
        _ => Unknown(tag),
    }
}

fn audio(d: &[u8]) -> Result<(Track, u32), Error> {
    let f = wave_format::parse(d)?;
    let codec = match f.tag {
        1 | 3 => CodecId::Pcm {
            bits: f.bits,
            float: f.tag == 3,
            big_endian: false,
        },
        0x55 => CodecId::Mp3,
        0x50 => CodecId::Mp2,
        0x2000 => CodecId::Ac3,
        0x2001 => CodecId::Dts,
        0xff | 0x1610 | 0x706d => CodecId::Aac,
        _ => CodecId::Unknown(u32::from(f.tag).to_le_bytes()),
    };
    let extra = if d.len() >= 18 {
        let end = d.len().min(18 + usize::from(word(&d[16..])));
        let start = match word(d) {
            65534 => 40,
            0x1610 => 30,
            _ => 18,
        };
        d.get(start..end).unwrap_or_default().to_vec()
    } else {
        vec![]
    };
    let t = track(
        codec,
        f.rate,
        f.channels,
        (f.bits != 0).then_some(f.bits),
        extra,
    )?;
    let mut bytes_per_second = long(&d[8..]);
    if bytes_per_second == 0 {
        // Block alignment is a 16-bit WAVEFORMAT field.
        bytes_per_second = (f.align as u32).saturating_mul(f.rate);
    }
    Ok((t, bytes_per_second))
}

fn video(d: &[u8], rate: u32, scale: u32) -> Result<Track, Error> {
    if d.len() < 40 || long(d) < 40 {
        return Err(Error::NoSync);
    }
    let codec = video_codec(id(&d[16..]));
    let mut t = track(codec, rate, 1, None, d[40..].to_vec())?;
    t.kind = TrackKind::Video;
    t.codec.audio = None;
    if matches!(codec, CodecId::H264 | CodecId::Hevc) {
        t.codec.nal_format = Some(NalFormat::AnnexB)
    }
    t.codec.video = Some(VideoParams {
        width: long(&d[4..]).try_into().map_err(|_| Error::NoSync)?,
        height: (long(&d[8..]) as i32)
            .unsigned_abs()
            .try_into()
            .map_err(|_| Error::NoSync)?,
        frame_rate: crate::reduced_rate(rate, scale.into()),
        color: None,
        mastering_display: None,
        content_light: None,
        dolby_vision_config: None,
        field_order: None,
        sample_aspect_ratio: None,
        rotation_degrees: None,
        fourcc: d.get(16..20).and_then(|s| s.try_into().ok()),
    });
    Ok(t)
}

// AVI-D01. Only descend through the fixed hdrl / strl / odml hierarchy.
fn chunks(mut d: &[u8]) -> impl Iterator<Item = (Id, &[u8])> {
    std::iter::from_fn(move || {
        let h = d.get(..8)?;
        let n = long(&h[4..]) as usize;
        let body = d[8..].get(..n)?;
        d = d[8 + n..].get(n & 1..).unwrap_or_default();
        Some((id(h), body))
    })
}
impl<S: ByteSource, A: Allocator> AviDemuxer<S, A> {
    pub(super) fn header(&mut self, d: &[u8]) -> Result<(), Error> {
        let mut frames = 0;
        for (tag, b) in chunks(d) {
            match &tag {
                b"avih" if b.len() >= 40 => {
                    frames = long(&b[16..]);
                    check(
                        "streams",
                        long(&b[24..]).into(),
                        self.r.limits.max_tracks as u64,
                    )?
                }
                b"LIST" if b.starts_with(b"odml") => {
                    for (tag, v) in chunks(&b[4..]) {
                        if &tag == b"dmlh" && v.len() >= 4 {
                            frames = long(v)
                        }
                    }
                }
                b"LIST" if b.starts_with(b"strl") => {
                    check(
                        "streams",
                        self.tracks.len() as u64 + 1,
                        self.r.limits.max_tracks as u64,
                    )?;
                    let (mut h, mut f, mut name) = (&[][..], &[][..], None);
                    for (tag, v) in chunks(&b[4..]) {
                        match &tag {
                            b"strh" => h = v,
                            b"strf" => f = v,
                            b"strn" => {
                                name = Some(
                                    String::from_utf8_lossy(v).trim_end_matches('\0').to_owned(),
                                )
                            }
                            b"indx" => self.super_indexes.push(v.to_vec()),
                            _ => (),
                        }
                    }
                    if h.len() < 48 {
                        return Err(Error::NoSync);
                    }
                    let unit = long(&h[20..]);
                    let rate = long(&h[24..]);
                    let base = crate::reduced_rate(unit, rate.into()).ok_or(Error::NoSync)?;
                    let (mut t, bytes_per_second) = match &h[..4] {
                        b"vids" => (video(f, rate, unit)?, 0),
                        b"auds" => audio(f)?,
                        _ => {
                            let mut t = track(CodecId::Unknown(id(h)), rate, 1, None, f.to_vec())?;
                            t.codec.audio = None;
                            t.kind = TrackKind::Other;
                            (t, 0)
                        }
                    };
                    t.id = self.tracks.len() as u32;
                    t.name = name;
                    let mut clock = Clock {
                        start: long(&h[28..]).into(),
                        bytes: 0,
                        rate: 0,
                        next: 0,
                    };
                    let mut duration = i64::from(long(&h[32..]));
                    if let Some(a) = t.codec.audio
                        && long(&h[44..]) != 0
                    {
                        clock.rate = a.sample_rate;
                        clock.bytes = bytes_per_second;
                        if clock.bytes == 0 {
                            return Err(Error::NoSync);
                        }
                        let samples = |n: i64| rescale(n, base, a.sample_rate);
                        duration = samples(duration);
                        clock.start = samples(clock.start);
                    } else {
                        t.time_base = base
                    }
                    t.duration = (duration > 0).then_some(duration);
                    self.tracks.push(t);
                    self.clocks.push(clock);
                }
                _ => (),
            }
        }
        if let Some(t) = self.tracks.iter_mut().find(|t| t.kind == TrackKind::Video)
            && frames > 0
            && t.duration.is_none()
        {
            t.duration = Some(frames.into())
        }
        if self.tracks.is_empty() {
            return Err(Error::NoSync);
        }
        Ok(())
    }
}

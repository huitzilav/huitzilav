// SPDX-License-Identifier: MPL-2.0
use super::*;
use crate::audio_frames::*;

pub(super) fn parse(d: &[u8], prev: Option<&Frame>, eof: bool) -> Option<Result<Frame, More>> {
    #[cfg(test)]
    tests::CALLS.set(tests::CALLS.get() + 1);
    parse_mode::<false>(d, prev, eof)
}
pub(super) fn parse_mode<const HEADER: bool>(
    d: &[u8],
    prev: Option<&Frame>,
    eof: bool,
) -> Option<Result<Frame, More>> {
    if d.len() < 7 {
        return Some(Err(More(0)));
    }
    let major = matches!(d.get(4..8), Some([0xf8, 0x72, 0x6f, 0xba | 0xbb]));
    let truehd = prev.is_some_and(|p| p.codec == CodecId::TrueHd);
    let extension = d.starts_with(&EXSS);
    let mut codec = CodecId::Dts;
    let parsed = if truehd || (prev.is_none() && major) {
        codec = CodecId::TrueHd;
        parse_truehd_frame_mode::<HEADER>(
            d,
            prev.map_or(0, |p| p.rate),
            prev.map_or(0, |p| p.samples),
        )?
    } else if d.starts_with(&[11, 119]) {
        parse_ac3_eac3_frame_mode::<HEADER>(d)?
    } else if d[0] == 255 {
        codec = CodecId::Aac;
        parse_adts_frame_mode::<HEADER>(d).or_else(|| parse_mpeg_audio_frame_mode::<HEADER>(d))?
    } else if extension {
        if d.len() < 11 {
            return Some(Err(More(0)));
        }
        let mut r = BitReader::new(&d[5..]);
        r.skip(2)?;
        let width = if r.flag()? { 20 } else { 16 };
        let header = r.read_bits(width - 8)? + 1;
        let size = r.read_bits(width)? + 1;
        if header < 10 || header > size {
            return None;
        }
        if !HEADER && d.len() < header as usize {
            return Some(Err(More(0)));
        }
        let (sample_rate, samples) = if r.flag()? {
            let rate = *[32000, 44100, 48000].get(r.read_bits(2)? as usize)?;
            (rate, 512 * u64::from(r.read_bits(3)? + 1))
        } else {
            let p = prev?;
            (p.rate, p.samples)
        };
        FrameMatch::Complete(FrameInfo {
            sample_rate,
            samples,
            total_len: size as usize,
            channels: 0,
            keyframe: true,
            payload_offset: 0,
            extradata: None,
            refined_codec: None,
        })
    } else if matches!(&d[..4], [0x40, 0x41, 0x1b, 0xf2] | [0x71, 0xc4, 0x42, 0xe8]) {
        return uhd::parse(d, prev);
    } else {
        parse_dts_frame_mode::<HEADER>(d)?
    };
    let FrameMatch::Complete(mut f) = parsed else {
        return Some(Err(More(0)));
    };
    codec = f.refined_codec.unwrap_or(codec);
    if f.total_len < 6 {
        return None;
    }
    let mut substreams = 0;
    if codec == CodecId::TrueHd {
        if major {
            if f.total_len < 12 {
                return None;
            }
            let required = if d[7] == 0xbb { 12 } else { 21 };
            if d.len() < required {
                return Some(Err(More(required)));
            }
            let code = d[if d[7] == 0xbb { 9 } else { 8 }] >> 4;
            if !matches!(code,0..=2|8..=10) {
                return None;
            }
            f.sample_rate = if code < 8 { 48000 } else { 44100 } << (code & 3);
            f.samples = 40 << (code & 3);
            if d[7] == 0xba {
                if f.total_len < 32 || d.get(12..14)? != [0xb7, 0x52] {
                    return None;
                }
                substreams = *d.get(20)? >> 4;
                let mask = u16::from_be_bytes([d[10], d[11]]) & 0x1fff;
                f.channels = (mask.count_ones() + (mask & 0x679).count_ones()) as u16;
            }
        } else {
            substreams = prev?.substreams;
            // Dolby §4.1.1: a minor unit has no sync word. Validate its
            // length/timing and complete substream directory by nibble parity.
            if substreams != 0 {
                let mut end = 4;
                let unit = &d[..d.len().min(f.total_len)];
                for _ in 0..substreams {
                    if end >= unit.len() && end < f.total_len {
                        return Some(Err(More(end + 2)));
                    }
                    end += if unit.get(end)? & 128 == 0 { 2 } else { 4 };
                }
                if end > unit.len() && end <= f.total_len {
                    return Some(Err(More(end)));
                }
                let parity = unit.get(..end)?.iter().fold(0, |p, b| p ^ b);
                if parity >> 4 ^ (parity & 15) != 15 {
                    return None;
                }
            }
        }
        f.keyframe = major;
    }
    let mut hd = extension;
    if codec == CodecId::Dts && !HEADER {
        let core = if extension {
            0
        } else {
            ((usize::from(d[5] & 3) << 12) | (usize::from(d[6]) << 4) | usize::from(d[7] >> 4)) + 1
        };
        let mut end = core;
        for index in 0..4 {
            let Some(rest) = d.get(end..) else {
                return Some(Err(More(0)));
            };
            if rest.len() < 11 && !eof {
                return Some(Err(More(0)));
            }
            if !rest.starts_with(&EXSS) || rest.get(5)? >> 6 != index {
                break;
            }
            hd = true;
            let size = extension_len(rest)?;
            if let Some((_, _, channels)) = crate::audio_profile::extension(rest) {
                f.channels = f.channels.max(channels)
            }
            end += size;
        }
        if end == 0 {
            return None;
        }
        f.total_len = end;
    }
    Some(Ok(Frame {
        codec,
        rate: f.sample_rate,
        channels: f.channels,
        len: f.total_len,
        samples: f.samples,
        key: f.keyframe,
        hd,
        extension,
        substreams,
        uhd: None,
    }))
}

// Size fields are sufficient for attached substreams, regardless of
// whether the extension also carries static presentation metadata.
pub(super) fn extension_len(rest: &[u8]) -> Option<usize> {
    let mut r = BitReader::new(rest.get(5..)?);
    r.skip(2)?;
    let w = if r.flag()? { 20 } else { 16 };
    let header = r.read_bits(w - 8)? + 1;
    let size = r.read_bits(w)? + 1;
    if header < 10 || size < header {
        return None;
    }
    Some(size as usize)
}

// RAW-D03: callers have at least eight bytes. Major sync follows the AU header.
pub(super) fn candidate(d: &[u8]) -> bool {
    matches!(
        d[..4],
        [0xff, 0xe0..=0xff, 0..=0xfe, _]
            | [11, 119, _, _]
            | [127, 254, 128, 1]
            | [0x40, 0x41, 0x1b, 0xf2]
            | [0x71, 0xc4, 0x42, 0xe8]
    ) || d.starts_with(&EXSS)
        || matches!(d[4..8], [248, 114, 111, 186 | 187])
}

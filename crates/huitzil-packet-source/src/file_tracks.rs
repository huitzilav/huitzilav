// SPDX-License-Identifier: MPL-2.0
use crate::{tracks::Media, types::*};
use huitzil_container::aac::output_rate;
use huitzil_core::{
    AudioProfile, CodecId as C, FieldOrder, NalFormat, TrackKind as K, VideoParams,
};

fn setup(codec: C, data: &[u8], mp4: bool) -> Result<Vec<u8>, i32> {
    Ok(match codec {
        C::Flac if mp4 => data.get(8..42).ok_or(UNSUPPORTED)?.to_vec(),
        C::Opus if mp4 => {
            if data.len() < 11 {
                return Err(UNSUPPORTED);
            }
            let mut head = b"OpusHead".to_vec();
            head.extend_from_slice(data);
            head[8] = 1;
            head[10..12].reverse();
            head[12..16].reverse();
            head[16..18].reverse();
            head
        }
        C::Dts | C::TrueHd | C::Mp2 | C::Mp3 | C::Pcm { .. } | C::HdmvPgs | C::SubRip => Vec::new(),
        _ => data.to_vec(),
    })
}

/// PKS-D19. Bits per sample of lossless sound, otherwise zero. `setup` is what the host gets.
fn depth(codec: C, profile: Option<AudioProfile>, setup: &[u8]) -> u32 {
    match codec {
        // RFC 9639 §8.2: five bits across two bytes, minus one.
        C::Flac if setup.len() >= 14 => {
            1 + (u32::from(setup[12] & 1) << 4 | u32::from(setup[13] >> 4))
        }
        // The box starts with its size, name and version. The depth is the sixth byte after them.
        C::Alac => setup.get(17).copied().unwrap_or(0).into(),
        C::Pcm { bits, .. } => bits.into(),
        // The packets don't say how many bits are in use. 24 is the most there can be.
        C::TrueHd => 24,
        C::Dts if matches!(profile, Some(AudioProfile::DtsHdMa | AudioProfile::DtsX)) => 24,
        _ => 0,
    }
}

/// PKS-D20. Sound the host can't use keeps its place but isn't read. Only a film without any other sound is refused.
pub fn describe_all(
    tracks: &[huitzil_core::Track],
    starts: &[Option<i64>],
    selected: Option<u32>,
    mp4: bool,
) -> Result<Vec<Media>, i32> {
    let mut unknown = false;
    let found = tracks
        .iter()
        .zip(starts)
        .enumerate()
        .map(|(i, (t, &start))| {
            let index = i as u32;
            describe(t, index, start, selected, mp4).or_else(|e| {
                if t.kind != K::Audio {
                    return Err(e);
                }
                unknown = true;
                let mut other = t.clone();
                other.kind = K::Other;
                other.codec.codec = C::Unknown([0; 4]);
                other.codec.extradata.clear();
                describe(&other, index, start, selected, mp4)
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    if unknown && found.iter().all(|m| m.fields.kind != 2) {
        return Err(UNSUPPORTED);
    }
    Ok(found)
}

pub fn describe(
    t: &huitzil_core::Track,
    index: u32,
    start: Option<i64>,
    selected: Option<u32>,
    mp4: bool,
) -> Result<Media, i32> {
    let c = &t.codec;
    let extra = setup(c.codec, &c.extradata, mp4)?;
    let mut o = Track {
        tb_num: t.time_base.num,
        tb_den: t.time_base.den,
        start: start.unwrap_or(i64::MIN),
        extradata_size: extra.len() as _,
        ..Track::new()
    };
    if o.tb_num == 0 || o.tb_den == 0 {
        return Err(UNSUPPORTED);
    }
    let mut dv = Vec::new();
    match t.kind {
        K::Video => {
            o.kind = 1;
            o.codec = match c.codec {
                C::H264 => 1,
                C::Hevc => 2,
                _ => return Err(UNSUPPORTED),
            };
            o.packaging = match c.nal_format {
                Some(NalFormat::AnnexB) => 8,
                Some(NalFormat::LengthPrefixed(n)) => n.into(),
                None => 0,
            };
            let v = c.video.as_ref().ok_or(UNSUPPORTED)?;
            if extra.is_empty() || v.width == 0 || v.height == 0 {
                return Err(UNSUPPORTED);
            }
            video(&mut o, v);
            dv = v.dolby_vision_config.clone().unwrap_or_default();
            o.dolby_vision_size = dv.len() as _;
        }
        K::Audio => {
            o.kind = 2;
            let a = c.audio.ok_or(UNSUPPORTED)?;
            if a.sample_rate == 0 || a.channels == 0 {
                return Err(UNSUPPORTED);
            }
            o.valid = 1024 | 2048;
            o.channels = a.channels.into();
            o.sample_rate = a.sample_rate;
            o.bits_per_sample = depth(c.codec, a.profile, &extra);
            o.codec = match c.codec {
                C::Aac => {
                    // The container may hold the core rate, and MP4 has no room for 96 kHz.
                    o.sample_rate = output_rate(&extra).ok_or(UNSUPPORTED)?;
                    16
                }
                C::Ac3 => 17,
                C::Eac3 => 18,
                C::Dts => 19,
                C::TrueHd => 20,
                C::Flac => 21,
                C::Opus => 22,
                C::Vorbis => 23,
                C::Mp3 => 24,
                C::Mp2 => 25,
                C::Alac => 26,
                C::Pcm {
                    bits,
                    float,
                    big_endian,
                } => {
                    o.pcm = if bits == 8 && !float {
                        5
                    } else {
                        1 + 2 * u32::from(float) + u32::from(big_endian)
                    };
                    27
                }
                _ => return Err(UNSUPPORTED),
            };
            if o.bits_per_sample > 0 {
                o.valid |= 4096;
            }
        }
        K::Subtitle | K::Other => {
            o.kind = if t.kind == K::Subtitle { 3 } else { 4 };
            o.codec = match c.codec {
                C::DvdSubtitle => 48,
                C::DvbSubtitle => 49,
                C::HdmvPgs => 50,
                C::SubRip => 51,
                C::Ass => 52,
                C::WebVtt => 53,
                _ => 0,
            };
            o.flags = u32::from(o.kind != 3 || o.codec == 0 || selected != Some(index));
            if let Some(v) = &c.video {
                video(&mut o, v);
            }
        }
    }
    Ok(Media {
        #[cfg(feature = "hls")]
        index,
        fields: o,
        extra,
        dv,
    })
}

pub fn video(o: &mut Track, v: &VideoParams) {
    o.width = v.width.into();
    o.height = v.height.into();
    if v.width != 0 {
        o.valid |= 1
    }
    if v.height != 0 {
        o.valid |= 2
    }
    if let Some(r) = v.frame_rate {
        o.valid |= 4;
        o.fps_num = r.num;
        o.fps_den = r.den
    }
    if let Some(r) = v.sample_aspect_ratio {
        o.valid |= 8;
        o.sar_num = r.num;
        o.sar_den = r.den
    }
    if let Some(f) = v.field_order {
        o.valid |= 16;
        o.field_order = match f {
            FieldOrder::Progressive => 1,
            FieldOrder::TopFirst => 2,
            FieldOrder::BottomFirst => 3,
            FieldOrder::Interlaced => 4,
        }
    }
    if let Some(r) = v.rotation_degrees {
        o.valid |= 32;
        o.rotation = r.into()
    }
    // MP4-D42, MKV-D46. Only these scalar fields can gain values.
    if let Some(x) = v.color {
        o.valid |= 64;
        o.primaries = x.primaries.into();
        o.transfer = x.transfer.into();
        o.matrix = x.matrix.into();
        if let Some(b) = x.full_range {
            o.valid |= 128;
            o.full_range = b.into()
        }
    }
    if let Some(m) = v.mastering_display {
        o.valid |= 256;
        // CAPI-D21. The C array starts with red.
        let [green, blue, red] = m.primaries_xy;
        for (pair, (x, y)) in o.mastering_xy.as_chunks_mut::<2>().0.iter_mut().zip([
            red,
            green,
            blue,
            m.white_point_xy,
        ]) {
            pair.copy_from_slice(&[x, y])
        }
        o.max_luminance = m.max_luminance;
        o.min_luminance = m.min_luminance
    }
    if let Some(l) = v.content_light {
        o.valid |= 512;
        o.max_cll = l.max_cll.into();
        o.max_fall = l.max_fall.into()
    }
}

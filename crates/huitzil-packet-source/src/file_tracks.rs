// SPDX-License-Identifier: MPL-2.0
use crate::{file::FileFormat, tracks::Media, types::*};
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
        C::Dts
        | C::TrueHd
        | C::Mp2
        | C::Mp3
        | C::Pcm { .. }
        | C::PcmBluray
        | C::HdmvPgs
        | C::SubRip => Vec::new(),
        _ => data.to_vec(),
    })
}

/// AV1-ISOBMFF §2.3.3: 4-byte `av1C` header (marker=1, version=1) followed by `configOBUs`.
/// Returns true iff `configOBUs` contains a complete, non-empty `OBU_SEQUENCE_HEADER` (type 1).
pub(crate) fn av1c_has_sequence_header(d: &[u8]) -> bool {
    if d.len() <= 4 || d[0] != 0x81 {
        return false;
    }
    let mut i = 4;
    while i < d.len() {
        let hdr = d[i];
        // obu_forbidden_bit must be 0.
        if hdr & 0x80 != 0 {
            return false;
        }
        let obu_type = (hdr >> 3) & 0x0f;
        let has_ext = hdr & 0x04 != 0;
        let has_size = hdr & 0x02 != 0;
        i += 1;
        if has_ext {
            if i >= d.len() {
                return false;
            }
            i += 1;
        }
        if has_size {
            let mut size = 0u64;
            let mut shift = 0u32;
            let mut ok = false;
            for _ in 0..8 {
                let Some(&b) = d.get(i) else {
                    return false;
                };
                i += 1;
                size |= u64::from(b & 0x7f) << shift;
                if b & 0x80 == 0 {
                    ok = true;
                    break;
                }
                shift += 7;
            }
            if !ok || size > u64::from(u32::MAX) {
                return false;
            }
            let Ok(size) = usize::try_from(size) else {
                return false;
            };
            let Some(end) = i.checked_add(size).filter(|&end| end <= d.len()) else {
                return false;
            };
            if obu_type == 1 && size > 0 {
                return true;
            }
            i = end;
        } else {
            return obu_type == 1 && i < d.len();
        }
    }
    false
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
    format: FileFormat,
) -> Result<Vec<Media>, i32> {
    let mut unknown = false;
    let found = tracks
        .iter()
        .zip(starts)
        .enumerate()
        .map(|(i, (t, &start))| {
            let index = i as u32;
            describe(t, index, start, selected, format).or_else(|e| {
                if t.kind != K::Audio {
                    return Err(e);
                }
                unknown = true;
                let mut other = t.clone();
                other.kind = K::Other;
                other.codec.codec = C::Unknown([0; 4]);
                other.codec.extradata.clear();
                let mut m = describe(&other, index, start, selected, format)?;
                m.fields.kind = 2;
                Ok(m)
            })
        })
        .collect::<Result<Vec<_>, _>>()?;
    if unknown
        && found
            .iter()
            .all(|m| m.fields.kind != 2 || m.fields.codec == 0)
    {
        return Err(UNSUPPORTED);
    }
    Ok(found)
}

pub fn describe(
    t: &huitzil_core::Track,
    index: u32,
    start: Option<i64>,
    selected: Option<u32>,
    format: FileFormat,
) -> Result<Media, i32> {
    let mp4 = format == FileFormat::Mp4;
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
                C::Av1 => 3,
                C::Vp9 => 4,
                C::Mpeg2Video => 5,
                C::Vc1 => 6,
                C::Mpeg4Visual => 7,
                _ => return Err(UNSUPPORTED),
            };
            o.packaging = match c.codec {
                C::H264 | C::Hevc => match c.nal_format {
                    Some(NalFormat::AnnexB) => 8,
                    Some(NalFormat::LengthPrefixed(n)) => n.into(),
                    None => 0,
                },
                _ => 0,
            };
            let v = c.video.as_ref().ok_or(UNSUPPORTED)?;
            if v.width == 0 || v.height == 0 {
                return Err(UNSUPPORTED);
            }
            // AVI has no display timestamps for B-frame H.264/HEVC; those stay with FFmpeg.
            if format == FileFormat::Avi && matches!(c.codec, C::H264 | C::Hevc) {
                return Err(UNSUPPORTED);
            }
            if matches!(c.codec, C::H264 | C::Hevc) && extra.is_empty() && format != FileFormat::Ts
            {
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
                    if format == FileFormat::Ts && extra.is_empty() {
                        o.packaging = ADTS;
                    } else {
                        // The container may hold the core rate, and MP4 has no room for 96 kHz.
                        o.sample_rate = output_rate(&extra).ok_or(UNSUPPORTED)?;
                    }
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
                C::PcmBluray => {
                    o.bits_per_sample = a.bits_per_sample.unwrap_or(0).into();
                    28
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
        first_keyframe: Vec::new(),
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
    if let Some(tag) = v.fourcc {
        o.valid |= 8192;
        o.fourcc = u32::from_le_bytes(tag);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use huitzil_core::{CodecConfig, Rational, Track as CoreTrack};

    fn av1_track(extradata: Vec<u8>) -> CoreTrack {
        CoreTrack {
            id: 1,
            kind: K::Video,
            time_base: Rational::new(1, 1000),
            codec: CodecConfig {
                codec: C::Av1,
                extradata,
                audio: None,
                video: Some(VideoParams {
                    width: 1920,
                    height: 1080,
                    frame_rate: None,
                    sample_aspect_ratio: None,
                    color: None,
                    mastering_display: None,
                    content_light: None,
                    dolby_vision_config: None,
                    field_order: None,
                    rotation_degrees: None,
                    fourcc: None,
                }),
                nal_format: None,
            },
            language: None,
            default: true,
            duration: None,
            name: None,
            forced: false,
            hearing_impaired: false,
            visual_impaired: false,
            original: false,
            commentary: false,
            codec_delay_ns: None,
            seek_preroll_ns: None,
            block_addition_mappings: vec![],
        }
    }

    #[test]
    fn av1c_sequence_header_detection() {
        // 4-byte av1C with OBU_SEQUENCE_HEADER (0x0a: type=1, has_size=1), size=3, 3 payload bytes
        let valid = vec![0x81, 0x04, 0x0c, 0x00, 0x0a, 0x03, 0x11, 0x22, 0x33];
        assert!(av1c_has_sequence_header(&valid));

        // OBU_METADATA (0x2a: type=5, has_size=1, size=1) followed by OBU_SEQUENCE_HEADER
        let after_meta = vec![
            0x81, 0x04, 0x0c, 0x00, 0x2a, 0x01, 0x00, 0x0a, 0x02, 0xaa, 0xbb,
        ];
        assert!(av1c_has_sequence_header(&after_meta));

        // OBU_SEQUENCE_HEADER without size field (0x08: type=1, has_size=0)
        let no_size = vec![0x81, 0x04, 0x0c, 0x00, 0x08, 0x11, 0x22];
        assert!(av1c_has_sequence_header(&no_size));

        // 4-byte av1C with no configOBUs -> rejected
        assert!(!av1c_has_sequence_header(&[0x81, 0x04, 0x0c, 0x00]));
        // Wrong marker/version -> rejected
        assert!(!av1c_has_sequence_header(&[
            0x82, 0x04, 0x0c, 0x00, 0x0a, 0x01, 0x00
        ]));
        // Forbidden bit set -> rejected
        assert!(!av1c_has_sequence_header(&[
            0x81, 0x04, 0x0c, 0x00, 0x8a, 0x01, 0x00
        ]));
        // Truncated OBU payload -> rejected
        assert!(!av1c_has_sequence_header(&[
            0x81, 0x04, 0x0c, 0x00, 0x0a, 0x05, 0x11
        ]));
        // Only metadata OBU -> rejected
        assert!(!av1c_has_sequence_header(&[
            0x81, 0x04, 0x0c, 0x00, 0x2a, 0x01, 0x00
        ]));

        // describe() maps valid AV1 to codec=3, packaging=0, unchanged extradata
        let m = describe(&av1_track(valid.clone()), 0, Some(0), None, FileFormat::Mkv).unwrap();
        assert_eq!(m.fields.codec, 3);
        assert_eq!(m.fields.packaging, 0);
        assert_eq!(m.extra, valid);

        // describe() accepts AV1 without sequence header OBU (file.rs primes first_keyframe)
        let m_no_seq = describe(
            &av1_track(vec![0x81, 0x04, 0x0c, 0x00]),
            0,
            Some(0),
            None,
            FileFormat::Mp4,
        )
        .unwrap();
        assert_eq!(m_no_seq.fields.codec, 3);

        // Step 4 codecs: VP9=4, MPEG2=5, VC1=6, MPEG4=7 (with optional fourcc)
        for (codec, expected) in [
            (C::Vp9, 4u32),
            (C::Mpeg2Video, 5),
            (C::Vc1, 6),
            (C::Mpeg4Visual, 7),
        ] {
            let mut t = av1_track(Vec::new());
            t.codec.codec = codec;
            if codec == C::Mpeg4Visual {
                t.codec.video.as_mut().unwrap().fourcc = Some(*b"XVID");
            }
            let m = describe(&t, 0, Some(0), None, FileFormat::Mkv).unwrap();
            assert_eq!(m.fields.codec, expected);
            assert_eq!(m.fields.packaging, 0);
            if codec == C::Mpeg4Visual {
                assert_ne!(m.fields.valid & 8192, 0);
                assert_eq!(m.fields.fourcc, u32::from_le_bytes(*b"XVID"));
            }
        }

        // Step 5: H.264/HEVC in AVI are refused; MPEG-4 in AVI is accepted.
        let mut avi_h264 = av1_track(vec![1, 2, 3, 4, 5]);
        avi_h264.codec.codec = C::H264;
        assert_eq!(
            describe(&avi_h264, 0, Some(0), None, FileFormat::Avi).err(),
            Some(UNSUPPORTED)
        );
        let mut avi_mpeg4 = av1_track(Vec::new());
        avi_mpeg4.codec.codec = C::Mpeg4Visual;
        assert_eq!(
            describe(&avi_mpeg4, 0, Some(0), None, FileFormat::Avi)
                .unwrap()
                .fields
                .codec,
            7
        );
    }
}

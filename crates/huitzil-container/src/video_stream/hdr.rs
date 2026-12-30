// SPDX-License-Identifier: MPL-2.0
use huitzil_core::{ContentLightLevel, MasteringDisplay, VideoParams};

// TS-D47. Count payload bytes after emulation prevention removal. Skip
// unrelated messages without allocating a copy of the NAL.
fn number(bytes: &mut impl Iterator<Item = u8>) -> Option<usize> {
    let mut value = 0usize;
    for b in bytes {
        value = value.checked_add(b.into())?;
        if b != 255 {
            return Some(value);
        }
    }
    None
}

pub(super) fn prefix(video: &mut VideoParams, hevc: bool, nal: &[u8]) {
    let Some(&header) = nal.first() else { return };
    let raw = if hevc && header >> 1 & 63 == 39 {
        nal.get(2..)
    } else if !hevc && header & 31 == 6 {
        nal.get(1..)
    } else {
        None
    };
    let Some(raw) = raw else { return };
    let mut bytes = rbsp_bytes(raw);
    while let (Some(kind), Some(len)) = (number(&mut bytes), number(&mut bytes)) {
        let mut data = [0; 24];
        if !matches!((kind, len), (137, 24) | (144, 4)) {
            if bytes.by_ref().take(len).count() != len {
                return;
            }
            continue;
        }
        for slot in &mut data[..len] {
            let Some(b) = bytes.next() else { return };
            *slot = b;
        }
        let word = |i: usize| u16::from_be_bytes([data[i], data[i + 1]]);
        let pair = |i| (word(i), word(i + 2));
        let luminance = |i| (u32::from(word(i)) << 16) | u32::from(word(i + 2));
        if kind == 137 {
            video.mastering_display.get_or_insert(MasteringDisplay {
                primaries_xy: [pair(0), pair(4), pair(8)],
                white_point_xy: pair(12),
                max_luminance: luminance(16),
                min_luminance: luminance(20),
            });
        } else {
            video.content_light.get_or_insert(ContentLightLevel {
                max_cll: word(0),
                max_fall: word(2),
            });
        }
    }
}

/// HLS-D30, MP4-D42, MKV-D46. Inspect only NALs before the first slice.
/// Returns whether nothing is left to learn from this keyframe, of which `packet` may be only the beginning.
#[cfg(any(feature = "isobmff", feature = "matroska"))]
pub fn fill_keyframe_hdr(codec: &mut huitzil_core::CodecConfig, mut packet: &[u8]) -> bool {
    use huitzil_core::{CodecId, NalFormat};
    let hevc = match codec.codec {
        CodecId::Hevc => true,
        CodecId::H264 => false,
        _ => return false,
    };
    let (Some(video), Some(NalFormat::LengthPrefixed(n @ 1..=4))) =
        (&mut codec.video, codec.nal_format)
    else {
        return false;
    };
    let mut need_sps = video
        .color
        .is_none_or(|c| c.full_range.is_none() || [c.primaries, c.transfer, c.matrix].contains(&2));
    while need_sps || video.content_light.is_none() || video.mastering_display.is_none() {
        let Some((size, rest)) = packet.split_at_checked(n.into()) else {
            return false;
        };
        let len = size.iter().fold(0usize, |v, &b| (v << 8) | usize::from(b));
        let Some(&h) = rest.first().filter(|_| len > 0) else {
            return false;
        };
        let kind = if hevc { h >> 1 & 63 } else { h & 31 };
        if matches!((hevc, kind), (true, 0..=31) | (false, 1..=5 | 19..=21)) {
            return true;
        }
        let Some((nal, rest)) = rest.split_at_checked(len) else {
            return false;
        };
        if hevc && nal.len() < 2 {
            packet = rest;
            continue;
        }
        match (hevc, kind) {
            (true, 33) | (false, 7) if need_sps => {
                fill_sps_color(video, hevc, nal);
                need_sps = false;
            }
            (true, 39) | (false, 6) => prefix(video, hevc, nal),
            _ => {}
        }
        packet = rest;
    }
    true
}

fn rbsp_bytes(raw: &[u8]) -> impl Iterator<Item = u8> {
    let mut zeros = 0;
    raw.iter().copied().filter(move |&b| {
        let keep = zeros != 2 || b != 3;
        zeros = if b == 0 { (zeros + 1).min(2) } else { 0 };
        keep
    })
}

// Bound the work even when a NAL claims the entire remaining packet.
#[cfg(any(feature = "isobmff", feature = "matroska"))]
fn fill_sps_color(video: &mut VideoParams, hevc: bool, nal: &[u8]) {
    let Some(raw) = nal.get(if hevc { 2 } else { 1 }..) else {
        return;
    };
    let mut data = [0; 8192];
    let mut len = 0;
    for b in rbsp_bytes(raw).take(data.len()) {
        data[len] = b;
        len += 1;
    }
    if let Some(sps) = super::parse_sps_rbsp(hevc, &data[..len], &[], |_| None) {
        super::config::fill_color(video, sps.color);
    }
}

/// Whether a keyframe may tell the app something about the picture that `codec` doesn't.
#[cfg(any(feature = "isobmff", feature = "matroska"))]
fn lacks_details(codec: &huitzil_core::CodecConfig) -> bool {
    /// SMPTE ST 2084, whose films say how bright they are.
    const PQ: u16 = 16;
    let Some(video) = &codec.video else {
        return true;
    };
    // AV1 decoders read sequence header & HDR metadata from the stream itself (PKS-D21).
    if codec.codec == huitzil_core::CodecId::Av1 {
        return false;
    }
    let pq = video.color.is_some_and(|c| c.transfer == PQ);
    let bright = video.mastering_display.is_some() && video.content_light.is_some();
    !super::config::has_sps(codec.codec, &codec.extradata) || pq && !bright
}

#[cfg(any(feature = "isobmff", feature = "matroska"))]
struct VideoTrackWatch {
    track_id: u32,
    index: usize,
    codec: huitzil_core::CodecId,
    nal_len: u8,
    need_keyframe_hdr: bool,
    /// For HEVC DV Profile 7/8 tracks, until the first RPU.
    dv_rpu_watch: Option<RpuWatch>,
}

/// MP4-D61. A Dolby Vision record without RPUs among the first pictures is taken away until one comes.
#[cfg(any(feature = "isobmff", feature = "matroska"))]
enum RpuWatch {
    Seen(u8),
    Removed(Vec<u8>),
}

#[cfg(any(feature = "isobmff", feature = "matroska"))]
impl RpuWatch {
    const PACKETS: u8 = 8;

    /// Whether the watch goes on behind this packet.
    fn observe(&mut self, video: &mut VideoParams, nal_len: u8, packet: &[u8]) -> bool {
        use huitzil_core::NalFormat;
        let format = Some(NalFormat::LengthPrefixed(nal_len));
        match self {
            Self::Seen(_) if super::dynamic_hdr::packet_has_hevc_rpu(format, packet) => {
                return false;
            }
            Self::Seen(seen) => {
                *seen += 1;
                if *seen >= Self::PACKETS {
                    let Some(record) = video.dolby_vision_config.take() else {
                        return false;
                    };
                    *self = Self::Removed(record);
                }
            }
            Self::Removed(record) => {
                // This may run for the whole film, so only the framing that the packet has.
                let start_code = matches!(packet, [0, 0, 1, ..] | [0, 0, 0, 1, ..]);
                let format = if start_code {
                    Some(NalFormat::AnnexB)
                } else {
                    format
                };
                let mut found = false;
                super::visit_nals(format, packet, |nal| {
                    found |= nal.len() > 2 && nal[0] >> 1 & 63 == 62;
                });
                if found {
                    video
                        .dolby_vision_config
                        .get_or_insert(std::mem::take(record));
                    return false;
                }
            }
        }
        true
    }
}

// Keep this independent of the cursors that seek and resume replace.
#[cfg(any(feature = "isobmff", feature = "matroska"))]
pub(crate) struct PendingKeyframes {
    watched: Vec<VideoTrackWatch>,
    /// Tracks whose first picture in the film was looked at and says nothing more.
    looked: Vec<u32>,
    packets_sanitized: u64,
}

#[cfg(any(feature = "isobmff", feature = "matroska"))]
impl PendingKeyframes {
    pub(crate) fn new(tracks: &[huitzil_core::Track]) -> Self {
        use huitzil_core::{CodecId, NalFormat, TrackKind};
        Self {
            looked: Vec::new(),
            packets_sanitized: 0,
            watched: tracks
                .iter()
                .enumerate()
                .filter_map(|(index, t)| {
                    if t.kind != TrackKind::Video
                        || !matches!(t.codec.codec, CodecId::H264 | CodecId::Hevc)
                    {
                        return None;
                    }
                    let Some(NalFormat::LengthPrefixed(nal_len @ 1..=4)) = t.codec.nal_format
                    else {
                        return None;
                    };
                    let dv_rpu_watch = if t.codec.codec == CodecId::Hevc
                        && let Some(video) = &t.codec.video
                        && let Some(cfg) = &video.dolby_vision_config
                        && cfg.len() >= 4
                        && matches!((cfg[2] >> 1) & 0x7f, 7 | 8)
                    {
                        Some(RpuWatch::Seen(0))
                    } else {
                        None
                    };
                    Some(VideoTrackWatch {
                        track_id: t.id,
                        index,
                        codec: t.codec.codec,
                        nal_len,
                        need_keyframe_hdr: true,
                        dv_rpu_watch,
                    })
                })
                .collect(),
        }
    }

    /// Whether the headers and the film's first picture say all that a keyframe could.
    pub(crate) fn known(&self, tracks: &[huitzil_core::Track]) -> bool {
        tracks
            .iter()
            .filter(|t| t.kind == huitzil_core::TrackKind::Video)
            .all(|t| self.looked.contains(&t.id) || !lacks_details(&t.codec))
    }

    #[cfg(feature = "matroska")]
    pub(crate) fn wants(&self, track: &huitzil_core::Track) -> bool {
        self.watched
            .iter()
            .any(|w| w.track_id == track.id && w.need_keyframe_hdr)
            && lacks_details(&track.codec)
    }

    /// `start` is the beginning of the first picture in the film.
    #[cfg(feature = "matroska")]
    pub(crate) fn look(&mut self, track: &mut huitzil_core::Track, start: &[u8]) {
        if fill_keyframe_hdr(&mut track.codec, start) {
            self.looked.push(track.id);
        }
    }

    pub(crate) fn packets_sanitized(&self) -> u64 {
        self.packets_sanitized
    }

    /// A packet that has to change stays in memory of the host's allocator (PKS-D33).
    pub(crate) fn observe(
        &mut self,
        tracks: &mut [huitzil_core::Track],
        packet: &mut huitzil_core::Packet,
        allocator: &mut impl huitzil_core::Allocator,
    ) -> Result<(), huitzil_core::AllocError> {
        let Some(w) = self
            .watched
            .iter_mut()
            .find(|w| w.track_id == packet.track_id)
        else {
            return Ok(());
        };

        // Fail-closed length-prefixed NAL chain sanitization (zero-alloc on clean packets).
        let orig_len = packet.data.as_slice().len();
        match super::nal::sanitize_length_prefixed(w.codec, w.nal_len, packet.data.as_slice()) {
            Some(std::borrow::Cow::Borrowed(trimmed)) if trimmed.len() < orig_len => {
                let new_len = trimmed.len();
                self.packets_sanitized += 1;
                match &mut packet.data {
                    huitzil_core::PacketBuf::Vec(v) => v.truncate(new_len),
                    huitzil_core::PacketBuf::Host(_) => {
                        packet.data = allocator.alloc_copy(&packet.data.as_slice()[..new_len])?;
                    }
                }
            }
            Some(std::borrow::Cow::Owned(cleaned)) => {
                self.packets_sanitized += 1;
                packet.data = match packet.data {
                    huitzil_core::PacketBuf::Vec(_) => huitzil_core::PacketBuf::from_vec(cleaned),
                    huitzil_core::PacketBuf::Host(_) => allocator.alloc_copy(&cleaned)?,
                };
            }
            _ => {}
        }

        // Fill missing keyframe color/HDR metadata on the first keyframe.
        if packet.keyframe && w.need_keyframe_hdr {
            w.need_keyframe_hdr = false;
            fill_keyframe_hdr(&mut tracks[w.index].codec, packet.data.as_slice());
        }

        // Audit DV Profile 7/8 tracks for missing RPU across the first 8 video packets.
        if let Some(watch) = &mut w.dv_rpu_watch
            && let Some(video) = &mut tracks[w.index].codec.video
            && !watch.observe(video, w.nal_len, packet.data.as_slice())
        {
            w.dv_rpu_watch = None;
        }
        Ok(())
    }
}

#[cfg(all(test, any(feature = "isobmff", feature = "matroska")))]
mod tests {
    use super::*;
    use huitzil_core::{CodecConfig, CodecId, ColorInfo, VideoParams};

    #[test]
    fn av1_hdr_does_not_wait_for_keyframe() {
        let codec = CodecConfig {
            codec: CodecId::Av1,
            extradata: vec![0x81, 0x04, 0x0c, 0x00, 0x0a, 0x01, 0x00],
            audio: None,
            video: Some(VideoParams {
                width: 3840,
                height: 2160,
                frame_rate: None,
                sample_aspect_ratio: None,
                color: Some(ColorInfo {
                    primaries: 9,
                    transfer: 16, // PQ
                    matrix: 9,
                    full_range: Some(false),
                }),
                mastering_display: None,
                content_light: None,
                dolby_vision_config: None,
                field_order: None,
                rotation_degrees: None,
                fourcc: None,
            }),
            nal_format: None,
        };
        assert!(!lacks_details(&codec));
    }

    /// MP4-D61. The first part of a film may be HDR10 and only a later one Dolby Vision.
    #[test]
    fn a_late_rpu_brings_the_record_back() {
        let record = vec![1, 0, 16, 53, 64];
        let mut tracks = dolby_vision_track(record.clone());
        let mut pending = PendingKeyframes::new(&tracks);
        let slice = [0u8, 0, 0, 4, 2, 1, 0xaf, 0];
        let rpu = [&slice[..], &[0, 0, 0, 4, 62 << 1, 1, 0x19, 8]].concat();
        let mut show = |tracks: &mut Vec<huitzil_core::Track>, data: &[u8]| {
            let mut p = packet(data);
            pending
                .observe(tracks, &mut p, &mut huitzil_core::HeapAllocator)
                .unwrap();
            assert_eq!(p.data.as_slice(), data);
            tracks[0]
                .codec
                .video
                .as_ref()
                .unwrap()
                .dolby_vision_config
                .clone()
        };
        for _ in 0..7 {
            assert!(show(&mut tracks, &slice).is_some());
        }
        for _ in 0..200 {
            assert_eq!(show(&mut tracks, &slice), None);
        }
        assert_eq!(show(&mut tracks, &rpu), Some(record.clone()));
        for _ in 0..20 {
            assert_eq!(show(&mut tracks, &slice), Some(record.clone()));
        }
    }

    fn packet(data: &[u8]) -> huitzil_core::Packet {
        huitzil_core::Packet {
            side_data: Vec::new(),
            track_id: 1,
            pts: Some(0),
            dts: Some(0),
            duration: 1,
            keyframe: false,
            pos: 0,
            data: huitzil_core::PacketBuf::from_vec(data.to_vec()),
            trim_start_samples: 0,
            trim_end_samples: 0,
        }
    }

    fn dolby_vision_track(record: Vec<u8>) -> Vec<huitzil_core::Track> {
        vec![huitzil_core::Track {
            block_addition_mappings: Vec::new(),
            id: 1,
            kind: huitzil_core::TrackKind::Video,
            time_base: huitzil_core::Rational::new(1, 1000),
            codec: CodecConfig {
                codec: CodecId::Hevc,
                extradata: Vec::new(),
                audio: None,
                video: Some(VideoParams {
                    width: 64,
                    height: 64,
                    frame_rate: None,
                    sample_aspect_ratio: None,
                    color: None,
                    mastering_display: None,
                    content_light: None,
                    dolby_vision_config: Some(record),
                    field_order: None,
                    rotation_degrees: None,
                    fourcc: None,
                }),
                nal_format: Some(huitzil_core::NalFormat::LengthPrefixed(4)),
            },
            language: None,
            default: false,
            duration: None,
            name: None,
            forced: false,
            hearing_impaired: false,
            visual_impaired: false,
            original: false,
            commentary: false,
            codec_delay_ns: None,
            seek_preroll_ns: None,
        }]
    }
}

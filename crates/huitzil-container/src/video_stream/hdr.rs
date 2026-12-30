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

// Keep this independent of the cursors that seek and resume replace.
#[cfg(any(feature = "isobmff", feature = "matroska"))]
pub(crate) struct PendingKeyframes {
    pending: Vec<(u32, usize)>,
    /// Tracks whose first picture in the film was looked at and says nothing more.
    looked: Vec<u32>,
}

#[cfg(any(feature = "isobmff", feature = "matroska"))]
impl PendingKeyframes {
    pub(crate) fn new(tracks: &[huitzil_core::Track]) -> Self {
        use huitzil_core::{CodecId, NalFormat, TrackKind};
        Self {
            looked: Vec::new(),
            pending: tracks
                .iter()
                .enumerate()
                .filter(|(_, t)| {
                    t.kind == TrackKind::Video
                        && matches!(t.codec.codec, CodecId::H264 | CodecId::Hevc)
                        && matches!(t.codec.nal_format, Some(NalFormat::LengthPrefixed(_)))
                })
                .map(|(index, t)| (t.id, index))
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
        self.pending.iter().any(|&(id, _)| id == track.id) && lacks_details(&track.codec)
    }

    /// `start` is the beginning of the first picture in the film.
    #[cfg(feature = "matroska")]
    pub(crate) fn look(&mut self, track: &mut huitzil_core::Track, start: &[u8]) {
        if fill_keyframe_hdr(&mut track.codec, start) {
            self.looked.push(track.id);
        }
    }

    pub(crate) fn observe(
        &mut self,
        tracks: &mut [huitzil_core::Track],
        packet: &huitzil_core::Packet,
    ) {
        if packet.keyframe
            && let Some(pos) = self
                .pending
                .iter()
                .position(|&(id, _)| id == packet.track_id)
        {
            let (_, index) = self.pending.swap_remove(pos);
            fill_keyframe_hdr(&mut tracks[index].codec, packet.data.as_slice());
        }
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
            }),
            nal_format: None,
        };
        assert!(!lacks_details(&codec));
    }
}

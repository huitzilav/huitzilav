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
#[cfg(any(feature = "isobmff", feature = "matroska"))]
pub fn fill_keyframe_hdr(codec: &mut huitzil_core::CodecConfig, mut packet: &[u8]) {
    use huitzil_core::{CodecId, NalFormat};
    let hevc = match codec.codec {
        CodecId::Hevc => true,
        CodecId::H264 => false,
        _ => return,
    };
    let (Some(video), Some(NalFormat::LengthPrefixed(n @ 1..=4))) =
        (&mut codec.video, codec.nal_format)
    else {
        return;
    };
    let mut need_sps = video
        .color
        .is_none_or(|c| c.full_range.is_none() || [c.primaries, c.transfer, c.matrix].contains(&2));
    while need_sps || video.content_light.is_none() || video.mastering_display.is_none() {
        let Some((size, rest)) = packet.split_at_checked(n.into()) else {
            return;
        };
        let len = size.iter().fold(0usize, |v, &b| (v << 8) | usize::from(b));
        let Some((nal, rest)) = rest.split_at_checked(len) else {
            return;
        };
        let Some(&h) = nal.first() else { return };
        let kind = if hevc { h >> 1 & 63 } else { h & 31 };
        match (hevc, kind) {
            (true, 0..=31) | (false, 1..=5 | 19..=21) => return,
            (true, 33) | (false, 7) if need_sps => {
                fill_sps_color(video, hevc, nal);
                need_sps = false;
            }
            (true, 39) | (false, 6) => prefix(video, hevc, nal),
            _ => {}
        }
        packet = rest;
    }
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

// Keep this independent of the cursors that seek and resume replace.
#[cfg(any(feature = "isobmff", feature = "matroska"))]
pub(crate) struct PendingKeyframes(Vec<(u32, usize)>);

#[cfg(any(feature = "isobmff", feature = "matroska"))]
impl PendingKeyframes {
    pub(crate) fn new(tracks: &[huitzil_core::Track]) -> Self {
        use huitzil_core::{CodecId, NalFormat, TrackKind};
        Self(
            tracks
                .iter()
                .enumerate()
                .filter(|(_, t)| {
                    t.kind == TrackKind::Video
                        && matches!(t.codec.codec, CodecId::H264 | CodecId::Hevc)
                        && matches!(t.codec.nal_format, Some(NalFormat::LengthPrefixed(_)))
                })
                .map(|(index, t)| (t.id, index))
                .collect(),
        )
    }

    pub(crate) fn observe(
        &mut self,
        tracks: &mut [huitzil_core::Track],
        packet: &huitzil_core::Packet,
    ) {
        if packet.keyframe
            && let Some(pos) = self.0.iter().position(|&(id, _)| id == packet.track_id)
        {
            let (_, index) = self.0.swap_remove(pos);
            fill_keyframe_hdr(&mut tracks[index].codec, packet.data.as_slice());
        }
    }
}

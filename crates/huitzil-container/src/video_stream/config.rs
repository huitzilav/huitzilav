// SPDX-License-Identifier: MPL-2.0
use huitzil_core::{CodecId, VideoParams};

// MP4-D40, MKV-D45. Retain at most one SPS and one VPS per four-bit id.
// A broken later array does not invalidate earlier complete NALs.
pub(crate) fn fill_config(video: &mut VideoParams, codec: CodecId, record: &[u8]) {
    if record.first() != Some(&1) {
        return;
    }
    let mut vps = [None; 16];
    let mut sps = None;
    visit(record, codec, |kind, nal| match (codec, kind) {
        (CodecId::Hevc, 39) => super::hdr::prefix(video, true, nal),
        (CodecId::Hevc, 32) if nal.len() > 2 => {
            vps[usize::from(nal[2] >> 4)].get_or_insert(nal);
        }
        (CodecId::Hevc, 33) | (CodecId::H264, 7) => {
            sps.get_or_insert(nal);
        }
        _ => {}
    });
    if let Some(sps) = sps
        && let Some(stream) =
            super::parse_sps(codec == CodecId::Hevc, sps, &[], |id| vps[usize::from(id)])
    {
        video.frame_rate = video.frame_rate.or(stream.frame_rate);
        video.field_order = video.field_order.or(stream.field_order);
        video.sample_aspect_ratio = video.sample_aspect_ratio.or(stream.sample_aspect_ratio);
        fill_color(video, stream.color);
    }
}

/// Whether the setup record has the parameters of the stream, not only the packets.
pub(super) fn has_sps(codec: CodecId, record: &[u8]) -> bool {
    let mut found = false;
    if record.first() == Some(&1) {
        visit(record, codec, |kind, _| {
            found |= matches!((codec, kind), (CodecId::Hevc, 33) | (CodecId::H264, 7));
        });
    }
    found
}

pub(super) fn fill_color(video: &mut VideoParams, color: Option<huitzil_core::ColorInfo>) {
    if let Some(src) = color {
        let dst = video.color.get_or_insert(src);
        if dst.primaries == 2 {
            dst.primaries = src.primaries
        }
        if dst.transfer == 2 {
            dst.transfer = src.transfer
        }
        if dst.matrix == 2 {
            dst.matrix = src.matrix
        }
        dst.full_range = dst.full_range.or(src.full_range);
    }
}

fn visit<'a>(record: &'a [u8], codec: CodecId, mut emit: impl FnMut(u8, &'a [u8])) -> Option<()> {
    let (mut bytes, arrays) = match codec {
        CodecId::H264 => (record.get(6..)?, 1),
        CodecId::Hevc => (record.get(23..)?, record[22]),
        _ => return None,
    };
    for _ in 0..arrays {
        let (kind, count) = if codec == CodecId::H264 {
            (7, u16::from(record[5] & 31))
        } else {
            let (header, rest) = bytes.split_at_checked(3)?;
            bytes = rest;
            (header[0] & 63, u16::from_be_bytes([header[1], header[2]]))
        };
        for _ in 0..count {
            let (size, rest) = bytes.split_at_checked(2)?;
            let (nal, rest) =
                rest.split_at_checked(u16::from_be_bytes([size[0], size[1]]).into())?;
            bytes = rest;
            let header = *nal.first()?;
            let matches_array = if codec == CodecId::Hevc {
                nal.len() >= 2 && header >> 1 & 63 == kind
            } else {
                header & 31 == kind
            };
            if matches_array {
                emit(kind, nal)
            }
        }
    }
    Some(())
}

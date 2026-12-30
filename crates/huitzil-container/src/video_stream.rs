// SPDX-License-Identifier: MPL-2.0
//! TS-D39, TS-D40. Parameter sets and prefix SEI (TS-D47).
use crate::bits::BitReader;
use huitzil_core::{ColorInfo, FieldOrder, Rational, VideoParams};

#[cfg(feature = "mpegts")]
use huitzil_core::CodecId;
#[cfg(feature = "mpegts")]
pub(super) fn parameters(codec: CodecId, nals: &[&[u8]]) -> Option<VideoParams> {
    let hevc = codec == CodecId::Hevc;
    let sps = nals.iter().find(|n| {
        if hevc {
            n[0] >> 1 & 63 == 33
        } else {
            n[0] & 31 == 7
        }
    })?;
    let mut video = parse_sps(hevc, sps, nals, |id| {
        nals.iter()
            .copied()
            .find(|n| n[0] >> 1 & 63 == 32 && n.get(2).is_some_and(|v| v >> 4 == id))
    })?;
    for nal in nals {
        hdr::prefix(&mut video, hevc, nal);
    }
    Some(video)
}

fn parse_sps<'a>(
    hevc: bool,
    sps: &[u8],
    nals: &[&[u8]],
    vps: impl FnOnce(u8) -> Option<&'a [u8]>,
) -> Option<VideoParams> {
    let data = unescape(sps.get(if hevc { 2 } else { 1 }..)?);
    parse_sps_rbsp(hevc, &data, nals, vps)
}

fn parse_sps_rbsp<'a>(
    hevc: bool,
    data: &[u8],
    nals: &[&[u8]],
    vps: impl FnOnce(u8) -> Option<&'a [u8]>,
) -> Option<VideoParams> {
    let mut b = BitReader::new(data);
    let mut field_order = None;
    let (width, height) = if hevc {
        hevc_sps(&mut b)?
    } else {
        avc_sps(&mut b, &mut field_order)?
    };
    let mut info = Vui {
        order: field_order,
        ..Default::default()
    };
    let frame_rate = vui(&mut b, hevc, &mut info, nals).or_else(|| {
        if !hevc {
            return None;
        }
        let vps = vps(data[0] >> 4)?;
        vps_rate(&mut BitReader::new(&unescape(&vps[2..])))
    });
    Some(VideoParams {
        width,
        height,
        frame_rate,
        color: info.color,
        mastering_display: None,
        content_light: None,
        dolby_vision_config: None,
        field_order: info.order,
        sample_aspect_ratio: info.sar,
        rotation_degrees: None,
        fourcc: None,
    })
}

fn dimensions(w: u32, h: u32, x: u32, y: u32, b: &mut BitReader<'_>) -> Option<(u16, u16)> {
    let (mut w, mut h) = (w, h);
    if b.flag()? {
        w = w.checked_sub(b.ue()?.checked_add(b.ue()?)?.checked_mul(x)?)?;
        h = h.checked_sub(b.ue()?.checked_add(b.ue()?)?.checked_mul(y)?)?;
    }
    if w == 0 || h == 0 {
        return None;
    }
    Some((w.try_into().ok()?, h.try_into().ok()?))
}

fn chroma_units(c: u32) -> Option<(u32, u32)> {
    match c {
        0 | 3 => Some((1, 1)),
        1 => Some((2, 2)),
        2 => Some((2, 1)),
        _ => None,
    }
}

// H.264 §7.3.2.1.1. Signed Exp-Golomb values occupy the same bits as ue(v).
/// H.264 7.3.2.1.1.1. Skips the lists behind `seq_scaling_matrix_present_flag`.
fn skip_scaling_lists(b: &mut BitReader<'_>, chroma_format: u32) -> Option<()> {
    for i in 0..if chroma_format == 3 { 12 } else { 8 } {
        if b.flag()? {
            let mut scale = 8i64;
            for _ in 0..if i < 6 { 16 } else { 64 } {
                let code = i64::from(b.ue()?);
                let delta = if code % 2 == 1 {
                    (code + 1) / 2
                } else {
                    -code / 2
                };
                scale = (scale + delta).rem_euclid(256);
                if scale == 0 {
                    break;
                }
            }
        }
    }
    Some(())
}

fn avc_sps(b: &mut BitReader<'_>, order: &mut Option<FieldOrder>) -> Option<(u16, u16)> {
    let profile = b.read_bits(8)?;
    b.skip(16)?;
    if b.ue()? > 31 {
        return None;
    }
    let mut chroma = 1;
    if matches!(
        profile,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma = b.ue()?;
        if chroma == 3 {
            b.skip(1)?
        }
        if b.ue()? > 6 || b.ue()? > 6 {
            return None;
        }
        b.skip(1)?;
        if b.flag()? {
            skip_scaling_lists(b, chroma)?;
        }
    }
    let (x, y) = chroma_units(chroma)?;
    if b.ue()? > 12 {
        return None;
    }
    match b.ue()? {
        0 => {
            if b.ue()? > 12 {
                return None;
            }
        }
        1 => {
            b.skip(1)?;
            b.ue()?;
            b.ue()?;
            let n = b.ue()?;
            if n > 255 {
                return None;
            }
            for _ in 0..n {
                b.ue()?;
            }
        }
        2 => {}
        _ => return None,
    }
    b.ue()?;
    b.skip(1)?;
    let w = b.ue()?.checked_add(1)?.checked_mul(16)?;
    let rows = b.ue()?.checked_add(1)?;
    let fields = if b.flag()? {
        1
    } else {
        b.skip(1)?;
        2
    };
    b.skip(1)?;
    // TS-D42. frame_mbs_only_flag precludes field pictures.
    *order = Some(if fields == 1 {
        FieldOrder::Progressive
    } else {
        FieldOrder::Interlaced
    });
    dimensions(w, rows.checked_mul(16 * fields)?, x, y * fields, b)
}

// H.265 §7.3.3 profile_tier_level and sub-layer ordering.
fn layers(b: &mut BitReader<'_>, vps: bool) -> Option<u32> {
    let max = b.read_bits(3)? as usize;
    if max > 6 {
        return None;
    }
    b.skip(if vps { 17 } else { 1 })?;
    b.skip(96)?;
    let mut bits = 0;
    for _ in 0..max {
        if b.flag()? {
            bits += 88
        }
        if b.flag()? {
            bits += 8
        }
    }
    if max > 0 {
        b.skip((8 - max) * 2)?
    }
    b.skip(bits)?;
    Some(max as u32)
}
fn ordering(b: &mut BitReader<'_>, max: u32) -> Option<()> {
    let first = if b.flag()? { 0 } else { max };
    for _ in first..=max {
        b.ue()?;
        b.ue()?;
        b.ue()?;
    }
    Some(())
}
fn vps_rate(b: &mut BitReader<'_>) -> Option<Rational> {
    b.skip(12)?;
    let max = layers(b, true)?;
    ordering(b, max)?;
    let width = b.read_bits(6)? + 1;
    let sets = b.ue()?;
    if sets > 1023 {
        return None;
    }
    b.skip((sets * width) as usize)?;
    timing(b, true)
}

// H.265 §7.3.7. Count reference pictures without storing the deltas.
fn reference_sets(b: &mut BitReader<'_>) -> Option<()> {
    let sets = b.ue()?;
    if sets > 64 {
        return None;
    }
    let mut count = 0;
    for i in 0..sets {
        if i != 0 && b.flag()? {
            b.skip(1)?;
            b.ue()?;
            let previous = count;
            count = 0;
            for _ in 0..=previous {
                if b.flag()? || b.flag()? {
                    count += 1
                }
            }
        } else {
            count = b.ue()?.checked_add(b.ue()?)?;
            if count > 16 {
                return None;
            }
            for _ in 0..count {
                b.ue()?;
                b.skip(1)?
            }
        }
        if count > 16 {
            return None;
        }
    }
    Some(())
}

fn hevc_sps(b: &mut BitReader<'_>) -> Option<(u16, u16)> {
    b.skip(4)?;
    let max = layers(b, false)?;
    if b.ue()? > 15 {
        return None;
    }
    let c = b.ue()?;
    let (x, y) = chroma_units(c)?;
    if c == 3 {
        b.skip(1)?
    }
    let size = dimensions(b.ue()?, b.ue()?, x, y, b)?;
    b.ue()?;
    b.ue()?;
    let poc = b.ue()?;
    if poc > 12 {
        return None;
    }
    ordering(b, max)?;
    for _ in 0..6 {
        b.ue()?;
    }
    if b.flag()? && b.flag()? {
        for size in 0..4 {
            for _ in 0..if size == 3 { 2 } else { 6 } {
                if b.flag()? {
                    if size > 1 {
                        b.ue()?;
                    }
                    for _ in 0..if size == 0 { 16 } else { 64 } {
                        b.ue()?;
                    }
                } else {
                    b.ue()?;
                }
            }
        }
    }
    b.skip(2)?;
    if b.flag()? {
        b.skip(8)?;
        b.ue()?;
        b.ue()?;
        b.skip(1)?
    }
    reference_sets(b)?;
    if b.flag()? {
        let n = b.ue()?;
        if n > 32 {
            return None;
        }
        b.skip((n * (poc + 5)) as usize)?;
    }
    b.skip(2)?;
    Some(size)
}

#[cfg(any(feature = "isobmff", feature = "matroska"))]
mod config;
mod hdr;
#[cfg(any(feature = "isobmff", feature = "matroska"))]
pub(crate) use config::fill_config;
#[cfg(any(feature = "isobmff", feature = "matroska"))]
pub(crate) use hdr::PendingKeyframes;
#[cfg(feature = "isobmff")]
pub use hdr::fill_keyframe_hdr;

#[derive(Default)]
struct Vui {
    order: Option<FieldOrder>,
    sar: Option<Rational>,
    color: Option<ColorInfo>,
}

// H.264 and H.265 Annex E, aspect_ratio_idc 1..=16.
const SAR: [(u32, u32); 16] = [
    (1, 1),
    (12, 11),
    (10, 11),
    (16, 11),
    (40, 33),
    (24, 11),
    (20, 11),
    (32, 11),
    (80, 33),
    (18, 11),
    (15, 11),
    (64, 33),
    (160, 99),
    (4, 3),
    (3, 2),
    (2, 1),
];

fn vui(b: &mut BitReader<'_>, hevc: bool, info: &mut Vui, nals: &[&[u8]]) -> Option<Rational> {
    if !b.flag()? {
        return None;
    }
    if b.flag()? {
        info.sar = match b.read_bits(8)? {
            255 => crate::reduced_rate(b.read_bits(16)?, b.read_bits(16)?.into()),
            id @ 1..=16 => {
                let (n, d) = SAR[id as usize - 1];
                Some(Rational::new(n, d))
            }
            _ => None,
        };
    }
    if b.flag()? {
        b.skip(1)?
    }
    if b.flag()? {
        b.skip(3)?;
        let color = info.color.insert(ColorInfo {
            primaries: 2,
            transfer: 2,
            matrix: 2,
            full_range: Some(b.flag()?),
        });
        if b.flag()? {
            color.primaries = b.read_bits(8)? as u16;
            color.transfer = b.read_bits(8)? as u16;
            color.matrix = b.read_bits(8)? as u16;
        }
    }
    if b.flag()? {
        b.ue()?;
        b.ue()?;
    }
    if hevc {
        // TS-D43. neutral_chroma_indication, field_seq, frame_field_info_present.
        b.skip(1)?;
        if b.flag()? {
            info.order = Some(FieldOrder::Interlaced)
        }
        b.skip(1)?;
        if b.flag()? {
            for _ in 0..4 {
                b.ue()?;
            }
        }
    }
    let rate = timing(b, hevc);
    if !hevc
        && info.order == Some(FieldOrder::Interlaced)
        && let Some(delay) = pic_struct_delay(b)
        && let Some(display) = nals
            .iter()
            .filter(|n| n.first().is_some_and(|h| h & 31 == 6))
            .find_map(|n| picture_timing(&unescape(&n[1..]), delay))
    {
        info.order = Some(display);
    }
    rate
}
fn timing(b: &mut BitReader<'_>, hevc: bool) -> Option<Rational> {
    if !b.flag()? {
        return None;
    }
    let ticks = u64::from(b.read_bits(32)?);
    let scale = b.read_bits(32)?;
    if !hevc {
        b.skip(1)?;
    } // fixed_frame_rate_flag
    crate::reduced_rate(scale, ticks * if hevc { 1 } else { 2 })
}

// TS-D42. H.264 E.1.2 HRD delay widths precede pic_struct in D.1.3.
fn pic_struct_delay(b: &mut BitReader<'_>) -> Option<usize> {
    let mut delay = 0;
    for _ in 0..2 {
        if b.flag()? {
            let count = b.ue()?;
            if count > 31 {
                return None;
            }
            b.skip(8)?;
            for _ in 0..=count {
                b.ue()?;
                b.ue()?;
                b.skip(1)?;
            }
            b.skip(5)?;
            delay = (b.read_bits(5)? + b.read_bits(5)? + 2) as usize;
            b.skip(5)?;
        }
    }
    if delay != 0 {
        b.skip(1)?
    }
    b.flag()?.then_some(delay)
}

fn sei_number(data: &mut &[u8]) -> Option<usize> {
    let mut n = 0usize;
    loop {
        let (&v, rest) = data.split_first()?;
        *data = rest;
        n = n.checked_add(v.into())?;
        if v != 255 {
            return Some(n);
        }
    }
}

fn picture_timing(mut data: &[u8], delay: usize) -> Option<FieldOrder> {
    while !data.is_empty() {
        let kind = sei_number(&mut data)?;
        let len = sei_number(&mut data)?;
        let (payload, rest) = data.split_at_checked(len)?;
        data = rest;
        if kind == 1 {
            let mut b = BitReader::new(payload);
            b.skip(delay)?;
            return match b.read_bits(4)? {
                1 | 3 | 5 => Some(FieldOrder::TopFirst),
                2 | 4 | 6 => Some(FieldOrder::BottomFirst),
                _ => None,
            };
        }
    }
    None
}

#[cfg(test)]
mod tests;

pub mod dynamic_hdr;
pub mod nal;
pub mod pts_repair;
#[cfg(any(feature = "mpegts", feature = "matroska"))]
pub(crate) mod vc1;

pub(super) fn unescape(rbsp_raw: &[u8]) -> Vec<u8> {
    // Strip emulation prevention bytes (00 00 03 -> 00 00).
    let mut rbsp = Vec::with_capacity(rbsp_raw.len());
    rbsp.extend(rbsp_bytes(rbsp_raw));
    rbsp
}

pub(super) fn rbsp_bytes(raw: &[u8]) -> impl Iterator<Item = u8> + '_ {
    let mut zeros = 0u8;
    raw.iter().copied().filter(move |&b| {
        let keep = zeros != 2 || b != 3;
        zeros = if b == 0 { (zeros + 1).min(2) } else { 0 };
        keep
    })
}

pub(super) fn unescape_into<const N: usize>(raw: &[u8], out: &mut [u8; N]) -> usize {
    let mut len = 0;
    for b in rbsp_bytes(raw).take(N) {
        out[len] = b;
        len += 1;
    }
    len
}

#[cfg(feature = "mpegts")]
fn find_one(haystack: &[u8]) -> Option<usize> {
    memchr::memchr(1, haystack)
}

#[cfg(not(feature = "mpegts"))]
fn find_one(haystack: &[u8]) -> Option<usize> {
    haystack.iter().position(|&b| b == 1)
}

pub(super) fn visit_nals(
    nal_format: Option<huitzil_core::NalFormat>,
    packet: &[u8],
    mut f: impl FnMut(&[u8]),
) {
    match nal_format {
        Some(huitzil_core::NalFormat::LengthPrefixed(n @ 1..=4)) => {
            let n = usize::from(n);
            let mut pos = 0usize;
            while let Some(size_bytes) = packet.get(pos..pos + n) {
                let len = size_bytes
                    .iter()
                    .fold(0usize, |v, &b| (v << 8) | usize::from(b));
                let Some(end) = pos.checked_add(n).and_then(|s| s.checked_add(len)) else {
                    break;
                };
                if end > packet.len() {
                    break;
                }
                f(&packet[pos + n..end]);
                pos = end;
            }
        }
        _ => {
            // Annex-B start-code scan accelerated by finding 0x01 bytes.
            let mut pos = 0usize;
            let mut nal_start: Option<usize> = None;
            while let Some(rel) = find_one(&packet[pos..]) {
                let one = pos + rel;
                let sc_start = if one >= 3 && packet[one - 3..one] == [0, 0, 0] {
                    Some(one - 3)
                } else if one >= 2 && packet[one - 2..one] == [0, 0] {
                    Some(one - 2)
                } else {
                    None
                };
                if let Some(sc) = sc_start {
                    if let Some(s) = nal_start {
                        f(&packet[s..sc]);
                    }
                    nal_start = Some(one + 1);
                }
                pos = one + 1;
            }
            if let Some(s) = nal_start
                && s < packet.len()
            {
                f(&packet[s..]);
            }
        }
    }
}

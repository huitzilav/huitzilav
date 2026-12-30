// SPDX-License-Identifier: MPL-2.0
//! Fail-closed sanitization for length-prefixed H.264/HEVC NAL chains.
//!
//! Guards hardware decoders against:
//! - Overrunning NAL length chains (truncated cleanly at the last complete NAL, if a slice is left).
//! - Incomplete 1-byte HEVC NAL headers (dropped while keeping valid NALs).
//! - Malformed leading H.264 IDR slices immediately followed by a valid IDR slice.
use crate::bits::BitReader;
use huitzil_core::CodecId;
use std::borrow::Cow;

/// Sanitizes a length-prefixed H.264 or HEVC sample.
///
/// - Returns `Some(Cow::Borrowed(sample))` with zero allocation when every NAL is well-formed.
/// - Returns `Some(Cow::Borrowed(&sample[..end]))` when only a trailing overrun was trimmed.
///   A picture whose only slice would be trimmed stays as it is.
/// - Returns `Some(Cow::Owned(cleaned))` when an interior incomplete HEVC NAL or bogus leading
///   H.264 IDR unit was removed.
/// - Returns `None` when no valid NAL remains (caller may drop the sample).
#[must_use]
pub fn sanitize_length_prefixed(
    codec: CodecId,
    nal_length_size: u8,
    sample: &[u8],
) -> Option<Cow<'_, [u8]>> {
    let hevc = match codec {
        CodecId::Hevc => true,
        CodecId::H264 => false,
        _ => return Some(Cow::Borrowed(sample)),
    };
    let n = usize::from(nal_length_size);
    if !(1..=4).contains(&n) {
        return Some(Cow::Borrowed(sample));
    }
    let min_nal_len = if hevc { 2 } else { 1 };

    // Zero-allocation fast pass: validate every NAL length and check the first two NALs
    // for the H.264 bogus leading IDR pattern before ever touching the heap.
    let mut pos = 0usize;
    let mut valid_count = 0usize;
    let mut needs_rewrite = false;
    let mut truncated_end: Option<usize> = None;
    let mut first_two: [(usize, usize); 2] = [(0, 0); 2];

    while pos < sample.len() {
        let Some(size_bytes) = sample.get(pos..pos + n) else {
            truncated_end = Some(pos);
            break;
        };
        let len = size_bytes
            .iter()
            .fold(0usize, |v, &b| (v << 8) | usize::from(b));
        let Some(end) = pos.checked_add(n).and_then(|s| s.checked_add(len)) else {
            truncated_end = Some(pos);
            break;
        };
        if end > sample.len() {
            truncated_end = Some(pos);
            break;
        }
        if len < min_nal_len {
            needs_rewrite = true;
        } else {
            if valid_count < 2 {
                first_two[valid_count] = (pos, end);
            }
            valid_count += 1;
        }
        pos = end;
    }

    if valid_count == 0 {
        return None;
    }
    // Start codes instead of lengths. Cutting would leave a few bytes of the picture.
    if truncated_end.is_some() && matches!(sample, [0, 0, 1, ..] | [0, 0, 0, 1, ..]) {
        return Some(Cow::Borrowed(sample));
    }

    // MP4-D60. The picture is in the part that would go. Its decoder may still find it there.
    if let Some(end) = truncated_end
        && sample.len() - end > n
        && !has_slice(hevc, nal_length_size, &sample[..end])
    {
        return Some(Cow::Borrowed(sample));
    }

    // H.264: drop a malformed leading IDR slice (type 5) if immediately followed by a real IDR.
    let drop_leading_idr = !hevc && valid_count >= 2 && {
        let first_nal = &sample[first_two[0].0 + n..first_two[0].1];
        let second_nal = &sample[first_two[1].0 + n..first_two[1].1];
        (first_nal[0] & 0x1f) == 5
            && (second_nal[0] & 0x1f) == 5
            && !looks_like_valid_h264_slice(first_nal)
            && looks_like_valid_h264_slice(second_nal)
    };
    if drop_leading_idr {
        needs_rewrite = true;
    }

    if !needs_rewrite {
        return match truncated_end {
            None => Some(Cow::Borrowed(sample)),
            Some(end) => Some(Cow::Borrowed(&sample[..end])),
        };
    }

    // Slow path (rare): rebuild sample omitting incomplete HEVC headers / bogus leading IDR.
    let limit = truncated_end.unwrap_or(sample.len());
    let mut out = Vec::with_capacity(limit);
    let mut p = 0usize;
    let mut emitted = 0usize;
    while p < limit {
        let size_bytes = &sample[p..p + n];
        let len = size_bytes
            .iter()
            .fold(0usize, |v, &b| (v << 8) | usize::from(b));
        let end = p + n + len;
        if len >= min_nal_len {
            if !(drop_leading_idr && emitted == 0) {
                out.extend_from_slice(&sample[p..end]);
            }
            emitted += 1;
        }
        p = end;
    }
    if out.is_empty() {
        return None;
    }
    Some(Cow::Owned(out))
}

fn has_slice(hevc: bool, nal_length_size: u8, units: &[u8]) -> bool {
    let mut found = false;
    let format = Some(huitzil_core::NalFormat::LengthPrefixed(nal_length_size));
    super::visit_nals(format, units, |nal| {
        found |= match nal.first() {
            Some(h) if hevc => nal.len() > 1 && h >> 1 & 63 <= 31,
            Some(h) => matches!(h & 31, 1..=5),
            None => false,
        }
    });
    found
}

/// Checks the first few Exp-Golomb fields of an H.264 slice header:
/// `first_mb_in_slice`, `slice_type` (0..=9), and `pic_parameter_set_id` (0..=255).
fn looks_like_valid_h264_slice(nal: &[u8]) -> bool {
    let Some(raw) = nal.get(1..) else {
        return false;
    };
    if raw.is_empty() {
        return false;
    }
    // Only need the first ~12 bytes on the stack to parse the three leading ue(v) fields.
    let mut head = [0u8; 12];
    let head_len = super::unescape_into(raw, &mut head);
    let mut b = BitReader::new(&head[..head_len]);
    let Some(_first_mb) = b.ue() else {
        return false;
    };
    let Some(slice_type) = b.ue() else {
        return false;
    };
    if slice_type > 9 {
        return false;
    }
    let Some(pps_id) = b.ue() else {
        return false;
    };
    pps_id <= 255
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lp4(nal: &[u8]) -> Vec<u8> {
        let mut out = (nal.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(nal);
        out
    }

    #[test]
    fn clean_sample_is_borrowed_zero_copy() {
        let sample = [lp4(&[0x65, 0x88, 0x84, 0x21]), lp4(&[0x41, 0x9a, 0x01])].concat();
        let res = sanitize_length_prefixed(CodecId::H264, 4, &sample).unwrap();
        assert!(matches!(res, Cow::Borrowed(_)));
        assert_eq!(res.as_ref(), sample.as_slice());
    }

    /// Start codes in a track that announces length fields: `00 00 00 01` reads as a unit of one byte.
    #[test]
    fn start_codes_are_left_alone() {
        for code in [&[0u8, 0, 0, 1][..], &[0, 0, 1]] {
            let h264 = [
                code,
                &[0x67, 0x64, 0, 0x28],
                code,
                &[0x65, 0x88, 0x84, 0x21],
            ]
            .concat();
            let hevc = [code, &[0x40, 1, 0x0c, 1], code, &[0x26, 1, 0xaf, 0]].concat();
            for (codec, sample) in [(CodecId::H264, h264), (CodecId::Hevc, hevc)] {
                let res = sanitize_length_prefixed(codec, 4, &sample);
                assert!(
                    res.is_none_or(|r| r.as_ref() == sample),
                    "{codec:?} {code:?}"
                );
            }
        }
    }

    #[test]
    fn overrunning_nal_chain_is_truncated_to_last_complete_nal() {
        let good = lp4(&[0x26, 0x01, 0xaf, 0x00]);
        let mut sample = good.clone();
        // Claims 500 bytes, only 3 bytes follow.
        sample.extend_from_slice(&500u32.to_be_bytes());
        sample.extend_from_slice(&[0x01, 0x02, 0x03]);
        let res = sanitize_length_prefixed(CodecId::Hevc, 4, &sample).unwrap();
        assert!(matches!(res, Cow::Borrowed(_)));
        assert_eq!(res.as_ref(), good.as_slice());
    }

    #[test]
    fn incomplete_hevc_one_byte_header_is_removed_keeping_valid_nals() {
        let bad = lp4(&[0x4e]); // 1-byte HEVC NAL (incomplete header)
        let good = lp4(&[0x26, 0x01, 0xaf, 0x00]);
        let sample = [bad, good.clone()].concat();
        let res = sanitize_length_prefixed(CodecId::Hevc, 4, &sample).unwrap();
        assert_eq!(res.as_ref(), good.as_slice());

        // Only an incomplete HEVC header -> None.
        let only_bad = lp4(&[0x4e]);
        assert!(sanitize_length_prefixed(CodecId::Hevc, 4, &only_bad).is_none());
    }

    #[test]
    fn bogus_leading_h264_idr_before_real_idr_is_dropped() {
        // Bogus IDR: header 0x65 followed by 0x00 (unterminated Exp-Golomb).
        let bogus = lp4(&[0x65, 0x00]);
        // Real IDR: first_mb=0 (1), slice_type=7 (0001000), pps_id=0 (1) -> 0b1000_1000, 0b1...
        let real = lp4(&[0x65, 0x88, 0x84, 0x21]);
        let sample = [bogus, real.clone()].concat();
        let res = sanitize_length_prefixed(CodecId::H264, 4, &sample).unwrap();
        assert_eq!(res.as_ref(), real.as_slice());
    }
}

// SPDX-License-Identifier: MPL-2.0
//! Video access-unit splitting (H.264 / HEVC Annex B), keyframe detection,
//! extradata extraction, and MPEG-1/2 video header parsing.
//!
//! Implements rules TS-D23 through TS-D27 (TS-B23..TS-B27).

use std::collections::VecDeque;

use huitzil_core::{CodecId, FieldOrder};

/// A completed video access unit emitted by [`AnnexBSplitter`].
#[derive(Debug)]
pub(crate) struct VideoAu {
    pub(crate) data: super::Payload,
    pub(crate) pts: Option<i64>,
    pub(crate) dts: Option<i64>,
    pub(crate) pos: u64,
    pub(crate) keyframe: bool,
    #[allow(dead_code)]
    pub(crate) corrupt: bool,
}

/// `start` and `end` count from the first byte pushed, so dropping data leaves them alone.
#[derive(Debug, Clone)]
struct PesSpan {
    start: usize,
    end: usize,
    pts: Option<i64>,
    dts: Option<i64>,
    pos: u64,
    corrupt: bool,
    consumed: bool,
}

/// Annex B access-unit splitter for H.264 and HEVC (TS-D23, TS-D24).
#[derive(Debug)]
pub(crate) struct AnnexBSplitter {
    is_hevc: bool,
    max_leading_garbage: usize,
    buf: super::AssemblyBuffer,
    spans: VecDeque<PesSpan>,
    /// Bytes already dropped from the front of `buf`.
    dropped: usize,
    /// Next byte offset in `buf` to scan for `00 00 01`.
    scan_pos: usize,
    seen_first_sc: bool,
    has_vcl: bool,
    keyframe: bool,
    recovery: bool,
    sei_start: Option<usize>,
    au_pts: Option<i64>,
    au_dts: Option<i64>,
    au_pos: u64,
    au_corrupt: bool,
    au_meta_set: bool,
}

impl AnnexBSplitter {
    pub(crate) fn new(is_hevc: bool, max_leading_garbage: usize) -> Self {
        Self {
            is_hevc,
            max_leading_garbage,
            buf: super::AssemblyBuffer::default(),
            spans: VecDeque::new(),
            dropped: 0,
            scan_pos: 0,
            seen_first_sc: false,
            has_vcl: false,
            keyframe: false,
            recovery: false,
            sei_start: None,
            au_pts: None,
            au_dts: None,
            au_pos: 0,
            au_corrupt: false,
            au_meta_set: false,
        }
    }

    pub(crate) fn reset(&mut self) {
        self.buf.clear();
        self.spans.clear();
        self.dropped = 0;
        self.scan_pos = 0;
        self.seen_first_sc = false;
        self.has_vcl = false;
        self.keyframe = false;
        self.recovery = false;
        self.sei_start = None;
        self.au_pts = None;
        self.au_dts = None;
        self.au_pos = 0;
        self.au_corrupt = false;
        self.au_meta_set = false;
    }

    pub(crate) fn buffered_bytes(&self) -> usize {
        self.buf.len()
    }

    /// Pushes a PES payload into the splitter and returns any completed access units.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn push_into(
        &mut self,
        allocator: &mut impl huitzil_core::Allocator,
        payload: &[u8],
        pts: Option<i64>,
        dts: Option<i64>,
        pos: u64,
        corrupt: bool,
        out: &mut Vec<VideoAu>,
    ) {
        if payload.is_empty() {
            return;
        }
        let start = self.dropped + self.buf.len();
        let end = start.saturating_add(payload.len());
        self.spans.push_back(PesSpan {
            start,
            end,
            pts,
            dts,
            pos,
            corrupt,
            consumed: false,
        });

        self.buf.extend_from_slice(payload);
        self.process(allocator, out);

        // Cap leading garbage before the first start code (TS-D23 / TS-B23).
        if !self.seen_first_sc && self.buf.len() > self.max_leading_garbage {
            let drop_n = self.buf.len() - self.max_leading_garbage;
            self.drain_prefix(drop_n);
        }
    }

    #[cfg(test)]
    pub(crate) fn push(
        &mut self,
        allocator: &mut impl huitzil_core::Allocator,
        payload: &[u8],
        pts: Option<i64>,
        dts: Option<i64>,
        pos: u64,
        corrupt: bool,
    ) -> Vec<VideoAu> {
        let mut out = Vec::new();
        self.push_into(allocator, payload, pts, dts, pos, corrupt, &mut out);
        out
    }

    /// Flushes any remaining buffered access unit at EOF (TS-D18, TS-D23).
    pub(crate) fn flush(
        &mut self,
        allocator: &mut impl huitzil_core::Allocator,
    ) -> Option<VideoAu> {
        if self.buf.is_empty() {
            return None;
        }
        let data = super::Payload::copy(allocator, &self.buf);
        let corrupt = self.au_corrupt || self.spans.iter().any(|s| s.corrupt);
        let pos = if self.au_meta_set {
            self.au_pos
        } else {
            self.spans.front().map_or(0, |s| s.pos)
        };
        let pts = if self.au_meta_set { self.au_pts } else { None };
        let dts = if self.au_meta_set { self.au_dts } else { None };
        let keyframe = if self.is_hevc {
            is_hevc_keyframe(&self.buf)
        } else {
            is_h264_keyframe(&self.buf)
        };
        self.reset();
        Some(VideoAu {
            data,
            pts,
            dts,
            pos,
            keyframe,
            corrupt,
        })
    }

    fn process(&mut self, allocator: &mut impl huitzil_core::Allocator, out: &mut Vec<VideoAu>) {
        loop {
            let Some(sc_pos) = find_start_code(&self.buf, self.scan_pos) else {
                // Keep last 2 bytes in case `00 00` straddles the next PES.
                self.scan_pos = self.buf.len().saturating_sub(2);
                break;
            };

            // Determine whether we have enough bytes to inspect the NAL header & first-slice bit.
            let min_needed = if self.is_hevc { sc_pos + 6 } else { sc_pos + 4 };
            if min_needed > self.buf.len() {
                self.scan_pos = sc_pos;
                break;
            }

            let actual_sc_start = if sc_pos > 0 && self.buf[sc_pos - 1] == 0x00 {
                sc_pos - 1
            } else {
                sc_pos
            };

            let (is_first_slice_vcl, is_boundary_non_vcl, deciding_idx) = if self.is_hevc {
                let b0 = self.buf[sc_pos + 3];
                let b1 = self.buf[sc_pos + 4];
                let b2 = self.buf[sc_pos + 5];
                let nal_type = (b0 >> 1) & 0x3F;
                let nuh_layer_id = ((b0 & 0x01) << 5) | (b1 >> 3);
                let is_vcl = nuh_layer_id == 0 && (nal_type <= 9 || (16..=21).contains(&nal_type));
                let first_slice = is_vcl && (b2 & 0x80) != 0;
                let boundary = nuh_layer_id == 0
                    && ((32..=37).contains(&nal_type)
                        || nal_type == 39
                        || (41..=44).contains(&nal_type)
                        || (48..=55).contains(&nal_type));
                (first_slice, boundary, sc_pos + 5)
            } else {
                let nal_hdr = self.buf[sc_pos + 3];
                let nal_type = nal_hdr & 0x1F;
                let is_vcl = matches!(nal_type, 1 | 2 | 5);
                if is_vcl && sc_pos + 4 >= self.buf.len() {
                    // Need the byte after NAL header to check first_mb_in_slice == 0.
                    self.scan_pos = sc_pos;
                    break;
                }
                let first_slice = is_vcl && (self.buf[sc_pos + 4] & 0x80) != 0;
                let boundary = matches!(nal_type, 6..=9);
                (first_slice, boundary, sc_pos + 3)
            };

            // SEI is the only keyframe signal needing more than the NAL header.
            if let Some(start) = self.sei_start.take()
                && let Some(rbsp) = self.buf.get(start..actual_sc_start)
            {
                self.recovery |= sei_has_recovery_point(rbsp);
            }
            let header = self.buf[sc_pos + 3];
            if !self.seen_first_sc {
                self.seen_first_sc = true;
                self.assign_au_meta(actual_sc_start, deciding_idx);
                if is_first_slice_vcl {
                    self.has_vcl = true;
                }
                self.scan_pos = sc_pos + 3;
            } else if self.has_vcl && (is_first_slice_vcl || is_boundary_non_vcl) {
                // Emit completed AU `buf[..actual_sc_start]` (TS-D23 / TS-B23).
                let corrupt = self.au_corrupt || self.any_corrupt_in_range(0, actual_sc_start);
                let keyframe = self.keyframe;
                self.keyframe = false;
                self.recovery = false;
                let au_data = super::Payload::copy(allocator, &self.buf[..actual_sc_start]);
                self.buf.consume(actual_sc_start);
                out.push(VideoAu {
                    data: au_data,
                    pts: self.au_pts,
                    dts: self.au_dts,
                    pos: self.au_pos,
                    keyframe,
                    corrupt,
                });

                // Drain emitted bytes and shift indices.
                let new_deciding = deciding_idx - actual_sc_start;
                let new_sc_pos = sc_pos - actual_sc_start;
                self.drop_spans(actual_sc_start);

                // Reset AU state for the new AU starting at 0.
                self.has_vcl = is_first_slice_vcl;
                self.au_corrupt = false;
                self.au_meta_set = false;
                self.assign_au_meta(0, new_deciding);
                self.scan_pos = new_sc_pos + 3;
            } else {
                if is_first_slice_vcl {
                    self.has_vcl = true;
                }
                self.scan_pos = sc_pos + 3;
            }
            if self.is_hevc {
                self.keyframe |= (16..=23).contains(&((header >> 1) & 63));
            } else {
                match header & 31 {
                    5 => self.keyframe = true,
                    1 | 2 => self.keyframe |= self.recovery,
                    6 if !self.keyframe && !self.recovery => {
                        self.sei_start = Some(self.scan_pos + 1)
                    }
                    _ => {}
                }
            }
        }
    }

    /// Assigns `(pts, dts, pos)` to the current AU per TS-D24 / TS-B24 and Engine Decision 1.
    fn assign_au_meta(&mut self, actual_sc_start: usize, deciding_idx: usize) {
        self.au_meta_set = true;
        let actual_sc_start = self.dropped + actual_sc_start;
        let deciding_idx = self.dropped + deciding_idx;
        for span in &mut self.spans {
            if deciding_idx >= span.start && deciding_idx < span.end {
                let straddled = actual_sc_start < span.start;
                if straddled {
                    // Start code straddled from previous PES: inherit without consuming.
                    self.au_pts = span.pts;
                    self.au_dts = span.dts;
                    self.au_pos = span.pos;
                } else if !span.consumed {
                    span.consumed = true;
                    self.au_pts = span.pts;
                    self.au_dts = span.dts;
                    self.au_pos = span.pos;
                } else {
                    // Subsequent AU in same PES: NOPTS; pos = transport-unit offset (Decision 1).
                    self.au_pts = None;
                    self.au_dts = None;
                    self.au_pos = span.pos;
                }
                self.au_corrupt |= span.corrupt;
                return;
            }
        }
        self.au_pts = None;
        self.au_dts = None;
        self.au_pos = self.spans.front().map_or(0, |s| s.pos);
    }

    fn any_corrupt_in_range(&self, start: usize, end: usize) -> bool {
        let (start, end) = (self.dropped + start, self.dropped + end);
        self.spans
            .iter()
            .any(|s| s.corrupt && s.start < end && s.end > start)
    }

    fn drain_prefix(&mut self, n: usize) {
        if n == 0 {
            return;
        }
        self.buf.consume(n);
        self.drop_spans(n);
    }

    fn drop_spans(&mut self, n: usize) {
        self.scan_pos = self.scan_pos.saturating_sub(n);
        self.dropped += n;
        while let Some(front) = self.spans.front() {
            super::count_steps(1);
            if front.end <= self.dropped {
                self.spans.pop_front();
            } else {
                break;
            }
        }
    }
}

/// Finds the index of `00 00 01` in `data` starting at `from`.
pub(crate) fn find_start_code(data: &[u8], from: usize) -> Option<usize> {
    let mut i = from.checked_add(2)?;
    while i < data.len() {
        let pos = i + memchr::memchr(1, &data[i..])?;
        if data[pos - 2] == 0 && data[pos - 1] == 0 {
            return Some(pos - 2);
        }
        i = pos + 1;
    }
    None
}

/// Iterates over Annex B NAL unit payloads `(nal_slice)` in `data`.
pub(super) fn iter_nals(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut next = find_start_code(data, 0);
    std::iter::from_fn(move || {
        while let Some(sc) = next {
            let nal_start = sc + 3;
            next = find_start_code(data, nal_start);
            let nal_end = match next {
                Some(n) => {
                    if n > nal_start && data[n - 1] == 0x00 {
                        n - 1
                    } else {
                        n
                    }
                }
                None => data.len(),
            };
            if nal_start < nal_end {
                return Some(&data[nal_start..nal_end]);
            }
        }
        None
    })
}

/// H.264 keyframe check (TS-D26 / TS-B26): IDR slice (type 5), or slice (type 1 or 2)
/// preceded within the same AU by an SEI (type 6) containing a recovery-point message (type 6).
pub(crate) fn is_h264_keyframe(au: &[u8]) -> bool {
    let mut saw_recovery_sei = false;
    for nal in iter_nals(au) {
        let nal_type = nal[0] & 0x1F;
        if nal_type == 5 {
            return true;
        }
        if nal_type == 6 && sei_has_recovery_point(&nal[1..]) {
            saw_recovery_sei = true;
        }
        if saw_recovery_sei && matches!(nal_type, 1 | 2) {
            return true;
        }
    }
    false
}

use crate::video_stream::unescape;
fn sei_has_recovery_point(rbsp_raw: &[u8]) -> bool {
    // Damaged video can hold megabytes here. Copy it only when there is an escape to remove.
    static ESCAPE: std::sync::LazyLock<memchr::memmem::Finder<'static>> =
        std::sync::LazyLock::new(|| memchr::memmem::Finder::new(&[0, 0, 3]));
    let unescaped;
    let rbsp = if ESCAPE.find(rbsp_raw).is_some() {
        unescaped = unescape(rbsp_raw);
        &unescaped
    } else {
        rbsp_raw
    };
    let mut pos = 0;
    while pos < rbsp.len() {
        if rbsp[pos] == 0x80 {
            break; // rbsp_trailing_bits
        }
        let mut payload_type: usize = 0;
        while pos < rbsp.len() && rbsp[pos] == 0xFF {
            payload_type += 255;
            pos += 1;
        }
        if pos >= rbsp.len() {
            break;
        }
        payload_type += usize::from(rbsp[pos]);
        pos += 1;

        let mut payload_size: usize = 0;
        while pos < rbsp.len() && rbsp[pos] == 0xFF {
            payload_size += 255;
            pos += 1;
        }
        if pos >= rbsp.len() {
            break;
        }
        payload_size += usize::from(rbsp[pos]);
        pos += 1;

        if payload_type == 6 {
            return true;
        }
        pos = pos.saturating_add(payload_size);
    }
    false
}

/// HEVC keyframe check (TS-D26 / TS-B26): any NAL unit with type in `16..=23` (IRAP).
pub(crate) fn is_hevc_keyframe(au: &[u8]) -> bool {
    for nal in iter_nals(au) {
        let nal_type = (nal[0] >> 1) & 0x3F;
        if (16..=23).contains(&nal_type) {
            return true;
        }
    }
    false
}

/// Extracts Annex B extradata (SPS/PPS for H.264; VPS/SPS/PPS for HEVC) from an AU (TS-D27 / TS-B27).
pub(crate) fn extract_annexb_extradata(codec: CodecId, au: &[u8]) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut has_sps = false;
    let mut has_pps = false;
    let mut has_vps = false;

    for nal in iter_nals(au) {
        match codec {
            CodecId::H264 => {
                let nt = nal[0] & 0x1F;
                if nt == 7 || nt == 8 {
                    if nt == 7 {
                        has_sps = true;
                    } else {
                        has_pps = true;
                    }
                    out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
                    out.extend_from_slice(nal);
                }
            }
            CodecId::Hevc => {
                let nt = (nal[0] >> 1) & 0x3F;
                if matches!(nt, 32..=34) {
                    if nt == 32 {
                        has_vps = true;
                    } else if nt == 33 {
                        has_sps = true;
                    } else {
                        has_pps = true;
                    }
                    out.extend_from_slice(&[0x00, 0x00, 0x00, 0x01]);
                    out.extend_from_slice(nal);
                }
            }
            _ => return None,
        }
    }

    match codec {
        CodecId::H264 if has_sps && has_pps => Some(out),
        CodecId::Hevc if has_vps && has_sps && has_pps => Some(out),
        _ => None,
    }
}

/// MPEG-1/2 Video keyframe check (TS-D26 / TS-B26): picture start code `00 00 01 00`
/// with `picture_coding_type == 1` (I-picture).
pub(crate) fn is_mpeg12_keyframe(data: &[u8]) -> bool {
    let mut pos = 0;
    while let Some(sc) = find_start_code(data, pos) {
        if sc + 6 <= data.len() && data[sc + 3] == 0x00 {
            let pic_type = (data[sc + 5] >> 3) & 0x07;
            if pic_type == 1 {
                return true;
            }
        }
        pos = sc + 3;
    }
    false
}

/// Parsed MPEG-1/2 sequence header info (TS-D25, TS-D27).
pub(crate) struct Mpeg12SeqInfo {
    pub(crate) extradata: Vec<u8>,
    pub(crate) width: u16,
    pub(crate) height: u16,
    pub(crate) field_order: Option<FieldOrder>,
    pub(crate) frame_rate: Option<huitzil_core::Rational>,
    pub(crate) frame_duration_90k: Option<i64>,
}

/// Extracts MPEG-1/2 sequence header (`00 00 01 B3`) and any immediately following
/// sequence/display extensions (`00 00 01 B5`) (TS-D27 / TS-B27).
pub(crate) fn parse_mpeg12_seq_header(data: &[u8]) -> Option<Mpeg12SeqInfo> {
    let mut pos = 0;
    while let Some(sc) = find_start_code(data, pos) {
        if sc + 8 <= data.len() && data[sc + 3] == 0xB3 {
            let width = ((u16::from(data[sc + 4])) << 4) | u16::from(data[sc + 5] >> 4);
            let height = ((u16::from(data[sc + 5] & 0x0F)) << 8) | u16::from(data[sc + 6]);
            let frc = data[sc + 7] & 0x0F;
            // TS-D38, H.262 sequence_header and sequence_extension.
            let rates = [
                (24000, 1001),
                (24, 1),
                (25, 1),
                (30000, 1001),
                (30, 1),
                (50, 1),
                (60000, 1001),
                (60, 1),
            ];
            let mut progressive = None;
            let mut factor = (1, 1);
            // Include following 00 00 01 B5 extensions up to next other start code.
            let mut end = data.len();
            let mut scan = sc + 4;
            while let Some(next_sc) = find_start_code(data, scan) {
                if next_sc + 4 <= data.len() && data[next_sc + 3] == 0xB5 {
                    scan = next_sc + 4;
                    if let Some(ext) = data.get(scan..scan + 6)
                        && ext[0] >> 4 == 1
                    {
                        progressive = Some(ext[1] & 8 != 0);
                        factor = (1 + u32::from((ext[5] >> 5) & 3), 1 + u32::from(ext[5] & 31));
                    }
                    continue;
                }
                end = next_sc;
                break;
            }
            let frame_rate = rates
                .get(usize::from(frc).wrapping_sub(1))
                .and_then(|&(n, d)| crate::reduced_rate(n * factor.0, (d * factor.1).into()));
            let frame_duration_90k = frame_rate
                .map(|r| (90000 * i64::from(r.den) + i64::from(r.num) / 2) / i64::from(r.num));
            return Some(Mpeg12SeqInfo {
                field_order: match progressive {
                    Some(true) => Some(FieldOrder::Progressive),
                    Some(false) => {
                        Some(picture_order(&data[end..]).unwrap_or(FieldOrder::Interlaced))
                    }
                    None => None,
                },
                frame_rate,
                extradata: data[sc..end].to_vec(),
                width,
                height,
                frame_duration_90k,
            });
        }
        pos = sc + 3;
    }
    None
}

#[test]
fn sequence_rate() {
    let data = [
        0, 0, 1, 0xb3, 1, 1, 1, 3, 0, 0, 1, 0xb5, 0x10, 8, 0, 1, 0, 0x20,
    ];
    assert_eq!(
        parse_mpeg12_seq_header(&data).unwrap().frame_rate,
        Some(huitzil_core::Rational::new(50, 1))
    );
    assert!(parse_mpeg12_seq_header(&data[..7]).is_none());
}

// TS-D41. In a field picture picture_structure identifies the field directly.
pub(super) fn picture_order(data: &[u8]) -> Option<FieldOrder> {
    let mut pos = 0;
    while let Some(sc) = find_start_code(data, pos) {
        pos = sc + 4;
        if data.get(sc + 3) == Some(&0xb5) && data.get(pos)? >> 4 == 8 {
            let ext = data.get(pos..pos + 5)?;
            return match ext[2] & 3 {
                1 => Some(FieldOrder::TopFirst),
                2 => Some(FieldOrder::BottomFirst),
                3 if ext[4] & 128 != 0 => Some(FieldOrder::Progressive),
                3 if ext[3] & 128 != 0 => Some(FieldOrder::TopFirst),
                3 => Some(FieldOrder::BottomFirst),
                _ => None,
            };
        }
    }
    None
}

#[test]
fn mpeg_fields() {
    let mut pic = [0, 0, 1, 0xb5, 0x80, 0, 3, 128, 0];
    assert_eq!(picture_order(&pic), Some(FieldOrder::TopFirst));
    pic[7] = 0;
    assert_eq!(picture_order(&pic), Some(FieldOrder::BottomFirst));
    pic[8] = 128;
    assert_eq!(picture_order(&pic), Some(FieldOrder::Progressive));
    assert_eq!(picture_order(&pic[..8]), None);
}

#[test]
fn start_code_matches_windows() {
    let mut state = 0x51ce_1234_u32;
    for len in 0..=512 {
        let mut data = vec![0; len];
        for byte in &mut data {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            *byte = match state % 8 {
                0..=2 => 0,
                3..=4 => 1,
                _ => state as u8,
            };
        }
        for from in 0..=len + 1 {
            let expected = data
                .get(from..)
                .and_then(|rest| rest.windows(3).position(|w| w == [0, 0, 1]))
                .map(|pos| from + pos);
            assert_eq!(find_start_code(&data, from), expected, "{len}, {from}");
        }
    }
}

#[test]
fn start_code_word_boundaries() {
    for pos in 0..32 {
        let mut bytes = [1; 40];
        bytes[pos..pos + 3].copy_from_slice(&[0, 0, 1]);
        for from in 0..=40 {
            assert_eq!(find_start_code(&bytes, from), (from <= pos).then_some(pos));
        }
    }
    assert_eq!(find_start_code(&[], usize::MAX), None);
}

#[test]
fn keyframe_signals_across_pes_boundaries() {
    for (hevc, bytes) in [
        (
            false,
            &[
                0, 0, 1, 6, 6, 0, 0x80, 0, 0, 1, 1, 128, 0, 0, 0, 1, 9, 16, 0, 0, 1, 1, 128,
            ][..],
        ),
        (
            true,
            &[
                0, 0, 1, 38, 1, 128, 0, 0, 0, 1, 70, 1, 16, 0, 0, 1, 2, 1, 128,
            ][..],
        ),
    ] {
        for split in 0..=bytes.len() {
            let mut parser = AnnexBSplitter::new(hevc, 1024);
            let mut units = parser.push(
                &mut huitzil_core::HeapAllocator,
                &bytes[..split],
                None,
                None,
                0,
                false,
            );
            units.extend(parser.push(
                &mut huitzil_core::HeapAllocator,
                &bytes[split..],
                None,
                None,
                1,
                false,
            ));
            units.extend(parser.flush(&mut huitzil_core::HeapAllocator));
            assert_eq!(units.len(), 2);
            assert!(units[0].keyframe);
            assert!(!units[1].keyframe);
            assert_eq!(
                [
                    units[0].data.buffer.as_ref().expect("allocated").as_slice(),
                    units[1].data.buffer.as_ref().expect("allocated").as_slice()
                ]
                .concat(),
                bytes
            );
        }
    }
}

#[test]
fn corrupt_au_spans_compaction_and_split_start_code() {
    let mut parser = AnnexBSplitter::new(false, 1024);
    let mut alloc = huitzil_core::HeapAllocator;
    let first = [0, 0, 1, 5, 128, 42, 42, 42, 42];
    let second = [0, 0, 1, 1, 128, 7];
    let third = [0, 0, 1, 1, 128];
    assert!(
        parser
            .push(&mut alloc, &first, Some(1), None, 10, false)
            .is_empty()
    );
    let units = parser.push(&mut alloc, &second[..5], Some(2), None, 20, true);
    assert_eq!(units.len(), 1);
    assert!(!units[0].corrupt);
    assert_eq!(parser.buf.start, first.len());
    assert!(
        parser
            .push(&mut alloc, &[7, 0, 0], None, None, 30, false)
            .is_empty()
    );
    assert_eq!(parser.buf.start, 0);
    let units = parser.push(&mut alloc, &third[2..], Some(3), None, 40, false);
    assert_eq!(units.len(), 1);
    assert!(units[0].corrupt);
    assert_eq!((units[0].pts, units[0].pos), (Some(2), 20));
    assert_eq!(units[0].data.buffer.as_deref().expect("allocated"), second);
    let last = parser.flush(&mut alloc).expect("last AU");
    assert!(!last.corrupt);
    assert_eq!((last.pts, last.pos), (Some(3), 40));
    assert_eq!(last.data.buffer.as_deref().expect("allocated"), third);
}

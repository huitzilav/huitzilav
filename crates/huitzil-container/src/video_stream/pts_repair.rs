// SPDX-License-Identifier: MPL-2.0
//! Fail-closed PTS repair for MP4 tracks missing `ctts` (`PTS == DTS`) and Matroska tracks
//! whose presentation slots were written in coding order rather than display order.
//!
//! Rebuilds display-order presentation timestamps from H.264 / HEVC slice-header Picture Order
//! Count (POC) LSB values, assigning the stream's own sorted timestamp slots by display rank
//! inside each IDR-bounded GOP.
use crate::bits::BitReader;
use huitzil_core::{CodecId, NalFormat, Packet};
use std::collections::VecDeque;

/// Minimum SPS parameters needed to parse `pic_order_cnt_lsb` from slice headers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PocConfig {
    H264 {
        frame_num_bits: u8,
        poc_lsb_bits: u8,
        frame_mbs_only: bool,
        separate_colour_plane: bool,
    },
    Hevc {
        poc_lsb_bits: u8,
        dependent_slice_segments_enabled: bool,
        num_extra_slice_header_bits: u8,
        output_flag_present: bool,
    },
}

/// Parsed POC metadata for one coded access unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SamplePoc {
    pub poc_lsb: u32,
    pub is_idr: bool,
    /// Whether the picture has a B slice. For HEVC only the first slice is looked at.
    pub has_b_slice: bool,
}

/// One sample in coding order passed to [`repair_coding_order_pts`].
#[derive(Debug, Clone, Copy)]
pub struct PtsSample<'a> {
    pub pts: i64,
    pub data: &'a [u8],
}

impl PocConfig {
    /// Extracts POC parsing parameters from an `avcC` (H.264) or `hvcC` (HEVC) record.
    ///
    /// Returns `None` if the config is unsupported (e.g. H.264 `pic_order_cnt_type != 0`) and, MP4-D56,
    /// if the header says that no picture is ever shown out of coding order: nothing to repair then,
    /// and no reason to hold pictures back.
    #[must_use]
    pub fn from_extradata(codec: CodecId, extradata: &[u8]) -> Option<Self> {
        match codec {
            CodecId::H264 => {
                let sps = first_avcc_sps(extradata)?;
                Self::from_h264_sps(sps)
            }
            CodecId::Hevc => {
                let sps = first_hvcc_nal(extradata, 33)?;
                let pps = first_hvcc_nal(extradata, 34);
                Self::from_hevc_sps_pps(sps, pps)
            }
            _ => None,
        }
    }

    /// Parses H.264 SPS NAL (including 1-byte NAL header) for `pic_order_cnt_type == 0`.
    #[must_use]
    pub fn from_h264_sps(sps_nal: &[u8]) -> Option<Self> {
        let rbsp = super::unescape(sps_nal.get(1..)?);
        let mut b = BitReader::new(&rbsp);
        let profile_idc = b.read_bits(8)?;
        b.skip(16)?; // constraint flags + level_idc
        let _sps_id = b.ue()?;
        let mut separate_colour_plane = false;
        if matches!(
            profile_idc,
            100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
        ) {
            let chroma_format_idc = b.ue()?;
            if chroma_format_idc == 3 {
                separate_colour_plane = b.flag()?;
            }
            let _bit_depth_luma = b.ue()?;
            let _bit_depth_chroma = b.ue()?;
            b.skip(1)?; // qpprime_y_zero_transform_bypass_flag
            if b.flag()? {
                super::skip_scaling_lists(&mut b, chroma_format_idc)?;
            }
        }
        let log2_max_frame_num_minus4 = b.ue()?;
        if log2_max_frame_num_minus4 > 12 {
            return None;
        }
        let poc_type = b.ue()?;
        if poc_type != 0 {
            return None;
        }
        let log2_max_poc_lsb_minus4 = b.ue()?;
        if log2_max_poc_lsb_minus4 > 12 {
            return None;
        }
        let _max_num_ref_frames = b.ue()?;
        b.skip(1)?; // gaps_in_frame_num_value_allowed_flag
        let _pic_width_in_mbs_minus1 = b.ue()?;
        let _pic_height_in_map_units_minus1 = b.ue()?;
        let frame_mbs_only = b.flag()?;
        if h264_reorder_frames(&mut b, frame_mbs_only) == Some(0) {
            return None;
        }
        Some(Self::H264 {
            frame_num_bits: (log2_max_frame_num_minus4 + 4) as u8,
            poc_lsb_bits: (log2_max_poc_lsb_minus4 + 4) as u8,
            frame_mbs_only,
            separate_colour_plane,
        })
    }

    /// Parses HEVC SPS NAL (including 2-byte NAL header) and optional PPS NAL.
    #[must_use]
    pub fn from_hevc_sps_pps(sps_nal: &[u8], pps_nal: Option<&[u8]>) -> Option<Self> {
        let rbsp = super::unescape(sps_nal.get(2..)?);
        let mut b = BitReader::new(&rbsp);
        b.skip(4)?; // sps_video_parameter_set_id
        let max_sub_layers_minus1 = b.read_bits(3)?;
        b.skip(1)?; // sps_temporal_id_nesting_flag
        skip_hevc_profile_tier_level(&mut b, max_sub_layers_minus1)?;
        let _sps_id = b.ue()?;
        let chroma_format_idc = b.ue()?;
        if chroma_format_idc == 3 {
            b.skip(1)?; // separate_colour_plane_flag
        }
        let _pic_w = b.ue()?;
        let _pic_h = b.ue()?;
        if b.flag()? {
            // conformance_window_flag
            for _ in 0..4 {
                let _ = b.ue()?;
            }
        }
        let _bit_depth_luma = b.ue()?;
        let _bit_depth_chroma = b.ue()?;
        let log2_max_poc_lsb_minus4 = b.ue()?;
        if log2_max_poc_lsb_minus4 > 12 {
            return None;
        }
        // The last entry is the one for the whole stream.
        let first = if b.flag()? { 0 } else { max_sub_layers_minus1 };
        let mut max_num_reorder_pics = 0;
        for _ in first..=max_sub_layers_minus1 {
            let _max_dec_pic_buffering_minus1 = b.ue()?;
            max_num_reorder_pics = b.ue()?;
            let _max_latency_increase_plus1 = b.ue()?;
        }
        if max_num_reorder_pics == 0 {
            return None;
        }
        let (dependent_slice_segments_enabled, output_flag_present, num_extra_slice_header_bits) =
            if let Some(pps) = pps_nal {
                parse_hevc_pps_slice_flags(pps)?
            } else {
                (false, false, 0)
            };
        Some(Self::Hevc {
            poc_lsb_bits: (log2_max_poc_lsb_minus4 + 4) as u8,
            dependent_slice_segments_enabled,
            num_extra_slice_header_bits,
            output_flag_present,
        })
    }

    /// Extracts `SamplePoc` from the first slice NAL of an access unit. An H.264 picture may
    /// have its B slices behind that one.
    #[must_use]
    pub fn parse_sample_poc(
        self,
        nal_format: Option<NalFormat>,
        sample: &[u8],
    ) -> Option<SamplePoc> {
        let mut found: Option<SamplePoc> = None;
        super::visit_nals(nal_format, sample, |nal| match &mut found {
            None => found = self.parse_nal_poc(nal),
            Some(poc) if !poc.has_b_slice && matches!(self, Self::H264 { .. }) => {
                poc.has_b_slice = is_h264_b_slice(nal);
            }
            Some(_) => {}
        });
        found
    }

    fn parse_nal_poc(self, nal: &[u8]) -> Option<SamplePoc> {
        match self {
            Self::H264 {
                frame_num_bits,
                poc_lsb_bits,
                frame_mbs_only,
                separate_colour_plane,
            } => {
                let &h = nal.first()?;
                let nal_type = h & 0x1f;
                if !matches!(nal_type, 1 | 5) {
                    return None;
                }
                let mut rbsp = [0u8; 32];
                let rbsp_len = super::unescape_into(&nal[1..], &mut rbsp);
                let mut b = BitReader::new(&rbsp[..rbsp_len]);
                let _first_mb = b.ue()?;
                let slice_type = b.ue()?;
                if slice_type > 9 {
                    return None;
                }
                let _pps_id = b.ue()?;
                if separate_colour_plane {
                    b.skip(2)?;
                }
                let _frame_num = b.read_bits(usize::from(frame_num_bits))?;
                if !frame_mbs_only && b.flag()? {
                    // field_pic_flag -> bottom_field_flag
                    b.skip(1)?;
                }
                let is_idr = nal_type == 5;
                if is_idr {
                    let _idr_pic_id = b.ue()?;
                }
                let poc_lsb = b.read_bits(usize::from(poc_lsb_bits))?;
                Some(SamplePoc {
                    poc_lsb,
                    is_idr,
                    has_b_slice: slice_type % 5 == 1,
                })
            }
            Self::Hevc {
                poc_lsb_bits,
                dependent_slice_segments_enabled: _,
                num_extra_slice_header_bits,
                output_flag_present,
            } => {
                if nal.len() < 3 {
                    return None;
                }
                let nal_type = (nal[0] >> 1) & 63;
                if nal_type > 21 {
                    return None;
                }
                if matches!(nal_type, 19 | 20) {
                    return Some(SamplePoc {
                        poc_lsb: 0,
                        is_idr: true,
                        has_b_slice: false,
                    });
                }
                let mut rbsp = [0u8; 32];
                let rbsp_len = super::unescape_into(&nal[2..], &mut rbsp);
                let mut b = BitReader::new(&rbsp[..rbsp_len]);
                if !b.flag()? {
                    return None;
                }
                if (16..=23).contains(&nal_type) {
                    b.skip(1)?; // no_output_of_prior_pics_flag
                }
                let _pps_id = b.ue()?;
                if num_extra_slice_header_bits > 0 {
                    b.skip(usize::from(num_extra_slice_header_bits))?;
                }
                let slice_type = b.ue()?;
                if slice_type > 2 {
                    return None;
                }
                if output_flag_present {
                    b.skip(1)?; // pic_output_flag
                }
                let poc_lsb = b.read_bits(usize::from(poc_lsb_bits))?;
                Some(SamplePoc {
                    poc_lsb,
                    is_idr: false,
                    has_b_slice: slice_type == 0,
                })
            }
        }
    }

    fn poc_lsb_bits(self) -> u8 {
        match self {
            Self::H264 { poc_lsb_bits, .. } | Self::Hevc { poc_lsb_bits, .. } => poc_lsb_bits,
        }
    }
}

/// Repairs coding-order presentation timestamps using slice-header POC display rank.
///
/// Fail-closed: returns `None` if:
/// - fewer than 2 samples are given,
/// - input timestamps already reorder (`pts[i] < pts[i - 1]`),
/// - any sample fails POC parsing, or
/// - POC never reorders inside any GOP, or
/// - no picture has a B slice (MP4-D56): P pictures are shown in coding order, so a drop of the
///   POC only says that two parts were joined there.
#[must_use]
pub fn repair_coding_order_pts(
    cfg: PocConfig,
    nal_format: Option<NalFormat>,
    samples: &[PtsSample<'_>],
) -> Option<Vec<i64>> {
    if samples.len() < 2 {
        return None;
    }
    // If input PTS already reorders, composition offsets are already present.
    if samples.windows(2).any(|w| w[1].pts < w[0].pts) {
        return None;
    }

    let max_poc_lsb = 1i64 << cfg.poc_lsb_bits();
    let half_poc_lsb = max_poc_lsb / 2;

    let mut parsed = Vec::with_capacity(samples.len());
    let mut prev_msb = 0i64;
    let mut prev_lsb = 0i64;
    let mut any_reordered = false;
    let mut any_b_slice = false;
    let mut prev_unwrapped: Option<i64> = None;

    for s in samples {
        let sp = cfg.parse_sample_poc(nal_format, s.data)?;
        any_b_slice |= sp.has_b_slice;
        let lsb = i64::from(sp.poc_lsb);
        let unwrapped = if sp.is_idr {
            prev_msb = 0;
            prev_lsb = lsb;
            prev_unwrapped = Some(lsb);
            lsb
        } else {
            let msb = if lsb < prev_lsb && (prev_lsb - lsb) >= half_poc_lsb {
                prev_msb + max_poc_lsb
            } else if lsb > prev_lsb && (lsb - prev_lsb) > half_poc_lsb {
                prev_msb - max_poc_lsb
            } else {
                prev_msb
            };
            let poc = msb + lsb;
            if prev_unwrapped.is_some_and(|p| poc < p) {
                any_reordered = true;
            }
            prev_msb = msb;
            prev_lsb = lsb;
            prev_unwrapped = Some(poc);
            poc
        };
        parsed.push((unwrapped, sp.is_idr));
    }

    if !any_reordered || !any_b_slice {
        return None;
    }

    let mut repaired = vec![0i64; samples.len()];
    let mut gop_start = 0usize;
    while gop_start < samples.len() {
        let mut gop_end = gop_start + 1;
        while gop_end < samples.len() && !parsed[gop_end].1 {
            gop_end += 1;
        }
        let mut slots: Vec<i64> = samples[gop_start..gop_end].iter().map(|s| s.pts).collect();
        slots.sort_unstable();
        let mut order: Vec<usize> = (gop_start..gop_end).collect();
        order.sort_by_key(|&i| (parsed[i].0, i));
        for (rank, &idx) in order.iter().enumerate() {
            repaired[idx] = slots[rank];
        }
        gop_start = gop_end;
    }

    Some(repaired)
}

/// Streaming, fail-closed GOP-window PTS repairer for a single H.264/HEVC track missing `ctts`.
///
/// Buffers up to `MAX_WINDOW` frames (16, the H.264/HEVC DPB reorder limit), flushes on every
/// IDR boundary or at the last anchor boundary when full, and passes timestamps through untouched
/// if no POC reordering is detected, no picture has a B slice or any slice header fails to parse.
pub struct PtsRepairer {
    cfg: PocConfig,
    nal_format: Option<NalFormat>,
    pending: Vec<(Packet, i64)>,
    ready: VecDeque<Packet>,
    prev_msb: i64,
    prev_lsb: i64,
    repaired_count: u64,
    disabled: bool,
}

impl PtsRepairer {
    const MAX_WINDOW: usize = 16;

    /// Creates a new streaming repairer for a track with the given `PocConfig`.
    #[must_use]
    pub fn new(cfg: PocConfig, nal_format: Option<NalFormat>) -> Self {
        Self {
            cfg,
            nal_format,
            pending: Vec::new(),
            ready: VecDeque::new(),
            prev_msb: 0,
            prev_lsb: 0,
            repaired_count: 0,
            disabled: false,
        }
    }

    /// Number of packets whose PTS was actually changed by POC repair.
    #[must_use]
    pub fn repaired_count(&self) -> u64 {
        self.repaired_count
    }

    /// Resets buffered state (call on seek).
    pub fn reset(&mut self) {
        self.pending.clear();
        self.ready.clear();
        self.prev_msb = 0;
        self.prev_lsb = 0;
    }

    /// The packet that [`Self::pop_ready`] would return.
    #[must_use]
    pub fn peek_ready(&self) -> Option<&Packet> {
        self.ready.front()
    }

    /// Returns the next repaired (or pass-through) packet if one is ready.
    pub fn pop_ready(&mut self) -> Option<Packet> {
        self.ready.pop_front()
    }

    /// Pushes one decode-order packet into the repairer.
    pub fn push(&mut self, pkt: Packet) {
        if self.disabled {
            self.ready.push_back(pkt);
            return;
        }
        let Some(sp) = self
            .cfg
            .parse_sample_poc(self.nal_format, pkt.data.as_slice())
        else {
            self.fail_closed(pkt);
            return;
        };
        if pkt.pts.is_none() {
            self.fail_closed(pkt);
            return;
        }
        if sp.is_idr && !self.pending.is_empty() {
            self.flush_prefix(self.pending.len());
        }
        let max_poc_lsb = 1i64 << self.cfg.poc_lsb_bits();
        let half_poc_lsb = max_poc_lsb / 2;
        let lsb = i64::from(sp.poc_lsb);
        let unwrapped = if sp.is_idr {
            self.prev_msb = 0;
            self.prev_lsb = lsb;
            lsb
        } else {
            let msb = if lsb < self.prev_lsb && (self.prev_lsb - lsb) >= half_poc_lsb {
                self.prev_msb + max_poc_lsb
            } else if lsb > self.prev_lsb && (lsb - self.prev_lsb) > half_poc_lsb {
                self.prev_msb - max_poc_lsb
            } else {
                self.prev_msb
            };
            self.prev_msb = msb;
            self.prev_lsb = lsb;
            msb + lsb
        };

        self.pending.push((pkt, unwrapped));
        if self.pending.len() >= Self::MAX_WINDOW {
            let cut = self.anchor_split_index();
            self.flush_prefix(cut);
        }
    }

    /// Flushes all remaining buffered packets at end-of-stream.
    pub fn finish(&mut self) {
        if !self.pending.is_empty() {
            self.flush_prefix(self.pending.len());
        }
    }

    fn fail_closed(&mut self, pkt: Packet) {
        self.disabled = true;
        for (p, _) in self.pending.drain(..) {
            self.ready.push_back(p);
        }
        self.ready.push_back(pkt);
    }

    /// Finds the last picture that set a new maximum POC: the B pictures in front of it may still
    /// come. Without one the whole window goes, so that never more than `MAX_WINDOW` are held.
    fn anchor_split_index(&self) -> usize {
        let mut max_poc = self.pending[0].1;
        let mut last_new_max = 0usize;
        for (i, &(_, poc)) in self.pending.iter().enumerate().skip(1) {
            if poc > max_poc {
                max_poc = poc;
                last_new_max = i;
            }
        }
        if last_new_max > 0 {
            last_new_max
        } else {
            self.pending.len()
        }
    }

    fn flush_prefix(&mut self, count: usize) {
        if count == 0 {
            return;
        }
        let n = count.min(self.pending.len());
        if n >= 2 {
            let samples: Vec<PtsSample<'_>> = self.pending[..n]
                .iter()
                .map(|(p, _)| PtsSample {
                    pts: p.pts.unwrap_or(0),
                    data: p.data.as_slice(),
                })
                .collect();
            if let Some(repaired) = repair_coding_order_pts(self.cfg, self.nal_format, &samples) {
                for ((p, _), new_pts) in self.pending[..n].iter_mut().zip(repaired) {
                    if p.pts != Some(new_pts) {
                        self.repaired_count += 1;
                    }
                    p.pts = Some(new_pts);
                }
            }
        }
        for (p, _) in self.pending.drain(..n) {
            self.ready.push_back(p);
        }
    }
}

/// H.264 E.1.1 `max_num_reorder_frames`, read on from behind `frame_mbs_only_flag`. `None` if the header doesn't say.
fn h264_reorder_frames(b: &mut BitReader<'_>, frame_mbs_only: bool) -> Option<u32> {
    b.skip(if frame_mbs_only { 1 } else { 2 })?; // mb_adaptive_frame_field, direct_8x8_inference
    if b.flag()? {
        for _ in 0..4 {
            b.ue()?; // frame cropping
        }
    }
    if !b.clone().flag()? {
        return None;
    }
    // Both leave the reader behind their fields, whatever they find there.
    let _rate = super::vui(b, false, &mut super::Vui::default(), &[]);
    let _delay = super::pic_struct_delay(b);
    if !b.flag()? {
        return None;
    }
    b.skip(1)?; // motion_vectors_over_pic_boundaries_flag
    for _ in 0..4 {
        b.ue()?; // sizes and motion vector lengths
    }
    b.ue()
}

fn first_avcc_sps(extradata: &[u8]) -> Option<&[u8]> {
    // avcC: 5 header bytes, numOfSPS (low 5 bits), then 2-byte length + SPS NAL.
    let num_sps = *extradata.get(5)? & 0x1f;
    if num_sps == 0 {
        return None;
    }
    let len = usize::from(u16::from_be_bytes([*extradata.get(6)?, *extradata.get(7)?]));
    extradata.get(8..8 + len)
}

fn first_hvcc_nal(extradata: &[u8], wanted_type: u8) -> Option<&[u8]> {
    // hvcC: 22 header bytes, numOfArrays at byte 22.
    let num_arrays = *extradata.get(22)?;
    let mut pos = 23usize;
    for _ in 0..num_arrays {
        let nal_type = *extradata.get(pos)? & 0x3f;
        let num_nals = usize::from(u16::from_be_bytes([
            *extradata.get(pos + 1)?,
            *extradata.get(pos + 2)?,
        ]));
        pos += 3;
        for _ in 0..num_nals {
            let len = usize::from(u16::from_be_bytes([
                *extradata.get(pos)?,
                *extradata.get(pos + 1)?,
            ]));
            pos += 2;
            let nal = extradata.get(pos..pos + len)?;
            if nal_type == wanted_type {
                return Some(nal);
            }
            pos += len;
        }
    }
    None
}

/// `dependent_slice_segments_enabled_flag`, `output_flag_present_flag`, `num_extra_slice_header_bits`.
fn parse_hevc_pps_slice_flags(pps_nal: &[u8]) -> Option<(bool, bool, u8)> {
    let rbsp = super::unescape(pps_nal.get(2..)?);
    let mut b = BitReader::new(&rbsp);
    let _pps_id = b.ue()?;
    let _sps_id = b.ue()?;
    let dependent = b.flag()?;
    let output_flag = b.flag()?;
    let extra_bits = b.read_bits(3)? as u8;
    Some((dependent, output_flag, extra_bits))
}

fn is_h264_b_slice(nal: &[u8]) -> bool {
    let Some((1, rest)) = nal.split_first().map(|(h, rest)| (h & 0x1f, rest)) else {
        return false;
    };
    let mut rbsp = [0u8; 16];
    let len = super::unescape_into(rest, &mut rbsp);
    let mut b = BitReader::new(&rbsp[..len]);
    b.ue().is_some() && b.ue().is_some_and(|slice_type| slice_type % 5 == 1)
}

fn skip_hevc_profile_tier_level(b: &mut BitReader<'_>, max_sub_layers_minus1: u32) -> Option<()> {
    b.skip(88)?; // general profile + flags + constraints
    b.skip(8)?; // general_level_idc
    let mut sub_profile = [false; 8];
    let mut sub_level = [false; 8];
    let n = (max_sub_layers_minus1 as usize).min(7);
    for i in 0..n {
        sub_profile[i] = b.flag()?;
        sub_level[i] = b.flag()?;
    }
    if max_sub_layers_minus1 > 0 {
        for _ in n..8 {
            b.skip(2)?;
        }
    }
    for i in 0..n {
        if sub_profile[i] {
            b.skip(88)?;
        }
        if sub_level[i] {
            b.skip(8)?;
        }
    }
    Some(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lp4(nal: &[u8]) -> Vec<u8> {
        let mut out = (nal.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(nal);
        out
    }

    struct BitWriter {
        bytes: Vec<u8>,
        cur: u8,
        bits: u8,
    }
    impl BitWriter {
        fn new() -> Self {
            Self {
                bytes: Vec::new(),
                cur: 0,
                bits: 0,
            }
        }
        fn put_bits(&mut self, val: u32, n: u8) {
            for i in (0..n).rev() {
                self.cur = (self.cur << 1) | (((val >> i) & 1) as u8);
                self.bits += 1;
                if self.bits == 8 {
                    self.bytes.push(self.cur);
                    self.cur = 0;
                    self.bits = 0;
                }
            }
        }
        fn put_ue(&mut self, val: u32) {
            let code = val + 1;
            let len = 32 - code.leading_zeros() as u8;
            self.put_bits(0, len - 1);
            self.put_bits(code, len);
        }
        fn finish(mut self) -> Vec<u8> {
            if self.bits > 0 {
                self.bytes.push(self.cur << (8 - self.bits));
            }
            self.bytes
        }
    }

    /// A picture whose slices all have the type I, P or B.
    fn make_h264_slice(is_idr: bool, frame_num: u32, poc_lsb: u32, kind: char) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.put_ue(0); // first_mb_in_slice
        w.put_ue("PBI".find(kind).unwrap() as u32 + 5); // slice_type
        w.put_ue(0); // pps_id
        w.put_bits(frame_num, 4);
        if is_idr {
            w.put_ue(0); // idr_pic_id
        }
        w.put_bits(poc_lsb, 4);
        let mut nal = vec![if is_idr { 0x65 } else { 0x41 }];
        nal.extend(w.finish());
        lp4(&nal)
    }

    /// Main profile, POC of 8 bits.
    fn hevc_sps(reordered: u32) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.put_bits(0x4201, 16); // NAL header
        w.put_bits(1, 8); // VPS 0, one layer, nested
        w.put_bits(u32::MAX, 32);
        w.put_bits(u32::MAX, 32);
        w.put_bits(u32::MAX, 32); // profile and level
        for v in [0, 1, 64, 64] {
            w.put_ue(v); // SPS 0, 4:2:0, size
        }
        w.put_bits(0, 1); // no window
        for v in [0, 0, 4] {
            w.put_ue(v); // depths, POC of 8 bits
        }
        w.put_bits(1, 1);
        for v in [4, reordered, 0] {
            w.put_ue(v);
        }
        w.put_bits(1, 1);
        w.finish()
    }

    /// MP4-D56. What the header says about the order decides whether there is anything to do.
    #[test]
    fn header_without_reordering_needs_no_repair() {
        for hevc in [false, true] {
            for (reordered, wanted) in [(0, false), (2, true)] {
                let mut w = BitWriter::new();
                if hevc {
                    let cfg = PocConfig::from_hevc_sps_pps(&hevc_sps(reordered), None);
                    assert_eq!(cfg.is_some(), wanted, "HEVC {reordered}");
                } else {
                    w.put_bits(0x67, 8); // NAL header
                    w.put_bits(0x4d_4028, 24); // Main
                    for v in [0, 0, 0, 0, 2] {
                        w.put_ue(v); // SPS 0, frame_num and POC of 4 bits, references
                    }
                    w.put_bits(0, 1);
                    w.put_ue(3);
                    w.put_ue(3); // size
                    w.put_bits(0b1101_0000_0000, 12); // frames only, direct, no crop, VUI with nothing up to the restriction
                    w.put_bits(0b11, 2); // restriction, vectors over the edge
                    for v in [0, 0, 10, 10, reordered, 4] {
                        w.put_ue(v);
                    }
                    w.put_bits(1, 1);
                    let cfg = PocConfig::from_h264_sps(&w.finish());
                    assert_eq!(cfg.is_some(), wanted, "H.264 {reordered}");
                }
            }
        }
    }

    #[test]
    fn repairs_b_frame_reordering_from_h264_poc() {
        let cfg = PocConfig::H264 {
            frame_num_bits: 4,
            poc_lsb_bits: 4,
            frame_mbs_only: true,
            separate_colour_plane: false,
        };
        // Coding order: I(poc=0), P(poc=6), B(poc=2), B(poc=4) with coding-order PTS 0, 100, 200, 300.
        let s0 = make_h264_slice(true, 0, 0, 'I');
        let s1 = make_h264_slice(false, 1, 6, 'P');
        let s2 = make_h264_slice(false, 2, 2, 'B');
        let s3 = make_h264_slice(false, 2, 4, 'B');
        let samples = [
            PtsSample { pts: 0, data: &s0 },
            PtsSample {
                pts: 100,
                data: &s1,
            },
            PtsSample {
                pts: 200,
                data: &s2,
            },
            PtsSample {
                pts: 300,
                data: &s3,
            },
        ];
        let repaired =
            repair_coding_order_pts(cfg, Some(NalFormat::LengthPrefixed(4)), &samples).unwrap();
        assert_eq!(repaired, vec![0, 300, 100, 200]);
    }

    #[test]
    fn fail_closed_when_pts_already_reorders_or_no_b_frames() {
        let cfg = PocConfig::H264 {
            frame_num_bits: 4,
            poc_lsb_bits: 4,
            frame_mbs_only: true,
            separate_colour_plane: false,
        };
        let s0 = make_h264_slice(true, 0, 0, 'I');
        let s1 = make_h264_slice(false, 1, 2, 'P');
        let s2 = make_h264_slice(false, 2, 4, 'P');
        // No B-frame reordering -> None.
        let monotonic = [
            PtsSample { pts: 0, data: &s0 },
            PtsSample {
                pts: 100,
                data: &s1,
            },
            PtsSample {
                pts: 200,
                data: &s2,
            },
        ];
        assert!(
            repair_coding_order_pts(cfg, Some(NalFormat::LengthPrefixed(4)), &monotonic).is_none()
        );

        // Already has composition offsets (pts reorders) -> None.
        let already_ok = [
            PtsSample { pts: 0, data: &s0 },
            PtsSample {
                pts: 200,
                data: &s1,
            },
            PtsSample {
                pts: 100,
                data: &s2,
            },
        ];
        assert!(
            repair_coding_order_pts(cfg, Some(NalFormat::LengthPrefixed(4)), &already_ok).is_none()
        );
    }

    const H264: PocConfig = PocConfig::H264 {
        frame_num_bits: 4,
        poc_lsb_bits: 4,
        frame_mbs_only: true,
        separate_colour_plane: false,
    };

    /// Pushes pictures of one tick each and gives back their times. Never are more than 16 held.
    fn repaired(cfg: PocConfig, pictures: Vec<Vec<u8>>) -> Vec<i64> {
        let mut repairer = PtsRepairer::new(cfg, Some(NalFormat::LengthPrefixed(4)));
        let mut out = Vec::new();
        for (i, data) in pictures.into_iter().enumerate() {
            let time = Some(i as i64);
            repairer.push(Packet {
                track_id: 1,
                pts: time,
                dts: time,
                duration: 1,
                data: huitzil_core::PacketBuf::Vec(data),
                side_data: Vec::new(),
                keyframe: i == 0,
                pos: 0,
                trim_start_samples: 0,
                trim_end_samples: 0,
            });
            out.extend(std::iter::from_fn(|| repairer.pop_ready()));
            assert!(i + 1 - out.len() <= 16);
        }
        repairer.finish();
        out.extend(std::iter::from_fn(|| repairer.pop_ready()));
        assert!(out.iter().zip(0..).all(|(p, i)| p.dts == Some(i)));
        out.into_iter().map(|p| p.pts.unwrap()).collect()
    }

    /// One H.264 picture for each order and type. The first one is an IDR picture.
    fn h264(pictures: &[(u32, char)]) -> Vec<Vec<u8>> {
        let picture = |(i, &(order, kind)): (usize, &(u32, char))| {
            make_h264_slice(i == 0, i as u32 % 16, order % 16, kind)
        };
        pictures.iter().enumerate().map(picture).collect()
    }

    #[test]
    fn repairs_each_group_of_an_h264_film() {
        // I, P, B and again.
        let mut film = h264(&[(0, 'I'), (4, 'P'), (2, 'B')]);
        film.extend(film.clone());
        assert_eq!(repaired(H264, film), [0, 2, 1, 3, 5, 4]);
    }

    /// MP4-D56. Two parts joined at a picture that isn't an IDR picture: the order drops there,
    /// but P pictures are never shown out of order.
    #[test]
    fn a_join_without_b_pictures_keeps_its_times() {
        let mut film: Vec<_> = (0..40).map(|i| (i * 2, 'P')).collect();
        film.extend((0..40).map(|i| (i * 2 + 10, 'P')));
        film[0].1 = 'I';
        assert_eq!(repaired(H264, h264(&film)), Vec::from_iter(0..80));
    }

    /// MP4-D56. The 16th picture is a P whose B pictures have yet to come.
    #[test]
    fn a_full_window_keeps_the_last_p() {
        let mut film: Vec<_> = (0..15).map(|i| (i * 2, 'P')).collect();
        for (p, b) in [(34, [30, 32]), (40, [36, 38])] {
            film.extend([(p, 'P'), (b[0], 'B'), (b[1], 'B')]);
        }
        let times = repaired(H264, h264(&film));
        assert_eq!(times[..15], Vec::from_iter(0..15));
        assert_eq!(times[15..], [17, 15, 16, 20, 18, 19]);
        // Also if the film ends with a single B picture.
        for groups in 1..40 {
            let mut film = vec![(0, 'I')];
            let mut expected = vec![0];
            for g in 0..groups {
                film.extend([(g * 4 + 4, 'P'), (g * 4 + 2, 'B')]);
                expected.extend([i64::from(g) * 2 + 2, i64::from(g) * 2 + 1]);
            }
            assert_eq!(repaired(H264, h264(&film)), expected, "{groups} groups");
        }
    }

    /// The first slice of a picture may be a P slice and the next one a B slice.
    #[test]
    fn a_b_slice_behind_a_p_slice_counts() {
        let mut film = h264(&[(0, 'I'), (4, 'P'), (2, 'P')]);
        assert_eq!(repaired(H264, film.clone()), [0, 1, 2]);
        film[2].extend(make_h264_slice(false, 2, 2, 'B'));
        assert_eq!(repaired(H264, film), [0, 2, 1]);
    }

    /// H.265 7.3.6.1. `pic_output_flag` stands before the picture order if the PPS says so.
    #[test]
    fn hevc_picture_order_behind_the_output_flag() {
        for output_flag in [0, 1] {
            let mut pps = BitWriter::new();
            pps.put_bits(0x4401, 16);
            pps.put_ue(0);
            pps.put_ue(0);
            pps.put_bits(output_flag << 3, 5); // no dependent slices, the flag, no extra bits
            pps.put_bits(1, 1);
            let cfg = PocConfig::from_hevc_sps_pps(&hevc_sps(2), Some(&pps.finish())).unwrap();
            let picture = |&(order, kind): &(u32, u32)| {
                let mut w = BitWriter::new();
                let idr = kind == 2;
                w.put_bits(if idr { 0x2601 } else { 0x0201 }, 16);
                w.put_bits(1, 1); // first slice
                if idr {
                    w.put_bits(0, 1);
                }
                w.put_ue(0);
                w.put_ue(kind);
                if output_flag == 1 {
                    w.put_bits(1, 1);
                }
                if !idr {
                    w.put_bits(order, 8);
                }
                w.put_bits(1, 1);
                lp4(&w.finish())
            };
            let film = [(0, 2), (4, 1), (2, 0), (1, 0), (3, 0)];
            let times = repaired(cfg, film.iter().map(picture).collect());
            assert_eq!(times, [0, 4, 2, 1, 3], "{output_flag}");
        }
    }

    /// The first step in a scaling list can be as long as the field allows.
    #[test]
    fn scaling_list_with_the_longest_step() {
        let mut w = BitWriter::new();
        w.put_bits(0x67, 8);
        w.put_bits(0x64_0028, 24); // High
        for v in [0, 1, 0, 0] {
            w.put_ue(v); // SPS 0, 4:2:0, depths
        }
        w.put_bits(0b011, 3); // lists, and the first one follows
        w.put_ue(4_294_967_293);
        for _ in 0..15 {
            w.put_ue(0);
        }
        w.put_bits(0, 7);
        for v in [0, 0, 0, 2] {
            w.put_ue(v); // frame_num and POC of 4 bits, references
        }
        w.put_bits(0, 1);
        w.put_ue(3);
        w.put_ue(3); // size
        w.put_bits(0b1100_1000, 8); // frames only, direct, no crop, no VUI, end
        assert_eq!(PocConfig::from_h264_sps(&w.finish()), Some(H264));
    }
}

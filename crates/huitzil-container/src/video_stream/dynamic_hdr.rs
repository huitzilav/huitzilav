// SPDX-License-Identifier: MPL-2.0
//! Dynamic HDR metadata extraction (HDR10+ ST 2094-40, HDR Vivid CUVA, Dolby Vision RPU)
//! and fail-closed Dolby Vision remux sanity checks.
use huitzil_core::{CodecId, NalFormat, SideData, SideDataKind, VideoParams};

/// Outcome of auditing a track's Dolby Vision container record against its head video packets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DolbyVisionAudit {
    /// Container record and bitstream agree (or not enough packets to contradict).
    Valid,
    /// Container claims DV Profile 7 or 8, but 8 video packets arrived with no RPU.
    /// Presenting the HDR10/HLG base layer avoids black-screen failures on DV decoders.
    MissingRpuUseBaseLayer { profile: u8 },
    /// Container claims DV Profile 5 (IPT-PQ), but the VUI declares BT.2020 YCbCr PQ or HLG.
    Profile5ContradictsVui,
    /// Container carries no DV record and unspecified VUI, but the HEVC stream carries RPUs.
    UnrecordedDolbyVision,
}

/// Validates a raw ITU-T T.35 SEI payload for SMPTE ST 2094-40 (HDR10+).
#[must_use]
pub fn is_valid_hdr10_plus_t35(payload: &[u8]) -> bool {
    // country_code (0xB5) + provider_code (0x003C) + provider_oriented_code (0x0001)
    // + application_identifier (0x04) + application_version (0 or 1) + >= 1 byte window data.
    if payload.len() < 8 {
        return false;
    }
    if payload[0] != 0xB5
        || payload[1] != 0x00
        || payload[2] != 0x3C
        || payload[3] != 0x00
        || payload[4] != 0x01
        || payload[5] != 0x04
        || payload[6] > 0x01
    {
        return false;
    }
    let num_windows = payload[7] >> 6;
    (1..=3).contains(&num_windows)
}

/// Validates a raw ITU-T T.35 SEI payload for CUVA T/UWA 005.1 (HDR Vivid).
#[must_use]
pub fn is_valid_hdr_vivid_t35(payload: &[u8]) -> bool {
    // country_code (0x26) + provider_code (0x0004) + provider_oriented_code (0x0005)
    // + system_start_code (1..=7) + minimum payload bytes.
    if payload.len() < 8 {
        return false;
    }
    payload[0] == 0x26
        && payload[1] == 0x00
        && payload[2] == 0x04
        && payload[3] == 0x00
        && payload[4] == 0x05
        && (1..=7).contains(&payload[5])
}

/// Extracts validated dynamic HDR metadata (`Hdr10Plus`, `HdrVivid`, `DolbyVisionRpu`)
/// from a single H.264 or HEVC video packet.
#[must_use]
pub fn extract_dynamic_hdr(
    codec: CodecId,
    nal_format: Option<NalFormat>,
    packet: &[u8],
) -> Vec<SideData> {
    let hevc = match codec {
        CodecId::Hevc => true,
        CodecId::H264 => false,
        _ => return Vec::new(),
    };
    let mut out = Vec::new();
    visit_nals(nal_format, packet, |nal| {
        let Some(&h) = nal.first() else {
            return;
        };
        if hevc {
            let nal_type = (h >> 1) & 63;
            if nal_type == 62 && nal.len() > 2 {
                // HEVC UNSPEC62: Dolby Vision RPU NAL unit.
                out.push(SideData {
                    kind: SideDataKind::DolbyVisionRpu,
                    id: 0,
                    mapping_type: 0,
                    data: nal[2..].to_vec(),
                });
            } else if matches!(nal_type, 39 | 40) && nal.len() > 2 {
                scan_t35_sei(&nal[2..], &mut out);
            }
        } else {
            let nal_type = h & 31;
            if nal_type == 6 && nal.len() > 1 {
                scan_t35_sei(&nal[1..], &mut out);
            }
        }
    });
    out
}

/// Returns whether a video packet contains a Dolby Vision RPU NAL (`UNSPEC62`),
/// checking the declared framing first and falling back to the alternate framing
/// if nothing was found (since container records and packets occasionally disagree).
#[must_use]
pub fn packet_has_hevc_rpu(nal_format: Option<NalFormat>, packet: &[u8]) -> bool {
    let mut found = false;
    let check = |nal: &[u8], found: &mut bool| {
        if nal.len() > 2 && ((nal[0] >> 1) & 63) == 62 {
            *found = true;
        }
    };
    visit_nals(nal_format, packet, |nal| check(nal, &mut found));
    if found {
        return true;
    }
    let alt = match nal_format {
        Some(NalFormat::LengthPrefixed(_)) => Some(NalFormat::AnnexB),
        _ => Some(NalFormat::LengthPrefixed(4)),
    };
    visit_nals(alt, packet, |nal| check(nal, &mut found));
    found
}

/// Audits a track's Dolby Vision container record against up to the first 8 video packets.
///
/// Fail-closed: if fewer than 8 packets are provided and no RPU was seen, returns `Valid`.
#[must_use]
pub fn audit_dolby_vision(
    codec: CodecId,
    nal_format: Option<NalFormat>,
    video: &VideoParams,
    head_packets: &[&[u8]],
) -> DolbyVisionAudit {
    const PEEK_LIMIT: usize = 8;
    const BT2020_MATRIX: u16 = 9;
    const PQ_TRANSFER: u16 = 16;
    const HLG_TRANSFER: u16 = 18;
    const UNSPECIFIED: u16 = 2;

    if codec != CodecId::Hevc {
        return DolbyVisionAudit::Valid;
    }

    if let Some(cfg) = &video.dolby_vision_config
        && cfg.len() >= 4
    {
        // ISO/IEC 14496-15 / Dolby Vision Streams: byte 2 bits [7:1] = dv_profile.
        let profile = (cfg[2] >> 1) & 0x7f;
        if profile == 5
            && let Some(c) = video.color
            && c.matrix == BT2020_MATRIX
            && matches!(c.transfer, PQ_TRANSFER | HLG_TRANSFER)
        {
            return DolbyVisionAudit::Profile5ContradictsVui;
        }
        if matches!(profile, 7 | 8) && head_packets.len() >= PEEK_LIMIT {
            let any_rpu = head_packets
                .iter()
                .take(PEEK_LIMIT)
                .any(|p| packet_has_hevc_rpu(nal_format, p));
            if !any_rpu {
                return DolbyVisionAudit::MissingRpuUseBaseLayer { profile };
            }
        }
        return DolbyVisionAudit::Valid;
    }

    // No container DV config: check for unrecorded Profile 5 over an unspecified VUI.
    let unspecified_vui = video.color.is_none_or(|c| {
        c.primaries == UNSPECIFIED && c.transfer == UNSPECIFIED && c.matrix == UNSPECIFIED
    });
    if unspecified_vui
        && head_packets
            .iter()
            .take(PEEK_LIMIT)
            .any(|p| packet_has_hevc_rpu(nal_format, p))
    {
        return DolbyVisionAudit::UnrecordedDolbyVision;
    }

    DolbyVisionAudit::Valid
}

fn scan_t35_sei(raw: &[u8], out: &mut Vec<SideData>) {
    let rbsp = super::unescape(raw);
    let mut pos = 0usize;
    while pos < rbsp.len() {
        // RBSP trailing stop bit (0x80).
        if rbsp[pos] == 0x80 && rbsp[pos + 1..].iter().all(|&b| b == 0) {
            break;
        }
        let Some(payload_type) = read_sei_num(&rbsp, &mut pos) else {
            break;
        };
        let Some(payload_size) = read_sei_num(&rbsp, &mut pos) else {
            break;
        };
        let Some(end) = pos.checked_add(payload_size) else {
            break;
        };
        if end > rbsp.len() {
            break;
        }
        if payload_type == 4 {
            let body = &rbsp[pos..end];
            if is_valid_hdr10_plus_t35(body) {
                out.push(SideData {
                    kind: SideDataKind::Hdr10Plus,
                    id: 0,
                    mapping_type: 0,
                    data: body.to_vec(),
                });
            } else if is_valid_hdr_vivid_t35(body) {
                out.push(SideData {
                    kind: SideDataKind::HdrVivid,
                    id: 0,
                    mapping_type: 0,
                    data: body.to_vec(),
                });
            }
        }
        pos = end;
    }
}

fn read_sei_num(rbsp: &[u8], pos: &mut usize) -> Option<usize> {
    let mut val = 0usize;
    while let Some(&b) = rbsp.get(*pos) {
        *pos += 1;
        val = val.checked_add(usize::from(b))?;
        if b != 0xff {
            return Some(val);
        }
    }
    None
}

fn visit_nals(nal_format: Option<NalFormat>, packet: &[u8], mut f: impl FnMut(&[u8])) {
    match nal_format {
        Some(NalFormat::LengthPrefixed(n @ 1..=4)) => {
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
            // Annex-B start-code scan.
            let mut i = 0usize;
            let mut nal_start: Option<usize> = None;
            while i < packet.len() {
                let sc = if packet.get(i..i + 4) == Some(&[0, 0, 0, 1]) {
                    Some(4)
                } else if packet.get(i..i + 3) == Some(&[0, 0, 1]) {
                    Some(3)
                } else {
                    None
                };
                if let Some(sc_len) = sc {
                    if let Some(s) = nal_start {
                        f(&packet[s..i]);
                    }
                    i += sc_len;
                    nal_start = Some(i);
                } else {
                    i += 1;
                }
            }
            if let Some(s) = nal_start
                && s < packet.len()
            {
                f(&packet[s..]);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use huitzil_core::ColorInfo;

    fn lp4(nal: &[u8]) -> Vec<u8> {
        let mut out = (nal.len() as u32).to_be_bytes().to_vec();
        out.extend_from_slice(nal);
        out
    }

    fn hevc_sei(t35_payload: &[u8]) -> Vec<u8> {
        // HEVC PREFIX_SEI (type 39 => 39 << 1 = 0x4E, 0x01)
        let mut nal = vec![0x4e, 0x01, 4, t35_payload.len() as u8];
        nal.extend_from_slice(t35_payload);
        nal.push(0x80);
        nal
    }

    fn base_video(color: Option<ColorInfo>, dv: Option<Vec<u8>>) -> VideoParams {
        VideoParams {
            width: 3840,
            height: 2160,
            color,
            mastering_display: None,
            content_light: None,
            dolby_vision_config: dv,
            frame_rate: None,
            field_order: None,
            sample_aspect_ratio: None,
            rotation_degrees: None,
        }
    }

    #[test]
    fn extracts_hdr10_plus_hdr_vivid_and_dv_rpu() {
        let hdr10p = [0xB5, 0x00, 0x3C, 0x00, 0x01, 0x04, 0x01, 0x40, 0x00];
        let vivid = [0x26, 0x00, 0x04, 0x00, 0x05, 0x01, 0x00, 0x00];
        let rpu = [0x7c, 0x01, 0x19, 0x08, 0x09];
        let pkt = [lp4(&hevc_sei(&hdr10p)), lp4(&hevc_sei(&vivid)), lp4(&rpu)].concat();

        let sd = extract_dynamic_hdr(CodecId::Hevc, Some(NalFormat::LengthPrefixed(4)), &pkt);
        assert_eq!(sd.len(), 3);
        assert_eq!(sd[0].kind, SideDataKind::Hdr10Plus);
        assert_eq!(sd[1].kind, SideDataKind::HdrVivid);
        assert_eq!(sd[2].kind, SideDataKind::DolbyVisionRpu);
        assert_eq!(sd[2].data, &[0x19, 0x08, 0x09]);
    }

    #[test]
    fn audits_missing_rpu_profile5_vui_and_unrecorded_dv() {
        let slice_pkt = lp4(&[0x26, 0x01, 0xaf, 0x00]);
        let rpu_pkt = [slice_pkt.clone(), lp4(&[0x7c, 0x01, 0x19, 0x08])].concat();

        // Profile 7 record with 8 packets carrying no RPU -> MissingRpuUseBaseLayer.
        let p7_video = base_video(None, Some(vec![1, 0, 7 << 1, 0]));
        let eight_plain = vec![slice_pkt.as_slice(); 8];
        assert_eq!(
            audit_dolby_vision(
                CodecId::Hevc,
                Some(NalFormat::LengthPrefixed(4)),
                &p7_video,
                &eight_plain
            ),
            DolbyVisionAudit::MissingRpuUseBaseLayer { profile: 7 }
        );
        // Same record when one packet carries an RPU -> Valid.
        let mut with_rpu = eight_plain.clone();
        with_rpu[0] = &rpu_pkt;
        assert_eq!(
            audit_dolby_vision(
                CodecId::Hevc,
                Some(NalFormat::LengthPrefixed(4)),
                &p7_video,
                &with_rpu
            ),
            DolbyVisionAudit::Valid
        );

        // Profile 5 record contradicting BT.2020 YCbCr PQ VUI -> Profile5ContradictsVui.
        let p5_bad = base_video(
            Some(ColorInfo {
                primaries: 9,
                transfer: 16,
                matrix: 9,
                full_range: Some(false),
            }),
            Some(vec![1, 0, 5 << 1, 0]),
        );
        assert_eq!(
            audit_dolby_vision(
                CodecId::Hevc,
                Some(NalFormat::LengthPrefixed(4)),
                &p5_bad,
                &[]
            ),
            DolbyVisionAudit::Profile5ContradictsVui
        );

        // Unrecorded DV (no config, unspecified VUI, RPU present in stream).
        let unrec = base_video(
            Some(ColorInfo {
                primaries: 2,
                transfer: 2,
                matrix: 2,
                full_range: None,
            }),
            None,
        );
        assert_eq!(
            audit_dolby_vision(
                CodecId::Hevc,
                Some(NalFormat::LengthPrefixed(4)),
                &unrec,
                &[rpu_pkt.as_slice()]
            ),
            DolbyVisionAudit::UnrecordedDolbyVision
        );
    }
}

// SPDX-License-Identifier: MPL-2.0
//! PSI (PAT / PMT) section reassembly, CRC-32 validation, and descriptor parsing.
//!
//! Implements rules TS-D07 through TS-D14 (TS-B07..TS-B14).

use huitzil_core::{AudioParams, CodecConfig, CodecId, NalFormat, Track, TrackKind};

/// MPEG-2 CRC-32 (ITU-T H.222.0 Annex A, polynomial 0x04C11DB7, MSB-first, init 0xFFFFFFFF).
pub(crate) fn mpeg2_crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= u32::from(byte) << 24;
        for _ in 0..8 {
            if (crc & 0x8000_0000) != 0 {
                crc = (crc << 1) ^ 0x04C1_1DB7;
            } else {
                crc <<= 1;
            }
        }
    }
    crc
}

/// Reassembles PSI sections on a single PID (PAT or PMT) across TS packets (TS-D07 / TS-B07).
#[derive(Debug, Default)]
pub(crate) struct PsiAssembler {
    buf: Vec<u8>,
    expected_len: Option<usize>,
    active: bool,
}

impl PsiAssembler {
    pub(crate) fn reset(&mut self) {
        self.buf.clear();
        self.expected_len = None;
        self.active = false;
    }

    /// Feeds TS packet payload bytes into the section assembler and returns any completed,
    /// CRC-valid sections.
    pub(crate) fn push(&mut self, pusi: bool, payload: &[u8]) -> Vec<Vec<u8>> {
        let mut completed = Vec::new();
        if payload.is_empty() {
            return completed;
        }

        if pusi {
            let pointer = usize::from(payload[0]);
            let mut pos: usize = 1;
            if pointer > 0 {
                let end = pos.saturating_add(pointer).min(payload.len());
                if self.active {
                    self.append_bytes(&payload[pos..end], &mut completed);
                }
                pos = end;
            }
            // Start of new section(s) at `pos`.
            self.reset();
            while pos < payload.len() {
                if payload[pos] == 0xFF {
                    // Stuffing bytes to end of TS packet.
                    break;
                }
                self.active = true;
                let consumed = self.start_or_append(&payload[pos..], &mut completed);
                if consumed == 0 {
                    break;
                }
                pos += consumed;
            }
        } else if self.active {
            self.append_bytes(payload, &mut completed);
        }

        completed
    }

    fn start_or_append(&mut self, data: &[u8], completed: &mut Vec<Vec<u8>>) -> usize {
        if data.is_empty() {
            return 0;
        }
        let before = self.buf.len();
        let need_header = 3usize.saturating_sub(before);
        if need_header > 0 {
            let take = need_header.min(data.len());
            self.buf.extend_from_slice(&data[..take]);
            if self.buf.len() < 3 {
                return take;
            }
            let section_len = ((usize::from(self.buf[1] & 0x0F)) << 8) | usize::from(self.buf[2]);
            let total_len = 3 + section_len;
            if section_len < 5 || total_len > 4096 {
                self.reset();
                return data.len();
            }
            self.expected_len = Some(total_len);
            let rem = total_len.saturating_sub(self.buf.len());
            let rest = &data[take..];
            let take2 = rem.min(rest.len());
            self.buf.extend_from_slice(&rest[..take2]);
            if self.buf.len() >= total_len {
                self.finish_section(completed);
            }
            return take + take2;
        }
        let total_len = match self.expected_len {
            Some(l) => l,
            None => {
                self.reset();
                return data.len();
            }
        };
        let rem = total_len.saturating_sub(self.buf.len());
        let take = rem.min(data.len());
        self.buf.extend_from_slice(&data[..take]);
        if self.buf.len() >= total_len {
            self.finish_section(completed);
        }
        take
    }

    fn append_bytes(&mut self, data: &[u8], completed: &mut Vec<Vec<u8>>) {
        let mut pos: usize = 0;
        while pos < data.len() && self.active {
            let consumed = self.start_or_append(&data[pos..], completed);
            if consumed == 0 {
                break;
            }
            pos += consumed;
        }
    }

    fn finish_section(&mut self, completed: &mut Vec<Vec<u8>>) {
        if let Some(total_len) = self.expected_len
            && self.buf.len() >= total_len
        {
            let sec = &self.buf[..total_len];
            // Validate MPEG-2 CRC-32 (TS-D07 / TS-B07).
            if mpeg2_crc32(sec) == 0 {
                completed.push(sec.to_vec());
            }
        }
        self.reset();
    }
}

/// Entry parsed from a PAT section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PatEntry {
    pub(crate) program_number: u16,
    pub(crate) pmt_pid: u16,
}

/// Parses a CRC-validated PAT section (`table_id == 0x00`), skipping NIT (`program_number == 0`)
/// and capping at `max_programs` (TS-D08 / TS-B08).
pub(crate) fn parse_pat(section: &[u8], max_programs: usize) -> Option<Vec<PatEntry>> {
    if section.len() < 12 || section[0] != 0x00 {
        return None;
    }
    let current_next = section[5] & 0x01;
    if current_next == 0 {
        return None;
    }
    let body_end = section.len() - 4; // exclude CRC-32
    let mut entries = Vec::new();
    let mut pos = 8;
    while pos + 4 <= body_end && entries.len() < max_programs {
        let program_number = u16::from_be_bytes([section[pos], section[pos + 1]]);
        let pmt_pid = u16::from_be_bytes([section[pos + 2] & 0x1F, section[pos + 3]]);
        pos += 4;
        if program_number == 0 {
            continue; // NIT
        }
        if !entries
            .iter()
            .any(|e: &PatEntry| e.program_number == program_number)
        {
            entries.push(PatEntry {
                program_number,
                pmt_pid,
            });
        }
    }
    Some(entries)
}

/// Parsed elementary stream entry from a PMT section.
#[derive(Debug, Clone)]
pub(crate) struct PmtEs {
    pub(crate) pid: u16,
    pub(crate) stream_type: u8,
    pub(crate) track: Track,
    /// If true (HDMV TrueHD `0x83`), a companion AC-3 core track with id `0x1_0000 | pid`
    /// is exposed immediately after this track (TS-D13 / TS-B13).
    pub(crate) has_ac3_core: bool,
    /// Whether the codec should be refined by sniffing the first PES payload (TS-D12 / TS-B12).
    pub(crate) needs_sniff: bool,
}

/// Parsed PMT section.
#[derive(Debug, Clone)]
pub(crate) struct ParsedPmt {
    pub(crate) program_number: u16,
    pub(crate) version_number: u8,
    /// The PID with the program's clock (`PCR_PID`), 0x1FFF for none.
    pub(crate) clock_pid: u16,
    pub(crate) streams: Vec<PmtEs>,
}

/// Parses a CRC-validated PMT section (`table_id == 0x02`) (TS-D08..TS-D14).
pub(crate) fn parse_pmt(section: &[u8]) -> Option<ParsedPmt> {
    if section.len() < 16 || section[0] != 0x02 {
        return None;
    }
    let current_next = section[5] & 0x01;
    if current_next == 0 {
        return None;
    }
    let program_number = u16::from_be_bytes([section[3], section[4]]);
    let version_number = (section[5] >> 1) & 0x1F;
    let clock_pid = u16::from_be_bytes([section[8] & 0x1F, section[9]]);
    let body_end = section.len() - 4; // exclude CRC-32

    let program_info_len = usize::from(u16::from_be_bytes([section[10] & 0x0F, section[11]]));
    let es_start = 12usize.checked_add(program_info_len)?;
    if es_start > body_end {
        return None;
    }

    // Check program descriptor loop for HDMV registration descriptor (0x05).
    let is_hdmv = has_registration_id(&section[12..es_start], b"HDMV");

    let mut streams = Vec::new();
    let mut pos = es_start;
    while pos + 5 <= body_end {
        let stream_type = section[pos];
        let es_pid = u16::from_be_bytes([section[pos + 1] & 0x1F, section[pos + 2]]);
        let es_info_len = usize::from(u16::from_be_bytes([
            section[pos + 3] & 0x0F,
            section[pos + 4],
        ]));
        pos += 5;
        let desc_end = pos.saturating_add(es_info_len).min(body_end);
        let descs = &section[pos..desc_end];
        pos = desc_end;

        let es = build_pmt_es(es_pid, stream_type, is_hdmv, descs);
        streams.push(es);
    }

    Some(ParsedPmt {
        program_number,
        version_number,
        clock_pid,
        streams,
    })
}

fn has_registration_id(descs: &[u8], id: &[u8; 4]) -> bool {
    let mut pos = 0;
    while pos + 2 <= descs.len() {
        let tag = descs[pos];
        let len = usize::from(descs[pos + 1]);
        pos += 2;
        if pos + len > descs.len() {
            break;
        }
        if tag == 0x05 && len >= 4 && &descs[pos..pos + 4] == id {
            return true;
        }
        pos += len;
    }
    false
}

/// Builds a `PmtEs` from `stream_type`, `is_hdmv`, and ES descriptors (TS-D10..TS-D14).
fn build_pmt_es(pid: u16, stream_type: u8, is_hdmv: bool, descs: &[u8]) -> PmtEs {
    let mut codec = match stream_type {
        0x01 => Some(CodecId::Mpeg1Video),
        0x02 => Some(CodecId::Mpeg2Video),
        0x03 | 0x04 => Some(CodecId::Mp3), // refined to MP1/MP2/MP3 from frame header
        0x0F => Some(CodecId::Aac),
        0x10 => Some(CodecId::Mpeg4Visual),
        0x11 => Some(CodecId::AacLatm),
        0x1B => Some(CodecId::H264),
        0x24 => Some(CodecId::Hevc),
        0xEA => Some(CodecId::Vc1),
        0x81 => Some(CodecId::Ac3), // refined to E-AC-3 if bsid > 10
        0x87 => Some(CodecId::Eac3),
        0x80 if is_hdmv => Some(CodecId::PcmBluray),
        0x82 | 0x85 | 0x86 | 0xA2 if is_hdmv => Some(CodecId::Dts),
        0x83 if is_hdmv => Some(CodecId::TrueHd),
        0x84 | 0xA1 if is_hdmv => Some(CodecId::Eac3),
        0x90 if is_hdmv => Some(CodecId::HdmvPgs),
        0x92 if is_hdmv => Some(CodecId::HdmvText),
        _ => None,
    };

    let has_ac3_core = is_hdmv && stream_type == 0x83;
    let mut language: Option<String> = None;
    let mut extradata: Vec<u8> = Vec::new();
    let mut audio_params: Option<AudioParams> = None;
    let mut has_opus_reg = false;
    let mut opus_channel_cfg: Option<u8> = None;

    // Parse ES descriptors (TS-D11, TS-D14).
    let mut pos = 0;
    while pos + 2 <= descs.len() {
        let tag = descs[pos];
        let len = usize::from(descs[pos + 1]);
        pos += 2;
        if pos + len > descs.len() {
            break;
        }
        let d = &descs[pos..pos + len];
        pos += len;

        match tag {
            0x05 if d.len() >= 4 => {
                // Registration descriptor
                let reg = &d[..4];
                if codec.is_none() {
                    if reg == b"AC-3" {
                        codec = Some(CodecId::Ac3);
                    } else if reg == b"EAC3" {
                        codec = Some(CodecId::Eac3);
                    } else if reg == b"DTS1" || reg == b"DTS2" || reg == b"DTS3" {
                        codec = Some(CodecId::Dts);
                    } else if reg == b"Opus" && stream_type == 0x06 {
                        has_opus_reg = true;
                    }
                }
            }
            0x0A if d.len() >= 4 => {
                // ISO 639 language descriptor
                if language.is_none() {
                    language = parse_lang_code(&d[..3]);
                }
            }
            0x56 if stream_type == 0x06 && !d.is_empty() && d.len().is_multiple_of(5) => {
                // DVB teletext descriptor (TS-D14)
                if codec.is_none() {
                    codec = Some(CodecId::DvbTeletext);
                }
                if language.is_none() {
                    language = parse_lang_code(&d[..3]);
                }
                extradata.clear();
                for chunk in d.as_chunks::<5>().0 {
                    extradata.push(chunk[3]);
                    extradata.push(chunk[4]);
                }
            }
            0x59 if stream_type == 0x06 && d.len() >= 8 => {
                // DVB subtitling descriptor (TS-D14)
                if codec.is_none() {
                    codec = Some(CodecId::DvbSubtitle);
                }
                if language.is_none() {
                    language = parse_lang_code(&d[..3]);
                }
                let sub_type = d[3];
                let comp_page_hi = d[4];
                let comp_page_lo = d[5];
                let anc_page_hi = d[6];
                let anc_page_lo = d[7];
                extradata = vec![
                    comp_page_hi,
                    comp_page_lo,
                    anc_page_hi,
                    anc_page_lo,
                    sub_type,
                ];
            }
            0x6A if codec.is_none() => {
                codec = Some(CodecId::Ac3);
            }
            0x7A if codec.is_none() => {
                codec = Some(CodecId::Eac3);
            }
            0x7B if codec.is_none() => {
                codec = Some(CodecId::Dts);
            }
            0x7F if d.len() >= 2 && d[0] == 0x80 => {
                // Opus-in-TS extension descriptor (tag 0x80, channel_config_code)
                opus_channel_cfg = Some(d[1]);
            }
            _ => {}
        }
    }

    if has_opus_reg
        && let Some(cfg) = opus_channel_cfg
        && cfg <= 8
    {
        codec = Some(CodecId::Opus);
        let channels = if cfg == 0 { 2 } else { u16::from(cfg) };
        extradata = build_opus_head(channels);
        audio_params = Some(AudioParams {
            profile: None,
            sample_rate: 48_000,
            channels,
            bits_per_sample: None,
        });
    }

    // TS-D44: HDMV PMT hints until the first complete frame.
    if is_hdmv && codec == Some(CodecId::Dts) {
        use huitzil_core::AudioProfile::*;
        let profile = match stream_type {
            0x82 => Some(DtsCore),
            0x85 => Some(DtsHdHra),
            0x86 => Some(DtsHdMa),
            0xa2 => Some(DtsExpress),
            _ => None,
        };
        if let Some(profile) = profile {
            audio_params = Some(AudioParams {
                profile: Some(profile),
                sample_rate: 0,
                channels: 0,
                bits_per_sample: None,
            });
        }
    }
    let needs_sniff = codec.is_none()
        && (stream_type == 0x06 || (!is_hdmv && matches!(stream_type, 0x82 | 0x83 | 0x85 | 0x8A)));

    let final_codec = codec.unwrap_or(CodecId::BinData);
    let kind = codec_to_kind(final_codec);
    let nal_format = match final_codec {
        CodecId::H264 | CodecId::Hevc => Some(NalFormat::AnnexB),
        _ => None,
    };

    let track = Track {
        block_addition_mappings: Vec::new(),
        id: u32::from(pid),
        kind,
        time_base: huitzil_core::Rational::new(1, 90_000),
        codec: CodecConfig {
            codec: final_codec,
            extradata,
            video: None,
            audio: audio_params,
            nal_format,
        },
        language,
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
    };

    PmtEs {
        pid,
        stream_type,
        track,
        has_ac3_core,
        needs_sniff,
    }
}

pub(crate) fn codec_to_kind(codec: CodecId) -> TrackKind {
    match codec {
        CodecId::H264
        | CodecId::Hevc
        | CodecId::Av1
        | CodecId::Vp9
        | CodecId::Vp8
        | CodecId::Theora
        | CodecId::Mjpeg
        | CodecId::MsMpeg4V3
        | CodecId::Wmv3
        | CodecId::Mpeg1Video
        | CodecId::Mpeg2Video
        | CodecId::Mpeg4Visual
        | CodecId::Vc1 => TrackKind::Video,
        CodecId::Aac
        | CodecId::AacLatm
        | CodecId::Ac3
        | CodecId::Eac3
        | CodecId::Opus
        | CodecId::Flac
        | CodecId::Vorbis
        | CodecId::Mlp
        | CodecId::Alac
        | CodecId::Pcm { .. }
        | CodecId::PcmS8
        | CodecId::Mp1
        | CodecId::Mp2
        | CodecId::Mp3
        | CodecId::Dts
        | CodecId::TrueHd
        | CodecId::PcmBluray => TrackKind::Audio,
        CodecId::DvbSubtitle
        | CodecId::DvbTeletext
        | CodecId::HdmvPgs
        | CodecId::HdmvText
        | CodecId::SubRip
        | CodecId::Ass
        | CodecId::WebVtt
        | CodecId::DvdSubtitle
        | CodecId::Cea608 => TrackKind::Subtitle,
        CodecId::BinData
        | CodecId::Unknown(_)
        | CodecId::Png
        | CodecId::Gif
        | CodecId::Tiff
        | CodecId::Ttf
        | CodecId::Otf => TrackKind::Other,
    }
}

fn parse_lang_code(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 3 || bytes.iter().all(|&b| b == 0) {
        return None;
    }
    if bytes[..3].iter().all(|&b| b.is_ascii_graphic()) {
        String::from_utf8(bytes[..3].to_vec()).ok()
    } else {
        None
    }
}

/// Synthesizes a 19-byte RFC 7845 `OpusHead` extradata block for Opus-in-TS (TS-D11 / TS-B11).
fn build_opus_head(channels: u16) -> Vec<u8> {
    let ch = (channels.min(255)) as u8;
    let mut head = Vec::with_capacity(19);
    head.extend_from_slice(b"OpusHead");
    head.push(1); // version
    head.push(ch); // channel count
    head.extend_from_slice(&0u16.to_le_bytes()); // pre-skip
    head.extend_from_slice(&48_000u32.to_le_bytes()); // input sample rate
    head.extend_from_slice(&0i16.to_le_bytes()); // output gain
    head.push(if ch <= 2 { 0 } else { 1 }); // channel mapping family
    head
}

#[test]
fn hdmv_dts_profiles() {
    use huitzil_core::AudioProfile::*;
    for (kind, expected) in [
        (0x82, DtsCore),
        (0x85, DtsHdHra),
        (0x86, DtsHdMa),
        (0xa2, DtsExpress),
    ] {
        assert_eq!(
            build_pmt_es(42, kind, true, &[])
                .track
                .codec
                .audio
                .unwrap()
                .profile,
            Some(expected)
        );
        assert!(
            build_pmt_es(42, kind, false, &[])
                .track
                .codec
                .audio
                .is_none()
        );
    }
}

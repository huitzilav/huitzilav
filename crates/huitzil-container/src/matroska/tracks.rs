// SPDX-License-Identifier: MPL-2.0
//! Matroska `Tracks` / `TrackEntry` parsing, codec mapping, extradata conversion,
//! and `ContentEncoding` decoding (MKV-D10..MKV-D17).

use std::collections::HashSet;

use huitzil_core::{
    AudioParams, CodecConfig, CodecId, ColorInfo, ContentLightLevel, Diagnostic, Limits,
    MasteringDisplay, NalFormat, Rational, Track, TrackKind, VideoParams,
};

use super::duration::{VorbisState, aac_frame_samples_from_asc};
use super::ebml::{
    EbmlCursor, ID_AUDIO, ID_BIT_DEPTH, ID_BLOCK_ADD_ID_EXTRA_DATA, ID_BLOCK_ADD_ID_TYPE,
    ID_BLOCK_ADD_ID_VALUE, ID_BLOCK_ADDITION_MAPPING, ID_CHANNELS, ID_CODEC_DELAY, ID_CODEC_ID,
    ID_CODEC_PRIVATE, ID_COLOUR, ID_CONTENT_COMP_ALGO, ID_CONTENT_COMP_SETTINGS,
    ID_CONTENT_COMPRESSION, ID_CONTENT_ENCODING, ID_CONTENT_ENCODING_ORDER,
    ID_CONTENT_ENCODING_SCOPE, ID_CONTENT_ENCODING_TYPE, ID_CONTENT_ENCODINGS, ID_CRC32,
    ID_DEFAULT_DURATION, ID_DISPLAY_HEIGHT, ID_DISPLAY_UNIT, ID_DISPLAY_WIDTH, ID_FIELD_ORDER,
    ID_FLAG_COMMENTARY, ID_FLAG_DEFAULT, ID_FLAG_FORCED, ID_FLAG_HEARING_IMPAIRED,
    ID_FLAG_INTERLACED, ID_FLAG_ORIGINAL, ID_FLAG_VISUAL_IMPAIRED, ID_LANGUAGE, ID_LUMINANCE_MAX,
    ID_LUMINANCE_MIN, ID_MASTERING_METADATA, ID_MATRIX_COEFFICIENTS, ID_MAX_CLL, ID_MAX_FALL,
    ID_OUTPUT_SAMPLING_FREQUENCY, ID_PIXEL_CROP_BOTTOM, ID_PIXEL_CROP_LEFT, ID_PIXEL_CROP_RIGHT,
    ID_PIXEL_CROP_TOP, ID_PIXEL_HEIGHT, ID_PIXEL_WIDTH, ID_PRIMARIES, ID_PRIMARY_B_X,
    ID_PRIMARY_B_Y, ID_PRIMARY_G_X, ID_PRIMARY_G_Y, ID_PRIMARY_R_X, ID_PRIMARY_R_Y, ID_PROJECTION,
    ID_PROJECTION_POSE_ROLL, ID_RANGE, ID_SAMPLING_FREQUENCY, ID_SEEK_PREROLL, ID_TRACK_ENTRY,
    ID_TRACK_NAME, ID_TRACK_NUMBER, ID_TRACK_TIMESTAMP_SCALE, ID_TRACK_TYPE,
    ID_TRANSFER_CHARACTERISTICS, ID_VIDEO, ID_VOID, ID_WHITE_POINT_X, ID_WHITE_POINT_Y,
    parse_float, parse_string, parse_uint,
};

/// A single supported `ContentEncoding` layer on a track (MKV-B17).
#[derive(Debug, Clone)]
pub(crate) struct ContentEncoding {
    pub(crate) order: u64,
    /// Bit 1 = frames, bit 2 = CodecPrivate. Default = 1.
    pub(crate) scope: u64,
    pub(crate) algo: ContentCompAlgo,
}

#[derive(Debug, Clone)]
pub(crate) enum ContentCompAlgo {
    Zlib,
    HeaderStripping(Vec<u8>),
}

/// Post-seek TrueHD/MLP major-sync wait state (MKV-B33).
#[derive(Debug, Clone, Copy)]
pub(crate) struct TrueHdSyncWait {
    pub(crate) dropped: usize,
    pub(crate) first_pts: Option<i64>,
    pub(crate) first_dts: Option<i64>,
    pub(crate) first_pos: Option<u64>,
}

/// Internal per-track runtime state.
#[derive(Debug, Clone)]
pub(crate) struct TrackState {
    pub(crate) track: Track,
    pub(crate) track_number: u32,
    pub(crate) default_duration_ns: Option<u64>,
    pub(crate) delay_ticks: i64,
    pub(crate) output_sample_rate: u32,
    pub(crate) priming_samples: u32,
    pub(crate) priming_emitted: bool,
    /// Sorted in reverse `ContentEncodingOrder` (highest order decoded first).
    pub(crate) encodings: Vec<ContentEncoding>,
    pub(crate) vorbis: Option<VorbisState>,
    pub(crate) aac_frame_samples: u32,
    pub(crate) truehd_wait: Option<TrueHdSyncWait>,
    pub(crate) first_packet_seen: bool,
    /// MKV-D55. The blocks of this track say when a picture is decoded.
    pub(crate) decode_times: Option<super::vfw::DecodeTimes>,
}

impl TrackState {
    pub(crate) fn decode_frame_payload(
        &self,
        input: &[u8],
        max_size: usize,
    ) -> Result<Vec<u8>, DecodeEncodingError> {
        apply_encodings(&self.encodings, 1, input, max_size)
    }

    /// `at_start`: the first packet of the file comes next.
    pub(crate) fn reset_after_seek(&mut self, at_start: bool) {
        self.priming_emitted = !at_start;
        if let Some(v) = &mut self.vorbis {
            v.reset();
        }
        if matches!(self.track.codec.codec, CodecId::TrueHd | CodecId::Mlp) {
            self.truehd_wait = Some(TrueHdSyncWait {
                dropped: 0,
                first_pts: None,
                first_dts: None,
                first_pos: None,
            });
        } else {
            self.truehd_wait = None;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DecodeEncodingError {
    LimitExceeded(usize),
    DecompressFailed,
}

/// Decodes `ContentEncoding` layers matching `scope_bit` (`1` = frame, `2` = CodecPrivate)
/// in reverse `ContentEncodingOrder` (MKV-B17).
pub(crate) fn apply_encodings(
    encodings: &[ContentEncoding],
    scope_bit: u64,
    input: &[u8],
    max_size: usize,
) -> Result<Vec<u8>, DecodeEncodingError> {
    let mut current: Option<Vec<u8>> = None;
    for enc in encodings {
        if (enc.scope & scope_bit) == 0 {
            continue;
        }
        let src: &[u8] = current.as_deref().unwrap_or(input);
        match &enc.algo {
            ContentCompAlgo::HeaderStripping(prefix) => {
                let total = prefix.len().saturating_add(src.len());
                if total > max_size {
                    return Err(DecodeEncodingError::LimitExceeded(total));
                }
                let mut out = Vec::new();
                out.try_reserve_exact(total)
                    .map_err(|_| DecodeEncodingError::LimitExceeded(total))?;
                out.extend_from_slice(prefix);
                out.extend_from_slice(src);
                current = Some(out);
            }
            ContentCompAlgo::Zlib => {
                let out = miniz_oxide::inflate::decompress_to_vec_zlib_with_limit(src, max_size)
                    .map_err(|e| match e.status {
                        miniz_oxide::inflate::TINFLStatus::HasMoreOutput => {
                            DecodeEncodingError::LimitExceeded(max_size + 1)
                        }
                        _ => DecodeEncodingError::DecompressFailed,
                    })?;
                current = Some(out);
            }
        }
    }
    match current {
        Some(v) => Ok(v),
        None => {
            if input.len() > max_size {
                return Err(DecodeEncodingError::LimitExceeded(input.len()));
            }
            let mut out = Vec::new();
            out.try_reserve_exact(input.len())
                .map_err(|_| DecodeEncodingError::LimitExceeded(input.len()))?;
            out.extend_from_slice(input);
            Ok(out)
        }
    }
}

/// Errors from parsing the `Tracks` master element.
#[derive(Debug)]
pub(crate) enum TracksParseError {
    Malformed(&'static str),
    DuplicateTrackNumber(u32),
    ZeroTrackNumber,
}

/// Parses a `Tracks` master element payload into ordered `TrackState`s (MKV-B10..B17).
#[allow(clippy::too_many_arguments)]
pub(crate) fn parse_tracks(
    data: &[u8],
    timestamp_scale: u64,
    time_base: Rational,
    duration_ticks: Option<i64>,
    tracks_offset: u64,
    limits: &Limits,
    keep_unknown: bool,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<Vec<TrackState>, TracksParseError> {
    let mut cur = EbmlCursor::new(data);
    let mut seen_numbers: HashSet<u32> = HashSet::new();
    let mut result: Vec<TrackState> = Vec::new();

    while let Some(elem) = cur.next_element() {
        let (id, payload) = elem.map_err(|()| TracksParseError::Malformed("Tracks child"))?;
        match id {
            ID_VOID | ID_CRC32 => {}
            ID_TRACK_ENTRY => {
                if let Some(st) = parse_track_entry(
                    payload,
                    timestamp_scale,
                    time_base,
                    duration_ticks,
                    tracks_offset,
                    limits,
                    keep_unknown,
                    &mut seen_numbers,
                    diagnostics,
                )? {
                    if result.len() < limits.max_tracks {
                        result.push(st);
                    } else {
                        diagnostics.push(Diagnostic {
                            rule: "MKV-D37",
                            offset: tracks_offset,
                            track: Some(st.track_number),
                        });
                    }
                }
            }
            _ => {}
        }
    }

    Ok(result)
}

#[allow(clippy::too_many_arguments)]
fn parse_track_entry(
    data: &[u8],
    timestamp_scale: u64,
    time_base: Rational,
    duration_ticks: Option<i64>,
    tracks_offset: u64,
    limits: &Limits,
    keep_unknown: bool,
    seen_numbers: &mut HashSet<u32>,
    diagnostics: &mut Vec<Diagnostic>,
) -> Result<Option<TrackState>, TracksParseError> {
    let mut cur = EbmlCursor::new(data);

    let mut track_number: Option<u32> = None;
    let mut track_type: u64 = 0;
    let mut flag_default = true; // MKV-B13: defaults to true
    let mut flag_forced = false;
    let mut flag_hearing_impaired = false;
    let mut flag_visual_impaired = false;
    let mut flag_original = false;
    let mut flag_commentary = false;
    let mut default_duration_ns: Option<u64> = None;
    let mut track_timestamp_scale: f64 = 1.0;
    let mut name: Option<String> = None;
    let mut language_raw: Option<String> = None;
    let mut codec_id_str: Option<String> = None;
    let mut codec_private_raw: Vec<u8> = Vec::new();
    let mut codec_delay_ns: Option<u64> = None;
    let mut seek_preroll_ns: Option<u64> = None;
    let mut video_raw: Option<&[u8]> = None;
    let mut audio_raw: Option<&[u8]> = None;
    let mut encodings_raw: Option<&[u8]> = None;
    let mut dv_config: Option<Vec<u8>> = None;
    let mut mappings = Vec::new();

    while let Some(elem) = cur.next_element() {
        let (id, payload) = elem.map_err(|()| TracksParseError::Malformed("TrackEntry child"))?;
        match id {
            ID_VOID | ID_CRC32 => {}
            ID_TRACK_NUMBER => {
                let v =
                    parse_uint(payload).map_err(|()| TracksParseError::Malformed("TrackNumber"))?;
                let n = u32::try_from(v)
                    .map_err(|_| TracksParseError::Malformed("TrackNumber overflow"))?;
                track_number = Some(n);
            }
            ID_TRACK_TYPE => {
                track_type = parse_uint(payload).unwrap_or(0);
            }
            ID_FLAG_DEFAULT => {
                flag_default = if payload.is_empty() {
                    true
                } else {
                    parse_uint(payload).unwrap_or(1) != 0
                };
            }
            ID_FLAG_FORCED => {
                flag_forced = parse_uint(payload).unwrap_or(0) != 0;
            }
            ID_FLAG_HEARING_IMPAIRED => {
                flag_hearing_impaired = parse_uint(payload).unwrap_or(0) != 0;
            }
            ID_FLAG_VISUAL_IMPAIRED => {
                flag_visual_impaired = parse_uint(payload).unwrap_or(0) != 0;
            }
            ID_FLAG_ORIGINAL => {
                flag_original = parse_uint(payload).unwrap_or(0) != 0;
            }
            ID_FLAG_COMMENTARY => {
                flag_commentary = parse_uint(payload).unwrap_or(0) != 0;
            }
            ID_DEFAULT_DURATION => {
                let v = parse_uint(payload).unwrap_or(0);
                if v > 0 {
                    default_duration_ns = Some(v);
                }
            }
            ID_TRACK_TIMESTAMP_SCALE => {
                if let Ok(f) = parse_float(payload) {
                    track_timestamp_scale = f;
                }
            }
            ID_TRACK_NAME => {
                let s = parse_string(payload);
                if !s.is_empty() {
                    name = Some(s);
                }
            }
            ID_LANGUAGE => {
                language_raw = Some(parse_string(payload));
            }
            ID_CODEC_ID => {
                codec_id_str = Some(parse_string(payload));
            }
            ID_CODEC_PRIVATE => {
                if payload.len() as u64 <= limits.max_packet_size {
                    codec_private_raw = payload.to_vec();
                }
            }
            ID_CODEC_DELAY => {
                if let Ok(v) = parse_uint(payload) {
                    codec_delay_ns = Some(v);
                }
            }
            ID_SEEK_PREROLL => {
                if let Ok(v) = parse_uint(payload) {
                    seek_preroll_ns = Some(v);
                }
            }
            ID_VIDEO => {
                video_raw = Some(payload);
            }
            ID_AUDIO => {
                audio_raw = Some(payload);
            }
            ID_CONTENT_ENCODINGS => {
                encodings_raw = Some(payload);
            }
            ID_BLOCK_ADDITION_MAPPING => {
                parse_block_addition_mapping(payload, &mut dv_config, &mut mappings)?;
            }
            _ => {}
        }
    }

    // MKV-B10: TrackNumber == 0 or duplicate is a data error.
    let tn = match track_number {
        Some(0) | None => return Err(TracksParseError::ZeroTrackNumber),
        Some(n) => n,
    };
    if !seen_numbers.insert(tn) {
        return Err(TracksParseError::DuplicateTrackNumber(tn));
    }

    // Decision 8 / MKV-B10: TrackTimestampScale != 1.0 -> skip track with diagnostic.
    if (track_timestamp_scale - 1.0).abs() > 1e-6 {
        diagnostics.push(Diagnostic {
            rule: "MKV-D10",
            offset: tracks_offset,
            track: Some(tn),
        });
        return Ok(None);
    }

    let Some(codec_str) = codec_id_str.as_deref() else {
        return Ok(None);
    };

    // Decision 8 / MKV-B11: V_PRORES and D_WEBVTT* -> skip track with diagnostic.
    if !keep_unknown && (codec_str == "V_PRORES" || codec_str.starts_with("D_WEBVTT")) {
        diagnostics.push(Diagnostic {
            rule: "MKV-D11",
            offset: tracks_offset,
            track: Some(tn),
        });
        return Ok(None);
    }

    // MKV-B10: TrackType + CodecID prefix matching.
    let kind = match track_type {
        1 if codec_str.starts_with('V') => TrackKind::Video,
        2 if codec_str.starts_with('A') => TrackKind::Audio,
        17 if codec_str.starts_with('S') || codec_str.starts_with('D') => TrackKind::Subtitle,
        33 if codec_str.starts_with('S') || codec_str.starts_with('D') => {
            if is_known_subtitle_codec(codec_str) {
                TrackKind::Subtitle
            } else {
                TrackKind::Other
            }
        }
        1 if keep_unknown => TrackKind::Video,
        2 if keep_unknown => TrackKind::Audio,
        _ if keep_unknown => TrackKind::Other,
        _ => return Ok(None),
    };

    // MKV-B17 / Decision 7: ContentEncodings
    let mut encodings = Vec::new();
    if let Some(enc_data) = encodings_raw {
        match parse_content_encodings(enc_data) {
            Ok(mut list) => {
                // Reverse ContentEncodingOrder (highest order decoded first).
                list.sort_by_key(|a| std::cmp::Reverse(a.order));
                encodings = list;
            }
            Err(()) => {
                // Unsupported encoding (encryption or unsupported algo) -> skip track with diagnostic.
                diagnostics.push(Diagnostic {
                    rule: "MKV-D17",
                    offset: tracks_offset,
                    track: Some(tn),
                });
                return Ok(None);
            }
        }
    }

    // Decode CodecPrivate if any encoding has scope bit 2 (MKV-B17).
    let codec_private =
        if !codec_private_raw.is_empty() && encodings.iter().any(|e| (e.scope & 2) != 0) {
            match apply_encodings(
                &encodings,
                2,
                &codec_private_raw,
                limits.max_packet_size as usize,
            ) {
                Ok(v) => v,
                Err(_) => {
                    diagnostics.push(Diagnostic {
                        rule: "MKV-D17",
                        offset: tracks_offset,
                        track: Some(tn),
                    });
                    return Ok(None);
                }
            }
        } else {
            codec_private_raw
        };

    // Parse Video / Audio sub-elements.
    let mut video_params: Option<VideoParams> = None;
    let mut default_square = false;
    if kind == TrackKind::Video {
        let vp = match video_raw {
            Some(vdata) => match parse_video_element(vdata, default_duration_ns, dv_config.clone())
            {
                Ok((vp, implicit)) => {
                    default_square = implicit;
                    vp
                }
                Err(()) => {
                    // Decision 8 / MKV-B14: non-zero PixelCrop* -> skip track with diagnostic.
                    diagnostics.push(Diagnostic {
                        rule: "MKV-D14",
                        offset: tracks_offset,
                        track: Some(tn),
                    });
                    return Ok(None);
                }
            },
            None => VideoParams {
                width: 0,
                height: 0,
                color: None,
                mastering_display: None,
                content_light: None,
                dolby_vision_config: dv_config.clone(),
                frame_rate: default_duration_ns.and_then(frame_rate_from_default_duration),
                field_order: None,
                sample_aspect_ratio: None,
                rotation_degrees: None,
                fourcc: None,
            },
        };
        video_params = Some(vp);
    }

    let mut audio_params: Option<AudioParams> = None;
    let mut output_sample_rate: u32 = 8000;
    let mut bit_depth: Option<u8> = None;
    if kind == TrackKind::Audio {
        let (sr, out_sr, ch, bd) = match audio_raw {
            Some(adata) => parse_audio_element(adata),
            None => (8000, 8000, 1, None),
        };
        output_sample_rate = if codec_str == "A_OPUS" {
            48_000
        } else {
            out_sr
        };
        bit_depth = bd;
        audio_params = Some(AudioParams {
            // MKV-D41
            profile: match codec_str {
                "A_DTS/EXPRESS" => Some(huitzil_core::AudioProfile::DtsExpress),
                // MKV-D42: TrueHD and E-AC-3 need packet data.
                "A_DTS/LOSSLESS" => Some(huitzil_core::AudioProfile::DtsHdMa),
                "A_DTS" => crate::dts_profile(&codec_private),
                _ => None,
            },
            sample_rate: if codec_str == "A_OPUS" { 48_000 } else { sr },
            channels: ch,
            bits_per_sample: bd,
        });
    }

    // MKV-B11: CodecID mapping.
    let Some(codec_id) = map_codec_id(codec_str, &codec_private, bit_depth)
        .or_else(|| keep_unknown.then_some(CodecId::Unknown([0; 4])))
    else {
        diagnostics.push(Diagnostic {
            rule: "MKV-D11",
            offset: tracks_offset,
            track: Some(tn),
        });
        return Ok(None);
    };

    // MKV-B12: CodecPrivate -> extradata conversion.
    let extradata = convert_codec_private(
        codec_str,
        &codec_private,
        &mut video_params,
        &mut audio_params,
    );

    if let Some(video) = &mut video_params {
        // MKV-D45. Apply the square-pixel default after explicit stream values.
        crate::video_stream::fill_config(video, codec_id, &extradata);
        if default_square {
            video.sample_aspect_ratio.get_or_insert(Rational::new(1, 1));
        }
    }
    // Decision 3: nal_format is LengthPrefixed(n) for avcC/hvcC CodecPrivate.
    let nal_format = match codec_id {
        CodecId::H264 if extradata.len() >= 5 => {
            let n = (extradata[4] & 0x03) + 1;
            Some(NalFormat::LengthPrefixed(n))
        }
        CodecId::Hevc if extradata.len() >= 22 => {
            let n = (extradata[21] & 0x03) + 1;
            Some(NalFormat::LengthPrefixed(n))
        }
        _ => None,
    };

    // MKV-B13: Language defaults to "eng", "und" omitted.
    let language = match language_raw.as_deref() {
        None | Some("") => Some("eng".to_string()),
        Some("und") => None,
        Some(s) => Some(s.to_string()),
    };

    // MKV-B15 & MKV-B27: CodecDelay -> delay_ticks & priming_samples.
    let delay_ns = codec_delay_ns.unwrap_or(0);
    let delay_ticks = if delay_ns > 0 && timestamp_scale > 0 {
        ((u128::from(delay_ns) + u128::from(timestamp_scale) / 2) / u128::from(timestamp_scale))
            as i64
    } else {
        0
    };
    let priming_samples = if kind == TrackKind::Audio && delay_ns > 0 && output_sample_rate > 0 {
        ((u128::from(delay_ns) * u128::from(output_sample_rate) + 500_000_000) / 1_000_000_000)
            as u32
    } else {
        0
    };

    let vorbis = if codec_id == CodecId::Vorbis {
        VorbisState::from_codec_private(&extradata)
    } else {
        None
    };
    let aac_frame_samples = if codec_id == CodecId::Aac {
        aac_frame_samples_from_asc(&extradata)
    } else {
        1024
    };

    let decode_times = (codec_str == "V_MS/VFW/FOURCC")
        .then(|| super::vfw::DecodeTimes::new(codec_id, &extradata));

    let track = Track {
        block_addition_mappings: mappings,
        id: tn,
        kind,
        time_base,
        codec: CodecConfig {
            codec: codec_id,
            extradata,
            video: video_params,
            audio: audio_params,
            nal_format,
        },
        language,
        default: flag_default,
        duration: duration_ticks,
        name,
        forced: flag_forced,
        hearing_impaired: flag_hearing_impaired,
        visual_impaired: flag_visual_impaired,
        original: flag_original,
        commentary: flag_commentary,
        codec_delay_ns,
        seek_preroll_ns,
    };

    Ok(Some(TrackState {
        track,
        track_number: tn,
        default_duration_ns,
        delay_ticks,
        output_sample_rate,
        priming_samples,
        priming_emitted: false,
        encodings,
        vorbis,
        aac_frame_samples,
        truehd_wait: None,
        first_packet_seen: false,
        decode_times,
    }))
}

fn is_known_subtitle_codec(codec_str: &str) -> bool {
    matches!(
        codec_str,
        "S_TEXT/UTF8"
            | "S_TEXT/ASCII"
            | "S_TEXT/ASS"
            | "S_TEXT/SSA"
            | "S_ASS"
            | "S_SSA"
            | "S_TEXT/WEBVTT"
            | "S_VOBSUB"
            | "S_HDMV/PGS"
            | "S_DVBSUB"
            | "S_HDMV/TEXTST"
    )
}

fn map_codec_id(codec_str: &str, cp: &[u8], bit_depth: Option<u8>) -> Option<CodecId> {
    match codec_str {
        // Video
        "V_MPEG4/ISO/AVC" => Some(CodecId::H264),
        "V_MPEGH/ISO/HEVC" => Some(CodecId::Hevc),
        "V_AV1" => Some(CodecId::Av1),
        "V_VP9" => Some(CodecId::Vp9),
        "V_VP8" => Some(CodecId::Vp8),
        "V_MPEG2" => Some(CodecId::Mpeg2Video),
        "V_MPEG1" => Some(CodecId::Mpeg1Video),
        "V_MPEG4/ISO/ASP" | "V_MPEG4/ISO/SP" | "V_MPEG4/ISO/AP" => Some(CodecId::Mpeg4Visual),
        "V_MPEG4/MS/V3" => Some(CodecId::MsMpeg4V3),
        "V_THEORA" => Some(CodecId::Theora),
        "V_MJPEG" => Some(CodecId::Mjpeg),
        "V_MS/VFW/FOURCC" => {
            if cp.len() < 20 {
                return None;
            }
            match &cp[16..20] {
                b"XVID" | b"DIVX" | b"DX50" | b"FMP4" | b"xvid" | b"divx" => {
                    Some(CodecId::Mpeg4Visual)
                }
                b"WVC1" => Some(CodecId::Vc1),
                b"WMV3" => Some(CodecId::Wmv3),
                b"H264" | b"AVC1" | b"avc1" => Some(CodecId::H264),
                b"DIV3" => Some(CodecId::MsMpeg4V3),
                _ => None,
            }
        }
        // Audio
        s if s.starts_with("A_AAC") => Some(CodecId::Aac),
        "A_AC3" => Some(CodecId::Ac3),
        "A_EAC3" => Some(CodecId::Eac3),
        s if s.starts_with("A_DTS") => Some(CodecId::Dts),
        "A_TRUEHD" => Some(CodecId::TrueHd),
        "A_MLP" => Some(CodecId::Mlp),
        "A_FLAC" => Some(CodecId::Flac),
        "A_OPUS" => Some(CodecId::Opus),
        "A_VORBIS" => Some(CodecId::Vorbis),
        "A_MPEG/L3" => Some(CodecId::Mp3),
        "A_MPEG/L2" => Some(CodecId::Mp2),
        "A_MPEG/L1" => Some(CodecId::Mp1),
        "A_ALAC" => Some(CodecId::Alac),
        "A_PCM/INT/LIT" => Some(CodecId::Pcm {
            bits: bit_depth.unwrap_or(16),
            float: false,
            big_endian: false,
        }),
        "A_PCM/INT/BIG" => Some(CodecId::Pcm {
            bits: bit_depth.unwrap_or(16),
            float: false,
            big_endian: true,
        }),
        "A_PCM/FLOAT/IEEE" => Some(CodecId::Pcm {
            bits: bit_depth.unwrap_or(32),
            float: true,
            big_endian: false,
        }),
        "A_MS/ACM" => {
            if cp.len() < 2 {
                return None;
            }
            let tag = u16::from_le_bytes([cp[0], cp[1]]);
            match tag {
                0x2000 => Some(CodecId::Ac3),
                0x2001 => Some(CodecId::Dts),
                0x0055 => Some(CodecId::Mp3),
                0x0050 => Some(CodecId::Mp2),
                0x00FF | 0x1610 => Some(CodecId::Aac),
                _ => None,
            }
        }
        // Subtitles
        "S_TEXT/UTF8" | "S_TEXT/ASCII" => Some(CodecId::SubRip),
        "S_TEXT/ASS" | "S_TEXT/SSA" | "S_ASS" | "S_SSA" => Some(CodecId::Ass),
        "S_TEXT/WEBVTT" => Some(CodecId::WebVtt),
        "S_VOBSUB" => Some(CodecId::DvdSubtitle),
        "S_HDMV/PGS" => Some(CodecId::HdmvPgs),
        "S_DVBSUB" => Some(CodecId::DvbSubtitle),
        "S_HDMV/TEXTST" => Some(CodecId::HdmvText),
        _ => None,
    }
}

fn convert_codec_private(
    codec_str: &str,
    cp: &[u8],
    video_params: &mut Option<VideoParams>,
    audio_params: &mut Option<AudioParams>,
) -> Vec<u8> {
    match codec_str {
        "V_VP8" | "V_VP9" => Vec::new(),
        "A_FLAC" => {
            if cp.len() >= 42 && &cp[0..4] == b"fLaC" && (cp[4] & 0x7F) == 0 {
                let len =
                    (usize::from(cp[5]) << 16) | (usize::from(cp[6]) << 8) | usize::from(cp[7]);
                if len >= 34 && cp.len() >= 8 + 34 {
                    return cp[8..42].to_vec();
                }
            }
            cp.to_vec()
        }
        "A_ALAC" => {
            if cp.is_empty() {
                return Vec::new();
            }
            let total_len = (12u32).saturating_add(cp.len() as u32);
            let mut out = Vec::with_capacity(12 + cp.len());
            out.extend_from_slice(&total_len.to_be_bytes());
            out.extend_from_slice(b"alac");
            out.extend_from_slice(&[0, 0, 0, 0]);
            out.extend_from_slice(cp);
            out
        }
        "V_MS/VFW/FOURCC" => {
            if let Some(vp) = video_params.as_mut()
                && let Some(tag) = cp.get(16..20).and_then(|s| s.try_into().ok())
            {
                vp.fourcc = Some(tag);
            }
            if cp.len() > 40 {
                cp[40..].to_vec()
            } else {
                Vec::new()
            }
        }
        "A_MS/ACM" => {
            if cp.len() >= 18 {
                let bits = u16::from_le_bytes([cp[14], cp[15]]);
                if bits > 0
                    && let Some(ap) = audio_params
                    && ap.bits_per_sample.is_none()
                {
                    ap.bits_per_sample = u8::try_from(bits).ok();
                }
                let cb_size = usize::from(u16::from_le_bytes([cp[16], cp[17]]));
                let end = (18 + cb_size).min(cp.len());
                cp[18..end].to_vec()
            } else {
                Vec::new()
            }
        }
        "S_VOBSUB" => {
            // Extract canvas `size: WxH` if present.
            if let Ok(text) = std::str::from_utf8(cp) {
                for line in text.lines() {
                    if let Some(rest) = line.trim().strip_prefix("size:") {
                        let mut parts = rest.trim().split('x');
                        if let (Some(ws), Some(hs)) = (parts.next(), parts.next())
                            && let (Ok(w), Ok(h)) =
                                (ws.trim().parse::<u16>(), hs.trim().parse::<u16>())
                        {
                            *video_params = Some(VideoParams {
                                width: w,
                                height: h,
                                color: None,
                                mastering_display: None,
                                content_light: None,
                                dolby_vision_config: None,
                                frame_rate: None,
                                field_order: None,
                                sample_aspect_ratio: None,
                                rotation_degrees: None,
                                fourcc: None,
                            });
                            break;
                        }
                    }
                }
            }
            cp.to_vec()
        }
        _ => cp.to_vec(),
    }
}

fn parse_content_encodings(data: &[u8]) -> Result<Vec<ContentEncoding>, ()> {
    let mut cur = EbmlCursor::new(data);
    let mut list = Vec::new();
    while let Some(elem) = cur.next_element() {
        let (id, payload) = elem?;
        if id == ID_CONTENT_ENCODING {
            list.push(parse_single_content_encoding(payload)?);
        }
    }
    Ok(list)
}

fn parse_single_content_encoding(data: &[u8]) -> Result<ContentEncoding, ()> {
    let mut cur = EbmlCursor::new(data);
    let mut order: u64 = 0;
    let mut scope: u64 = 1; // Default scope = 1 (all frame contents)
    let mut enc_type: u64 = 0; // Default = 0 (compression)
    let mut comp_algo: u64 = 0; // Default = 0 (zlib)
    let mut comp_settings: Vec<u8> = Vec::new();

    while let Some(elem) = cur.next_element() {
        let (id, payload) = elem?;
        match id {
            ID_CONTENT_ENCODING_ORDER => order = parse_uint(payload).unwrap_or(0),
            ID_CONTENT_ENCODING_SCOPE => scope = parse_uint(payload).unwrap_or(1),
            ID_CONTENT_ENCODING_TYPE => enc_type = parse_uint(payload).unwrap_or(0),
            ID_CONTENT_COMPRESSION => {
                let mut ccur = EbmlCursor::new(payload);
                while let Some(celem) = ccur.next_element() {
                    let (cid, cpay) = celem?;
                    match cid {
                        ID_CONTENT_COMP_ALGO => comp_algo = parse_uint(cpay).unwrap_or(0),
                        ID_CONTENT_COMP_SETTINGS => comp_settings = cpay.to_vec(),
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }

    if enc_type != 0 {
        return Err(());
    }
    let algo = match comp_algo {
        0 => ContentCompAlgo::Zlib,
        3 => ContentCompAlgo::HeaderStripping(comp_settings),
        _ => return Err(()),
    };
    Ok(ContentEncoding { order, scope, algo })
}

fn parse_block_addition_mapping(
    data: &[u8],
    dv_config: &mut Option<Vec<u8>>,
    mappings: &mut Vec<huitzil_core::BlockAdditionMapping>,
) -> Result<(), TracksParseError> {
    let mut cur = EbmlCursor::new(data);
    let mut id_value: Option<u64> = None;
    let mut id_type: Option<u64> = None;
    let mut extra_data = None;

    while let Some(Ok((id, payload))) = cur.next_element() {
        match id {
            ID_BLOCK_ADD_ID_VALUE => id_value = parse_uint(payload).ok(),
            ID_BLOCK_ADD_ID_TYPE => id_type = parse_uint(payload).ok(),
            ID_BLOCK_ADD_ID_EXTRA_DATA => extra_data = Some(payload),
            _ => {}
        }
    }

    let alloc = |_| TracksParseError::Malformed("mapping allocation");
    let mut bytes = Vec::new();
    if let Some(data) = extra_data {
        bytes.try_reserve_exact(data.len()).map_err(alloc)?;
        bytes.extend_from_slice(data);
    }
    if matches!(id_type, Some(0x6476_6343 | 0x6476_7643)) && extra_data.is_some() {
        *dv_config = Some(std::mem::take(&mut bytes));
    }
    mappings.try_reserve(1).map_err(alloc)?;
    mappings.push(huitzil_core::BlockAdditionMapping {
        id: id_value.unwrap_or_default(),
        mapping_type: id_type.unwrap_or_default(),
        extra_data: bytes,
    });
    Ok(())
}

fn parse_video_element(
    data: &[u8],
    default_duration_ns: Option<u64>,
    dv_config: Option<Vec<u8>>,
) -> Result<(VideoParams, bool), ()> {
    let mut cur = EbmlCursor::new(data);
    let mut flag = None;
    let mut order = None;
    let mut pixel_w: u16 = 0;
    let mut pixel_h: u16 = 0;
    let mut display_w: Option<u64> = None;
    let mut display_h: Option<u64> = None;
    let mut display_unit: u64 = 0;
    let mut color: Option<ColorInfo> = None;
    let mut mastering: Option<MasteringDisplay> = None;
    let mut cll: Option<ContentLightLevel> = None;
    let mut rotation: Option<u16> = None;

    while let Some(Ok((id, payload))) = cur.next_element() {
        match id {
            ID_FLAG_INTERLACED => flag = parse_uint(payload).ok(),
            ID_FIELD_ORDER => order = parse_uint(payload).ok(),
            ID_PIXEL_WIDTH => {
                pixel_w = parse_uint(payload).unwrap_or(0).min(u64::from(u16::MAX)) as u16
            }
            ID_PIXEL_HEIGHT => {
                pixel_h = parse_uint(payload).unwrap_or(0).min(u64::from(u16::MAX)) as u16
            }
            ID_PIXEL_CROP_BOTTOM | ID_PIXEL_CROP_TOP | ID_PIXEL_CROP_LEFT | ID_PIXEL_CROP_RIGHT => {
                if parse_uint(payload).unwrap_or(0) != 0 {
                    return Err(());
                }
            }
            ID_DISPLAY_WIDTH => display_w = parse_uint(payload).ok().filter(|&v| v > 0),
            ID_DISPLAY_HEIGHT => display_h = parse_uint(payload).ok().filter(|&v| v > 0),
            ID_DISPLAY_UNIT => display_unit = parse_uint(payload).unwrap_or(0),
            ID_COLOUR => {
                let (c, m, l) = parse_colour_element(payload);
                color = c;
                mastering = m;
                cll = l;
            }
            ID_PROJECTION => {
                let mut pcur = EbmlCursor::new(payload);
                while let Some(Ok((pid, ppay))) = pcur.next_element() {
                    if pid == ID_PROJECTION_POSE_ROLL
                        && let Ok(roll) = parse_float(ppay)
                        && roll.is_finite()
                    {
                        let deg = ((-roll).rem_euclid(360.0)).round() as u16 % 360;
                        if matches!(deg, 90 | 180 | 270) {
                            rotation = Some(deg);
                        }
                    }
                }
            }
            _ => {}
        }
    }

    // MKV-B14: SAR derivation from DisplayWidth, DisplayHeight, DisplayUnit.
    let default_square = pixel_w > 0
        && pixel_h > 0
        && display_unit == 0
        && display_w.is_none()
        && display_h.is_none();
    let sar = if pixel_w > 0 && pixel_h > 0 && !default_square {
        let (dw, dh) = match display_unit {
            0 => (
                display_w.unwrap_or(u64::from(pixel_w)),
                display_h.unwrap_or(u64::from(pixel_h)),
            ),
            1..=3 => match (display_w, display_h) {
                (Some(w), Some(h)) => (w, h),
                _ => (0, 0),
            },
            _ => (0, 0),
        };
        if dw > 0 && dh > 0 {
            let num = dw.saturating_mul(u64::from(pixel_h));
            let den = dh.saturating_mul(u64::from(pixel_w));
            let g = crate::gcd_u64(num, den).max(1);
            let rn = (num / g).min(u64::from(u32::MAX)) as u32;
            let rd = (den / g).min(u64::from(u32::MAX)) as u32;
            if rn > 0 && rd > 0 {
                Some(Rational::new(rn, rd))
            } else {
                None
            }
        } else {
            None
        }
    } else {
        None
    };

    Ok((
        VideoParams {
            width: pixel_w,
            height: pixel_h,
            color,
            mastering_display: mastering,
            content_light: cll,
            dolby_vision_config: dv_config,
            frame_rate: default_duration_ns.and_then(frame_rate_from_default_duration),
            // MKV-D40. FieldOrder applies only when FlagInterlaced is 1.
            field_order: match flag {
                Some(2) => Some(huitzil_core::FieldOrder::Progressive),
                Some(1) => Some(match order {
                    Some(0) => huitzil_core::FieldOrder::Progressive,
                    Some(1 | 9) => huitzil_core::FieldOrder::TopFirst,
                    Some(6 | 14) => huitzil_core::FieldOrder::BottomFirst,
                    _ => huitzil_core::FieldOrder::Interlaced,
                }),
                _ => None,
            },
            sample_aspect_ratio: sar,
            rotation_degrees: rotation,
            fourcc: None,
        },
        default_square,
    ))
}

fn parse_colour_element(
    data: &[u8],
) -> (
    Option<ColorInfo>,
    Option<MasteringDisplay>,
    Option<ContentLightLevel>,
) {
    let mut cur = EbmlCursor::new(data);
    let mut primaries: u16 = 2;
    let mut transfer: u16 = 2;
    let mut matrix: u16 = 2;
    let mut full_range: Option<bool> = None;
    let mut has_color = false;
    let mut max_cll: Option<u16> = None;
    let mut max_fall: Option<u16> = None;
    let mut mastering: Option<MasteringDisplay> = None;

    while let Some(Ok((id, payload))) = cur.next_element() {
        match id {
            ID_PRIMARIES => {
                primaries = parse_uint(payload).unwrap_or(2) as u16;
                has_color = true;
            }
            ID_TRANSFER_CHARACTERISTICS => {
                transfer = parse_uint(payload).unwrap_or(2) as u16;
                has_color = true;
            }
            ID_MATRIX_COEFFICIENTS => {
                matrix = parse_uint(payload).unwrap_or(2) as u16;
                has_color = true;
            }
            ID_RANGE => match parse_uint(payload).unwrap_or(0) {
                1 => {
                    full_range = Some(false);
                    has_color = true;
                }
                2 => {
                    full_range = Some(true);
                    has_color = true;
                }
                _ => {}
            },
            ID_MAX_CLL => {
                max_cll = parse_uint(payload)
                    .ok()
                    .map(|v| v.min(u64::from(u16::MAX)) as u16)
            }
            ID_MAX_FALL => {
                max_fall = parse_uint(payload)
                    .ok()
                    .map(|v| v.min(u64::from(u16::MAX)) as u16)
            }
            ID_MASTERING_METADATA => mastering = parse_mastering_metadata(payload),
            _ => {}
        }
    }

    let color = if has_color {
        Some(ColorInfo {
            primaries,
            transfer,
            matrix,
            full_range,
        })
    } else {
        None
    };
    let cll = match (max_cll, max_fall) {
        (Some(c), Some(f)) => Some(ContentLightLevel {
            max_cll: c,
            max_fall: f,
        }),
        (Some(c), None) => Some(ContentLightLevel {
            max_cll: c,
            max_fall: 0,
        }),
        _ => None,
    };
    (color, mastering, cll)
}

fn parse_mastering_metadata(data: &[u8]) -> Option<MasteringDisplay> {
    let mut cur = EbmlCursor::new(data);
    let mut rx: Option<f64> = None;
    let mut ry: Option<f64> = None;
    let mut gx: Option<f64> = None;
    let mut gy: Option<f64> = None;
    let mut bx: Option<f64> = None;
    let mut by: Option<f64> = None;
    let mut wx: Option<f64> = None;
    let mut wy: Option<f64> = None;
    let mut lmax: f64 = 0.0;
    let mut lmin: f64 = 0.0;

    while let Some(Ok((id, payload))) = cur.next_element() {
        let Ok(v) = parse_float(payload) else {
            continue;
        };
        if !v.is_finite() {
            continue;
        }
        match id {
            ID_PRIMARY_R_X => rx = Some(v),
            ID_PRIMARY_R_Y => ry = Some(v),
            ID_PRIMARY_G_X => gx = Some(v),
            ID_PRIMARY_G_Y => gy = Some(v),
            ID_PRIMARY_B_X => bx = Some(v),
            ID_PRIMARY_B_Y => by = Some(v),
            ID_WHITE_POINT_X => wx = Some(v),
            ID_WHITE_POINT_Y => wy = Some(v),
            ID_LUMINANCE_MAX => lmax = v,
            ID_LUMINANCE_MIN => lmin = v,
            _ => {}
        }
    }

    let scale_c = |v: f64| -> u16 { (v * 50_000.0).round().clamp(0.0, f64::from(u16::MAX)) as u16 };
    let scale_l = |v: f64| -> u32 { (v * 10_000.0).round().clamp(0.0, f64::from(u32::MAX)) as u32 };

    Some(MasteringDisplay {
        primaries_xy: [
            (scale_c(gx?), scale_c(gy?)),
            (scale_c(bx?), scale_c(by?)),
            (scale_c(rx?), scale_c(ry?)),
        ],
        white_point_xy: (scale_c(wx?), scale_c(wy?)),
        max_luminance: scale_l(lmax),
        min_luminance: scale_l(lmin),
    })
}

fn parse_audio_element(data: &[u8]) -> (u32, u32, u16, Option<u8>) {
    let mut cur = EbmlCursor::new(data);
    let mut sf: f64 = 8000.0;
    let mut out_sf: Option<f64> = None;
    let mut channels: u16 = 1;
    let mut bit_depth: Option<u8> = None;

    while let Some(Ok((id, payload))) = cur.next_element() {
        match id {
            ID_SAMPLING_FREQUENCY => {
                if let Ok(f) = parse_float(payload)
                    && f.is_finite()
                    && f > 0.0
                {
                    sf = f;
                }
            }
            ID_OUTPUT_SAMPLING_FREQUENCY => {
                if let Ok(f) = parse_float(payload)
                    && f.is_finite()
                    && f > 0.0
                {
                    out_sf = Some(f);
                }
            }
            ID_CHANNELS => {
                if let Ok(c) = parse_uint(payload)
                    && c > 0
                {
                    channels = c.min(u64::from(u16::MAX)) as u16;
                }
            }
            ID_BIT_DEPTH => {
                if let Ok(b) = parse_uint(payload)
                    && b > 0
                    && b <= 255
                {
                    bit_depth = Some(b as u8);
                }
            }
            _ => {}
        }
    }

    let sr = sf.round() as u32;
    let out_sr = out_sf.map_or(sr, |f| f.round() as u32);
    (sr, out_sr, channels, bit_depth)
}

/// Derives a clean rational frame rate from `DefaultDuration` in nanoseconds (MKV-B14).
fn frame_rate_from_default_duration(ns: u64) -> Option<Rational> {
    if ns == 0 {
        return None;
    }
    crate::best_rate(|num, den| {
        let error = (u128::from(ns) * num).abs_diff(1_000_000_000 * den);
        (error < num).then_some(error)
    })
    .or_else(|| crate::reduced_rate(1_000_000_000, ns))
}

#[test]
fn oversized_default_duration() {
    assert_eq!(frame_rate_from_default_duration(u64::MAX), None);
}

#[test]
fn matroska_field_order() {
    use huitzil_core::FieldOrder::*;
    let parse = |bytes: &[u8]| {
        parse_video_element(bytes, None, None)
            .unwrap()
            .0
            .field_order
    };
    for (v, order) in [
        (0, Progressive),
        (1, TopFirst),
        (9, TopFirst),
        (6, BottomFirst),
        (14, BottomFirst),
        (2, Interlaced),
        (255, Interlaced),
    ] {
        assert_eq!(parse(&[0x9d, 0x81, v, 0x9a, 0x81, 1]), Some(order));
    }
    assert_eq!(parse(&[0x9a, 0x81, 1]), Some(Interlaced));
    assert_eq!(parse(&[0x9a, 0x81, 2, 0x9d, 0x81, 1]), Some(Progressive));
    assert_eq!(parse(&[0x9d, 0x81, 9]), None);
    assert_eq!(parse(&[0x9a, 0x82, 1]), None);
}

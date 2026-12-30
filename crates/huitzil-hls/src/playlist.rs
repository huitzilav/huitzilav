// SPDX-License-Identifier: MPL-2.0
//! HLS playlist parser (RFC 8216 and draft-pantos-hls-rfc8216bis-22).

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::sync::Arc;

use huitzil_core::{Diagnostic, Limits};

use crate::error::Error;
use crate::uri::{BaseUri, query_param};

/// Parsed HLS playlist: either a multivariant playlist or a media playlist.
#[derive(Debug, Clone, PartialEq)]
pub enum Playlist {
    Multivariant(MultivariantPlaylist),
    Media(MediaPlaylist),
}

/// Output of [`parse_with_options`], including non-fatal diagnostics.
#[derive(Debug, Clone, PartialEq)]
pub struct ParseOutput {
    pub playlist: Playlist,
    pub diagnostics: Vec<Diagnostic>,
}

/// Playlist type from `EXT-X-PLAYLIST-TYPE`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaylistType {
    Event,
    Vod,
}

/// `EXT-X-START` preferred starting point.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct StartOffset {
    /// Offset in seconds (positive = from start, negative = from end).
    pub time_offset: f64,
    /// Whether playback should start precisely at `time_offset`.
    pub precise: bool,
}

/// `EXT-X-MAP` initialization segment reference.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentMap {
    /// Resolved URI of the initialization segment.
    pub uri: String,
    /// Optional byte range `(offset, length)`.
    pub byte_range: Option<(u64, u64)>,
    /// The `EXT-X-KEY` before this tag, if its `METHOD` is `AES-128`. The setup segment is then
    /// encrypted with it as a whole, whatever key the segments after it have (`HLS-D47`).
    pub key: Option<Arc<KeyInfo>>,
}

/// `EXT-X-KEY` or `EXT-X-SESSION-KEY` encryption metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyInfo {
    /// Encryption method (e.g. `"NONE"`, `"AES-128"`, `"SAMPLE-AES"`).
    pub method: String,
    /// Optional resolved key URI.
    pub uri: Option<String>,
    /// Optional initialization vector string.
    pub iv: Option<String>,
    /// Optional `KEYFORMAT`.
    pub key_format: Option<String>,
}

impl KeyInfo {
    /// Returns `true` if the encryption method is anything other than `NONE` (`HLS-D06`).
    #[must_use]
    pub fn is_encrypted(&self) -> bool {
        !self.method.eq_ignore_ascii_case("NONE")
    }

    /// Returns `true` if this key uses supported RFC 8216 `METHOD=AES-128` with identity key format.
    #[must_use]
    pub fn is_aes128(&self) -> bool {
        self.method.eq_ignore_ascii_case("AES-128")
            && self.uri.is_some()
            && self
                .key_format
                .as_deref()
                .is_none_or(|f| f.eq_ignore_ascii_case("identity"))
    }

    /// Returns `true` if the segment uses an encryption method we cannot decrypt (e.g. `SAMPLE-AES`).
    #[must_use]
    pub fn is_unsupported_encryption(&self) -> bool {
        self.is_encrypted() && !self.is_aes128()
    }
}

/// `HLS-D06`, `HLS-D47`: whether all of these segments and their setup segments can be decrypted.
pub(crate) fn check_encryption(segments: &[MediaSegment]) -> Result<(), Error> {
    for s in segments {
        let map_key = s.map.as_ref().and_then(|m| m.key.as_ref());
        if [s.key.as_ref(), map_key]
            .into_iter()
            .flatten()
            .any(|k| k.is_unsupported_encryption())
        {
            return Err(Error::Unsupported("encrypted HLS stream"));
        }
        // A setup segment has no sequence number that could stand in.
        if map_key.is_some_and(|k| k.iv.is_none()) {
            return Err(Error::Unsupported("encrypted setup segment without an IV"));
        }
    }
    Ok(())
}

/// A single media segment in a [`MediaPlaylist`].
#[derive(Debug, Clone, PartialEq)]
pub struct MediaSegment {
    /// Media sequence number (`EXT-X-MEDIA-SEQUENCE` + index).
    pub sequence: u64,
    /// Discontinuity sequence number.
    pub discontinuity_sequence: u64,
    /// Resolved segment URI.
    pub uri: String,
    /// Duration in seconds from `EXTINF`.
    pub duration_secs: f64,
    /// Optional title from `EXTINF`.
    pub title: Option<String>,
    /// Optional byte range `(offset, length)` from `EXT-X-BYTERANGE`.
    pub byte_range: Option<(u64, u64)>,
    /// Whether `EXT-X-DISCONTINUITY` preceded this segment.
    pub discontinuity: bool,
    /// Active `EXT-X-MAP` for this segment, if any.
    pub map: Option<Arc<SegmentMap>>,
    /// Active `EXT-X-KEY` for this segment, if any.
    pub key: Option<Arc<KeyInfo>>,
    /// Optional `EXT-X-PROGRAM-DATE-TIME` string.
    pub program_date_time: Option<String>,
    /// Whether `EXT-X-GAP` applies to this segment (`HLS-D16`).
    pub gap: bool,
}

/// Parsed HLS media playlist.
#[derive(Debug, Clone, PartialEq)]
pub struct MediaPlaylist {
    /// The playlist URI used to resolve relative references.
    pub uri: String,
    /// `EXT-X-VERSION` (defaults to 1 if omitted).
    pub version: u32,
    /// `EXT-X-TARGETDURATION` in seconds.
    pub target_duration: u64,
    /// `EXT-X-MEDIA-SEQUENCE` (defaults to 0).
    pub media_sequence: u64,
    /// `EXT-X-DISCONTINUITY-SEQUENCE` (defaults to 0).
    pub discontinuity_sequence: u64,
    /// `EXT-X-PLAYLIST-TYPE`, if present.
    pub playlist_type: Option<PlaylistType>,
    /// Whether `EXT-X-ENDLIST` is present.
    pub end_list: bool,
    /// Whether `EXT-X-INDEPENDENT-SEGMENTS` is present.
    pub independent_segments: bool,
    /// `EXT-X-START`, if present.
    pub start: Option<StartOffset>,
    /// Ordered list of media segments.
    pub segments: Vec<MediaSegment>,
    /// Variables defined via `EXT-X-DEFINE`.
    pub defines: BTreeMap<String, String>,
    /// Non-fatal diagnostics emitted while parsing this playlist.
    pub diagnostics: Vec<Diagnostic>,
}

/// A variant stream from `EXT-X-STREAM-INF`.
#[derive(Debug, Clone, PartialEq)]
pub struct VariantStream {
    /// Resolved URI of the variant media playlist.
    pub uri: String,
    /// Peak segment bit rate in bits/s.
    pub bandwidth: u64,
    /// Optional `CODECS` string.
    pub codecs: Option<String>,
    /// Optional `RESOLUTION` `(width, height)`.
    pub resolution: Option<(u32, u32)>,
    /// Optional `FRAME-RATE`.
    pub frame_rate: Option<f64>,
    /// Optional `VIDEO-RANGE`.
    pub video_range: Option<String>,
    /// Optional `AUDIO` rendition group ID.
    pub audio: Option<String>,
    /// Optional `SUBTITLES` rendition group ID.
    pub subtitles: Option<String>,
    /// HLS-D34: CLOSED-CAPTIONS group. NONE means no captions, as attributes lose quotes.
    pub closed_captions: Option<String>,
}

/// An alternative rendition from `EXT-X-MEDIA`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaRendition {
    /// `TYPE` (e.g. `AUDIO`, `VIDEO`, `SUBTITLES`, `CLOSED-CAPTIONS`).
    pub media_type: String,
    /// `GROUP-ID`.
    pub group_id: String,
    /// `NAME`.
    pub name: String,
    /// Optional `LANGUAGE`.
    pub language: Option<String>,
    /// `DEFAULT` (defaults to `false`).
    pub default: bool,
    /// `AUTOSELECT` (defaults to `false`).
    pub autoselect: bool,
    /// `FORCED` (defaults to `false`).
    pub forced: bool,
    /// Optional resolved `URI`.
    pub uri: Option<String>,
    /// Optional `CHANNELS`.
    pub channels: Option<String>,
    /// INSTREAM-ID of an embedded service, for example CC1 or SERVICE3.
    pub instream_id: Option<String>,
}

/// Parsed HLS multivariant playlist.
#[derive(Debug, Clone, PartialEq)]
pub struct MultivariantPlaylist {
    /// The playlist URI used to resolve relative references.
    pub uri: String,
    /// `EXT-X-VERSION` (defaults to 1 if omitted).
    pub version: u32,
    /// Whether `EXT-X-INDEPENDENT-SEGMENTS` is present.
    pub independent_segments: bool,
    /// `EXT-X-START`, if present.
    pub start: Option<StartOffset>,
    /// Variant streams from `EXT-X-STREAM-INF`.
    pub variants: Vec<VariantStream>,
    /// Alternative renditions from `EXT-X-MEDIA`.
    pub media: Vec<MediaRendition>,
    /// `EXT-X-SESSION-KEY` entries.
    pub session_keys: Vec<KeyInfo>,
    /// Variables defined via `EXT-X-DEFINE` (pass as `imports` to child media playlists).
    pub defines: BTreeMap<String, String>,
    /// Non-fatal diagnostics emitted while parsing this playlist.
    pub diagnostics: Vec<Diagnostic>,
}

impl MultivariantPlaylist {
    /// The sound that `variant` takes from a playlist of its own, if any (`HLS-D40`).
    #[must_use]
    pub fn separate_sound(&self, variant: &VariantStream) -> Option<&MediaRendition> {
        let group = variant.audio.as_ref()?;
        self.media
            .iter()
            .filter(|r| r.media_type == "AUDIO" && &r.group_id == group)
            .min_by_key(|r| match (r.default, r.autoselect) {
                (true, _) => 0,
                (_, true) => 1,
                _ => 2,
            })
            .filter(|r| r.uri.as_ref().is_some_and(|uri| *uri != variant.uri))
    }
}

/// Parse an HLS playlist using default [`Limits`] and no imported `EXT-X-DEFINE` variables.
pub fn parse(bytes: &[u8], playlist_uri: &str) -> Result<Playlist, Error> {
    parse_with_options(bytes, playlist_uri, None, &Limits::default()).map(|o| o.playlist)
}

/// Parse an HLS playlist with optional imported `EXT-X-DEFINE` variables and explicit [`Limits`].
pub fn parse_with_options(
    bytes: &[u8],
    playlist_uri: &str,
    imports: Option<&BTreeMap<String, String>>,
    limits: &Limits,
) -> Result<ParseOutput, Error> {
    // HLS-D18: enforce playlist byte limit.
    if (bytes.len() as u64) > limits.max_hls_playlist_bytes {
        return Err(Error::LimitExceeded {
            what: "hls_playlist_bytes",
            limit: limits.max_hls_playlist_bytes,
            actual: bytes.len() as u64,
        });
    }

    let text = std::str::from_utf8(bytes)
        .map_err(|_| Error::InvalidPlaylist("playlist is not valid UTF-8"))?;
    let text = text.strip_prefix('\u{FEFF}').unwrap_or(text);

    let mut lines_iter = text.split('\n').enumerate();

    // HLS-D01: first line must be #EXTM3U.
    let Some((_, first_raw)) = lines_iter.next() else {
        return Err(Error::InvalidPlaylist("empty playlist"));
    };
    let first_line = first_raw.strip_suffix('\r').unwrap_or(first_raw);
    if first_line.len() > limits.max_hls_line_bytes {
        return Err(Error::LimitExceeded {
            what: "hls_line_bytes",
            limit: limits.max_hls_line_bytes as u64,
            actual: first_line.len() as u64,
        });
    }
    if first_line != "#EXTM3U" {
        return Err(Error::InvalidPlaylist("missing #EXTM3U header"));
    }

    let mut diagnostics = Vec::new();
    let mut defines: BTreeMap<String, String> = BTreeMap::new();
    let mut copies = CopyBudget::new(limits);

    let mut version: u32 = 1;
    let mut target_duration: u64 = 0;
    let mut media_sequence: u64 = 0;
    let mut discontinuity_sequence: u64 = 0;
    let mut playlist_type: Option<PlaylistType> = None;
    let mut end_list = false;
    let mut independent_segments = false;
    let mut start: Option<StartOffset> = None;

    let mut ignored_stream = None;
    let mut is_multivariant = false;
    let mut is_media = false;

    // Multivariant state.
    let mut variants: Vec<VariantStream> = Vec::new();
    let mut media_renditions: Vec<MediaRendition> = Vec::new();
    let mut session_keys: Vec<KeyInfo> = Vec::new();
    let mut pending_stream_inf: Option<PendingStreamInf> = None;

    // Media playlist state.
    let mut segments: Vec<MediaSegment> = Vec::new();
    let estimated_segments = count_extinf_lines(text, limits.max_hls_segments);
    if estimated_segments > 0 {
        segments
            .try_reserve_exact(estimated_segments)
            .map_err(|_| {
                Error::Alloc(huitzil_core::AllocError::OutOfMemory {
                    requested: estimated_segments,
                })
            })?;
    }
    let mut current_map: Option<Arc<SegmentMap>> = None;
    let mut current_key: Option<Arc<KeyInfo>> = None;
    let mut current_disc_seq: u64 = 0;
    let mut pending_inf: Option<(f64, Option<String>)> = None;
    let mut pending_byte_range: Option<(u64, Option<u64>)> = None;
    let mut pending_discontinuity = false;
    let base_uri = BaseUri::new(playlist_uri);
    let mut pending_pdt: Option<String> = None;
    let mut pending_gap = false;
    let mut last_byterange_uri: Option<String> = None;
    let mut last_byterange_end: u64 = 0;

    for (line_idx, raw_line) in lines_iter {
        let line_no = (line_idx + 1) as u64;
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        if line.len() > limits.max_hls_line_bytes {
            return Err(Error::LimitExceeded {
                what: "hls_line_bytes",
                limit: limits.max_hls_line_bytes as u64,
                actual: line.len() as u64,
            });
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        if let Some(tag_rest) = trimmed.strip_prefix("#EXT") {
            if let Some(val) = tag_rest.strip_prefix("-X-VERSION:") {
                match val.trim().parse::<u32>() {
                    Ok(v) if v >= 1 => version = v,
                    _ => push_diag(&mut diagnostics, "HLS-D02", line_no),
                }
            } else if let Some(val) = tag_rest.strip_prefix("-X-TARGETDURATION:") {
                is_media = true;
                match val.trim().parse::<u64>() {
                    Ok(v) => target_duration = v,
                    Err(_) => push_diag(&mut diagnostics, "HLS-D02", line_no),
                }
            } else if let Some(val) = tag_rest.strip_prefix("-X-MEDIA-SEQUENCE:") {
                is_media = true;
                match val.trim().parse::<u64>() {
                    Ok(v) => media_sequence = v,
                    Err(_) => push_diag(&mut diagnostics, "HLS-D02", line_no),
                }
            } else if let Some(val) = tag_rest.strip_prefix("-X-DISCONTINUITY-SEQUENCE:") {
                is_media = true;
                match val.trim().parse::<u64>() {
                    Ok(v) => {
                        discontinuity_sequence = v;
                        current_disc_seq = v;
                    }
                    Err(_) => push_diag(&mut diagnostics, "HLS-D02", line_no),
                }
            } else if let Some(val) = tag_rest.strip_prefix("-X-PLAYLIST-TYPE:") {
                is_media = true;
                match val.trim() {
                    "VOD" => playlist_type = Some(PlaylistType::Vod),
                    "EVENT" => playlist_type = Some(PlaylistType::Event),
                    _ => push_diag(&mut diagnostics, "HLS-D02", line_no),
                }
            } else if tag_rest == "-X-ENDLIST" {
                is_media = true;
                end_list = true;
            } else if tag_rest == "-X-INDEPENDENT-SEGMENTS" {
                independent_segments = true;
            } else if let Some(attrs_str) = tag_rest.strip_prefix("-X-START:") {
                let attrs =
                    parse_attr_list(attrs_str, &defines, &mut copies, &mut diagnostics, line_no)?;
                if let Some(offset_s) = attrs.get("TIME-OFFSET") {
                    if let Ok(time_offset) = offset_s.parse::<f64>() {
                        if time_offset.is_finite() {
                            let precise = attrs.get("PRECISE").is_some_and(|v| v == "YES");
                            start = Some(StartOffset {
                                time_offset,
                                precise,
                            });
                        } else {
                            push_diag(&mut diagnostics, "HLS-D02", line_no);
                        }
                    } else {
                        push_diag(&mut diagnostics, "HLS-D02", line_no);
                    }
                } else {
                    push_diag(&mut diagnostics, "HLS-D02", line_no);
                }
            } else if let Some(attrs_str) = tag_rest.strip_prefix("-X-DEFINE:") {
                // HLS-D03: NAME/VALUE, QUERYPARAM, IMPORT.
                if defines.len() >= limits.max_hls_defines {
                    return Err(Error::LimitExceeded {
                        what: "hls_defines",
                        limit: limits.max_hls_defines as u64,
                        actual: (defines.len() + 1) as u64,
                    });
                }
                let attrs =
                    parse_attr_list(attrs_str, &defines, &mut copies, &mut diagnostics, line_no)?;
                if let (Some(name), Some(val)) = (attrs.get("NAME"), attrs.get("VALUE")) {
                    defines.insert(name.clone(), val.clone());
                } else if let Some(qp_name) = attrs.get("QUERYPARAM") {
                    match query_param(playlist_uri, qp_name) {
                        Some(val) => {
                            defines.insert(qp_name.clone(), val.to_string());
                        }
                        None => {
                            return Err(Error::InvalidPlaylist(
                                "EXT-X-DEFINE QUERYPARAM not found in playlist URI",
                            ));
                        }
                    }
                } else if let Some(imp_name) = attrs.get("IMPORT") {
                    match imports.and_then(|m| m.get(imp_name)) {
                        Some(val) => {
                            defines.insert(imp_name.clone(), val.clone());
                        }
                        None => {
                            return Err(Error::InvalidPlaylist(
                                "EXT-X-DEFINE IMPORT variable not provided",
                            ));
                        }
                    }
                } else {
                    push_diag(&mut diagnostics, "HLS-D02", line_no);
                }
            } else if let Some(val) = tag_rest.strip_prefix("INF:") {
                is_media = true;
                let (dur_str, title) = match val.split_once(',') {
                    Some((d, t)) => {
                        let t_trim = t.trim();
                        (
                            d.trim(),
                            if t_trim.is_empty() {
                                None
                            } else {
                                Some(t_trim.to_string())
                            },
                        )
                    }
                    None => (val.trim(), None),
                };
                match dur_str.parse::<f64>() {
                    Ok(d) if d.is_finite() && d >= 0.0 => {
                        pending_inf = Some((d, title));
                    }
                    _ => push_diag(&mut diagnostics, "HLS-D02", line_no),
                }
            } else if let Some(val) = tag_rest.strip_prefix("-X-BYTERANGE:") {
                is_media = true;
                match parse_byterange(val.trim()) {
                    Some(br) => pending_byte_range = Some(br),
                    None => push_diag(&mut diagnostics, "HLS-D02", line_no),
                }
            } else if tag_rest == "-X-DISCONTINUITY" {
                is_media = true;
                pending_discontinuity = true;
                current_disc_seq = current_disc_seq.saturating_add(1);
            } else if let Some(attrs_str) = tag_rest.strip_prefix("-X-MAP:") {
                is_media = true;
                let attrs =
                    parse_attr_list(attrs_str, &defines, &mut copies, &mut diagnostics, line_no)?;
                if let Some(raw_uri) = attrs.get("URI") {
                    let resolved = base_uri.resolve(raw_uri);
                    let byte_range = match attrs.get("BYTERANGE") {
                        Some(br_s) => match parse_byterange(br_s) {
                            Some((len, Some(off))) => Some((off, len)),
                            Some((len, None)) => Some((0, len)),
                            None => {
                                push_diag(&mut diagnostics, "HLS-D02", line_no);
                                None
                            }
                        },
                        None => None,
                    };
                    let new_map = SegmentMap {
                        uri: resolved,
                        byte_range,
                        key: current_key
                            .clone()
                            .filter(|k| k.method.eq_ignore_ascii_case("AES-128")),
                    };
                    if current_map.as_deref() != Some(&new_map) {
                        current_map = Some(Arc::new(new_map));
                    }
                } else {
                    push_diag(&mut diagnostics, "HLS-D02", line_no);
                }
            } else if let Some(val) = tag_rest.strip_prefix("-X-PROGRAM-DATE-TIME:") {
                is_media = true;
                pending_pdt = Some(val.trim().to_string());
            } else if tag_rest == "-X-GAP" {
                is_media = true;
                pending_gap = true;
            } else if let Some(attrs_str) = tag_rest.strip_prefix("-X-KEY:") {
                is_media = true;
                let attrs =
                    parse_attr_list(attrs_str, &defines, &mut copies, &mut diagnostics, line_no)?;
                if let Some(key) = build_key_info(&attrs, &base_uri) {
                    if current_key.as_deref() != Some(&key) {
                        current_key = Some(Arc::new(key));
                    }
                } else {
                    push_diag(&mut diagnostics, "HLS-D02", line_no);
                }
            } else if let Some(attrs_str) = tag_rest.strip_prefix("-X-SESSION-KEY:") {
                is_multivariant = true;
                let attrs =
                    parse_attr_list(attrs_str, &defines, &mut copies, &mut diagnostics, line_no)?;
                if let Some(key) = build_key_info(&attrs, &base_uri) {
                    session_keys.push(key);
                } else {
                    push_diag(&mut diagnostics, "HLS-D02", line_no);
                }
            } else if let Some(attrs_str) = tag_rest.strip_prefix("-X-STREAM-INF:") {
                is_multivariant = true;
                let attrs =
                    parse_attr_list(attrs_str, &defines, &mut copies, &mut diagnostics, line_no)?;
                let bandwidth = match attrs.get("BANDWIDTH").and_then(|s| s.parse::<u64>().ok()) {
                    Some(b) => b,
                    None => {
                        push_diag(&mut diagnostics, "HLS-D02", line_no);
                        0
                    }
                };
                let resolution = attrs.get("RESOLUTION").and_then(|s| parse_resolution(s));
                let frame_rate = attrs
                    .get("FRAME-RATE")
                    .and_then(|s| s.parse::<f64>().ok())
                    .filter(|v| v.is_finite());
                pending_stream_inf = Some(PendingStreamInf {
                    bandwidth,
                    codecs: attrs.get("CODECS").cloned(),
                    resolution,
                    frame_rate,
                    video_range: attrs.get("VIDEO-RANGE").cloned(),
                    audio: attrs.get("AUDIO").cloned(),
                    subtitles: attrs.get("SUBTITLES").cloned(),
                    closed_captions: attrs.get("CLOSED-CAPTIONS").cloned(),
                });
            } else if let Some(attrs_str) = tag_rest.strip_prefix("-X-MEDIA:") {
                is_multivariant = true;
                let attrs =
                    parse_attr_list(attrs_str, &defines, &mut copies, &mut diagnostics, line_no)?;
                let (Some(media_type), Some(group_id), Some(name)) = (
                    attrs.get("TYPE").cloned(),
                    attrs.get("GROUP-ID").cloned(),
                    attrs.get("NAME").cloned(),
                ) else {
                    push_diag(&mut diagnostics, "HLS-D02", line_no);
                    continue;
                };
                let uri = attrs.get("URI").map(|u| base_uri.resolve(u));
                if let (Some(raw), Some(resolved)) = (attrs.get("URI"), uri.as_ref()) {
                    copies.take(resolved.len().saturating_sub(raw.len()))?;
                    if media_type == "SUBTITLES" {
                        ignored_stream.get_or_insert(line_no);
                    }
                }
                media_renditions.try_reserve(1).map_err(|_| {
                    huitzil_core::AllocError::OutOfMemory {
                        requested: size_of::<MediaRendition>(),
                    }
                })?;
                media_renditions.push(MediaRendition {
                    media_type,
                    group_id,
                    name,
                    language: attrs.get("LANGUAGE").cloned(),
                    default: attrs.get("DEFAULT").is_some_and(|v| v == "YES"),
                    autoselect: attrs.get("AUTOSELECT").is_some_and(|v| v == "YES"),
                    forced: attrs.get("FORCED").is_some_and(|v| v == "YES"),
                    uri,
                    channels: attrs.get("CHANNELS").cloned(),
                    instream_id: attrs.get("INSTREAM-ID").cloned(),
                });
            } else if tag_rest.starts_with("-X-I-FRAME-STREAM-INF:")
                || tag_rest.starts_with("-X-IMAGE-STREAM-INF:")
            {
                ignored_stream.get_or_insert(line_no);
                is_multivariant = true;
            } else {
                // HLS-D02: unknown tags are ignored per RFC 8216 §4.1.
            }
        } else if trimmed.starts_with('#') {
            // Comment line: ignore (RFC 8216 §4.1).
        } else {
            // URI line.
            let substituted =
                substitute_defines(trimmed, &defines, &mut copies, &mut diagnostics, line_no)?;
            let resolved = base_uri.resolve(&substituted);
            copies.take(resolved.len().saturating_sub(substituted.len()))?;

            if let Some(inf) = pending_stream_inf.take() {
                variants
                    .try_reserve(1)
                    .map_err(|_| huitzil_core::AllocError::OutOfMemory {
                        requested: size_of::<VariantStream>(),
                    })?;
                variants.push(VariantStream {
                    uri: resolved,
                    bandwidth: inf.bandwidth,
                    codecs: inf.codecs,
                    resolution: inf.resolution,
                    frame_rate: inf.frame_rate,
                    video_range: inf.video_range,
                    audio: inf.audio,
                    subtitles: inf.subtitles,
                    closed_captions: inf.closed_captions,
                });
            } else if let Some((duration_secs, title)) = pending_inf.take() {
                if segments.len() >= limits.max_hls_segments {
                    return Err(Error::LimitExceeded {
                        what: "hls_segments",
                        limit: limits.max_hls_segments as u64,
                        actual: (segments.len() + 1) as u64,
                    });
                }

                let byte_range = match pending_byte_range.take() {
                    Some((len, Some(off))) => {
                        let end = off.checked_add(len).ok_or(Error::InvalidPlaylist(
                            "EXT-X-BYTERANGE offset+length overflow",
                        ))?;
                        last_byterange_uri = Some(resolved.clone());
                        last_byterange_end = end;
                        Some((off, len))
                    }
                    Some((len, None)) => {
                        let off = if last_byterange_uri.as_deref() == Some(resolved.as_str()) {
                            last_byterange_end
                        } else {
                            0
                        };
                        let end = off.checked_add(len).ok_or(Error::InvalidPlaylist(
                            "EXT-X-BYTERANGE offset+length overflow",
                        ))?;
                        last_byterange_uri = Some(resolved.clone());
                        last_byterange_end = end;
                        Some((off, len))
                    }
                    None => {
                        last_byterange_uri = None;
                        last_byterange_end = 0;
                        None
                    }
                };

                let seq = media_sequence
                    .checked_add(segments.len() as u64)
                    .ok_or(Error::InvalidPlaylist("media sequence overflow"))?;

                segments.try_reserve(1).map_err(|_| {
                    Error::Alloc(huitzil_core::AllocError::OutOfMemory { requested: 1 })
                })?;

                segments.push(MediaSegment {
                    sequence: seq,
                    discontinuity_sequence: current_disc_seq,
                    uri: resolved,
                    duration_secs,
                    title,
                    byte_range,
                    discontinuity: pending_discontinuity,
                    map: current_map.clone(),
                    key: current_key.clone(),
                    program_date_time: pending_pdt.take(),
                    gap: pending_gap,
                });
                pending_discontinuity = false;
                pending_gap = false;
            } else {
                // Unexpected bare URI without EXTINF or EXT-X-STREAM-INF.
                push_diag(&mut diagnostics, "HLS-D02", line_no);
            }
        }
    }

    if is_multivariant && !is_media {
        // HLS-D25: one diagnostic for all ignored auxiliary playlists.
        if let Some(line) = ignored_stream {
            diagnostics
                .try_reserve(1)
                .map_err(|_| huitzil_core::AllocError::OutOfMemory {
                    requested: size_of::<Diagnostic>(),
                })?;
            push_diag(&mut diagnostics, "HLS-D25", line);
        }
        let playlist = Playlist::Multivariant(MultivariantPlaylist {
            uri: playlist_uri.to_string(),
            version,
            independent_segments,
            start,
            variants,
            media: media_renditions,
            session_keys,
            defines,
            diagnostics: diagnostics.clone(),
        });
        Ok(ParseOutput {
            playlist,
            diagnostics,
        })
    } else {
        let playlist = Playlist::Media(MediaPlaylist {
            uri: playlist_uri.to_string(),
            version,
            target_duration,
            media_sequence,
            discontinuity_sequence,
            playlist_type,
            end_list,
            independent_segments,
            start,
            segments,
            defines,
            diagnostics: diagnostics.clone(),
        });
        Ok(ParseOutput {
            playlist,
            diagnostics,
        })
    }
}

struct PendingStreamInf {
    bandwidth: u64,
    codecs: Option<String>,
    resolution: Option<(u32, u32)>,
    frame_rate: Option<f64>,
    video_range: Option<String>,
    audio: Option<String>,
    subtitles: Option<String>,
    closed_captions: Option<String>,
}

fn push_diag(diagnostics: &mut Vec<Diagnostic>, rule: &'static str, line_no: u64) {
    diagnostics.push(Diagnostic {
        rule,
        offset: line_no,
        track: None,
    });
}

fn parse_byterange(s: &str) -> Option<(u64, Option<u64>)> {
    if let Some((len_s, off_s)) = s.split_once('@') {
        let len = len_s.parse::<u64>().ok()?;
        let off = off_s.parse::<u64>().ok()?;
        Some((len, Some(off)))
    } else {
        let len = s.parse::<u64>().ok()?;
        Some((len, None))
    }
}

fn parse_resolution(s: &str) -> Option<(u32, u32)> {
    let (w, h) = s.split_once('x').or_else(|| s.split_once('X'))?;
    Some((w.parse::<u32>().ok()?, h.parse::<u32>().ok()?))
}

fn build_key_info(attrs: &BTreeMap<String, String>, base_uri: &BaseUri<'_>) -> Option<KeyInfo> {
    let method = attrs.get("METHOD")?.clone();
    let uri = attrs.get("URI").map(|u| base_uri.resolve(u));
    Some(KeyInfo {
        method,
        uri,
        iv: attrs.get("IV").cloned(),
        key_format: attrs.get("KEYFORMAT").cloned(),
    })
}

/// Count `#EXTINF:` lines in `text`, capped at `cap`, so `segments` can be reserved once.
fn count_extinf_lines(text: &str, cap: usize) -> usize {
    let mut count = 0usize;
    for line in text.split('\n') {
        if line.trim_start().starts_with("#EXTINF:") {
            count += 1;
            if count >= cap {
                return cap;
            }
        }
    }
    count
}

/// Bounds the text a playlist can expand through `EXT-X-DEFINE` variable substitution and
/// relative URI base resolution, which could otherwise turn a small playlist into gigabytes
/// (`HLS-D18`).
struct CopyBudget {
    limit: u64,
    used: u64,
    max_line: usize,
}

impl CopyBudget {
    fn new(limits: &Limits) -> Self {
        Self {
            limit: limits.max_hls_expanded_bytes,
            used: 0,
            max_line: limits.max_hls_line_bytes,
        }
    }

    fn take(&mut self, bytes: usize) -> Result<(), Error> {
        self.used = self.used.saturating_add(bytes as u64);
        if self.used > self.limit {
            return Err(Error::LimitExceeded {
                what: "hls_expanded_bytes",
                limit: self.limit,
                actual: self.used,
            });
        }
        Ok(())
    }

    /// A line may not outgrow the line limit through substitution either.
    fn check_line(&self, len: usize) -> Result<(), Error> {
        if len > self.max_line {
            return Err(Error::LimitExceeded {
                what: "hls_line_bytes",
                limit: self.max_line as u64,
                actual: len as u64,
            });
        }
        Ok(())
    }
}

/// Substitute `{$name}` variable references in `input` (`HLS-D03`).
fn substitute_defines<'a>(
    input: &'a str,
    defines: &BTreeMap<String, String>,
    copies: &mut CopyBudget,
    diagnostics: &mut Vec<Diagnostic>,
    line_no: u64,
) -> Result<Cow<'a, str>, Error> {
    if !input.contains("{$") {
        return Ok(Cow::Borrowed(input));
    }
    let mut out = String::new();
    let mut rest = input;
    while let Some(start) = rest.find("{$") {
        out.push_str(&rest[..start]);
        let after = &rest[start + 2..];
        if let Some(end) = after.find('}') {
            let name = &after[..end];
            if let Some(val) = defines.get(name) {
                copies.check_line(out.len() + val.len())?;
                copies.take(val.len())?;
                out.push_str(val);
            } else {
                // Unknown variable reference: emit diagnostic and leave literal.
                push_diag(diagnostics, "HLS-D02", line_no);
                out.push_str("{$");
                out.push_str(name);
                out.push('}');
            }
            rest = &after[end + 1..];
        } else {
            out.push_str("{$");
            rest = after;
        }
    }
    out.push_str(rest);
    Ok(Cow::Owned(out))
}

/// Parse an RFC 8216 §4.2 attribute list (`KEY=VALUE,KEY="QUOTED"`).
///
/// Variable substitution (`{$name}`) is applied to quoted string values per `HLS-D03`.
fn parse_attr_list(
    input: &str,
    defines: &BTreeMap<String, String>,
    copies: &mut CopyBudget,
    diagnostics: &mut Vec<Diagnostic>,
    line_no: u64,
) -> Result<BTreeMap<String, String>, Error> {
    let mut map = BTreeMap::new();
    let bytes = input.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        // Skip leading whitespace and commas.
        while i < bytes.len() && (bytes[i] == b' ' || bytes[i] == b'\t' || bytes[i] == b',') {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }

        // Parse attribute name up to '='.
        let key_start = i;
        while i < bytes.len() && bytes[i] != b'=' && bytes[i] != b',' {
            i += 1;
        }
        if i >= bytes.len() || bytes[i] != b'=' {
            push_diag(diagnostics, "HLS-D02", line_no);
            break;
        }
        let key = input[key_start..i].trim();
        i += 1; // skip '='

        if i >= bytes.len() {
            push_diag(diagnostics, "HLS-D02", line_no);
            break;
        }

        if bytes[i] == b'"' {
            // Quoted string value.
            i += 1;
            let val_start = i;
            while i < bytes.len() && bytes[i] != b'"' {
                i += 1;
            }
            let raw_val = &input[val_start..i];
            if i < bytes.len() && bytes[i] == b'"' {
                i += 1;
            } else {
                push_diag(diagnostics, "HLS-D02", line_no);
            }
            let val = substitute_defines(raw_val, defines, copies, diagnostics, line_no)?;
            map.insert(key.to_string(), val.into_owned());
        } else {
            // Unquoted value up to next comma.
            let val_start = i;
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
            let val = input[val_start..i].trim();
            map.insert(key.to_string(), val.to_string());
        }
    }

    Ok(map)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caption_groups() {
        let data = br#"#EXTM3U
#EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS,GROUP-ID="letters",NAME="One",INSTREAM-ID="CC1"
#EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS,GROUP-ID="letters",NAME="Three",INSTREAM-ID="SERVICE3"
#EXT-X-MEDIA:TYPE=CLOSED-CAPTIONS,GROUP-ID="letters",NAME="Other"
#EXT-X-STREAM-INF:BANDWIDTH=1,CLOSED-CAPTIONS="letters"
a
#EXT-X-STREAM-INF:BANDWIDTH=2,CLOSED-CAPTIONS=NONE
b
#EXT-X-STREAM-INF:BANDWIDTH=3
c"#;
        let Playlist::Multivariant(m) = parse(data, "master.m3u8").unwrap() else {
            panic!()
        };
        assert_eq!(
            m.variants
                .iter()
                .map(|v| v.closed_captions.as_deref())
                .collect::<Vec<_>>(),
            [Some("letters"), Some("NONE"), None]
        );
        assert_eq!(
            m.media
                .iter()
                .map(|r| r.instream_id.as_deref())
                .collect::<Vec<_>>(),
            [Some("CC1"), Some("SERVICE3"), None]
        );
    }

    #[test]
    fn missing_extm3u_fails() {
        let err = parse(b"#EXT-X-VERSION:3\n", "https://example.com/index.m3u8").unwrap_err();
        assert!(matches!(err, Error::InvalidPlaylist(_)));
    }

    #[test]
    fn parse_media_playlist_all_tags() {
        let m3u8 = "\u{FEFF}#EXTM3U\r\n\
#EXT-X-VERSION:7\r\n\
#EXT-X-TARGETDURATION:4\r\n\
#EXT-X-MEDIA-SEQUENCE:10\r\n\
#EXT-X-DISCONTINUITY-SEQUENCE:2\r\n\
#EXT-X-PLAYLIST-TYPE:VOD\r\n\
#EXT-X-INDEPENDENT-SEGMENTS\r\n\
#EXT-X-START:TIME-OFFSET=1.5,PRECISE=YES\r\n\
#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"512@0\"\r\n\
#EXT-X-KEY:METHOD=NONE\r\n\
#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:00Z\r\n\
#EXTINF:2.0,seg zero\r\n\
#EXT-X-BYTERANGE:1000@512\r\n\
media.mp4\r\n\
#EXT-X-GAP\r\n\
#EXTINF:2.0,\r\n\
#EXT-X-BYTERANGE:1000\r\n\
media.mp4\r\n\
#EXT-X-DISCONTINUITY\r\n\
#EXTINF:1.5,\r\n\
seg2.m4s\r\n\
#EXT-X-ENDLIST\r\n";

        let pl = parse(m3u8.as_bytes(), "https://example.com/hls/index.m3u8").unwrap();
        let Playlist::Media(m) = pl else {
            panic!("expected media playlist");
        };
        assert_eq!(m.version, 7);
        assert_eq!(m.target_duration, 4);
        assert_eq!(m.media_sequence, 10);
        assert_eq!(m.discontinuity_sequence, 2);
        assert_eq!(m.playlist_type, Some(PlaylistType::Vod));
        assert!(m.end_list);
        assert!(m.independent_segments);
        assert_eq!(
            m.start,
            Some(StartOffset {
                time_offset: 1.5,
                precise: true
            })
        );
        assert_eq!(m.segments.len(), 3);

        assert_eq!(m.segments[0].sequence, 10);
        assert_eq!(m.segments[0].discontinuity_sequence, 2);
        assert_eq!(m.segments[0].uri, "https://example.com/hls/media.mp4");
        assert_eq!(m.segments[0].byte_range, Some((512, 1000)));
        assert_eq!(
            m.segments[0].map.as_deref(),
            Some(&SegmentMap {
                uri: "https://example.com/hls/init.mp4".to_string(),
                byte_range: Some((0, 512)),
                key: None,
            })
        );
        assert_eq!(
            m.segments[0].program_date_time.as_deref(),
            Some("2026-01-01T00:00:00Z")
        );
        assert!(!m.segments[0].gap);

        // Implicit byterange offset = 512 + 1000 = 1512.
        assert_eq!(m.segments[1].sequence, 11);
        assert_eq!(m.segments[1].byte_range, Some((1512, 1000)));
        assert!(m.segments[1].gap);

        assert_eq!(m.segments[2].sequence, 12);
        assert_eq!(m.segments[2].discontinuity_sequence, 3);
        assert!(m.segments[2].discontinuity);
        assert_eq!(m.segments[2].uri, "https://example.com/hls/seg2.m4s");
    }

    #[test]
    fn define_name_queryparam_and_import() {
        let mut imports = BTreeMap::new();
        imports.insert("base_dir".to_string(), "v1".to_string());

        let m3u8 = "#EXTM3U\n\
#EXT-X-VERSION:11\n\
#EXT-X-TARGETDURATION:2\n\
#EXT-X-DEFINE:NAME=\"ext\",VALUE=\"m4s\"\n\
#EXT-X-DEFINE:QUERYPARAM=\"token\"\n\
#EXT-X-DEFINE:IMPORT=\"base_dir\"\n\
#EXT-X-MAP:URI=\"{$base_dir}/init.mp4?t={$token}\"\n\
#EXTINF:2.0,\n\
{$base_dir}/seg0.{$ext}?t={$token}\n\
#EXT-X-ENDLIST\n";

        let out = parse_with_options(
            m3u8.as_bytes(),
            "https://example.com/hls/index.m3u8?token=xyz",
            Some(&imports),
            &Limits::default(),
        )
        .unwrap();
        let Playlist::Media(m) = out.playlist else {
            panic!("expected media playlist");
        };
        assert_eq!(
            m.segments[0].map.as_ref().unwrap().uri,
            "https://example.com/hls/v1/init.mp4?t=xyz"
        );
        assert_eq!(
            m.segments[0].uri,
            "https://example.com/hls/v1/seg0.m4s?t=xyz"
        );
    }

    #[test]
    fn parse_multivariant_playlist() {
        let m3u8 = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-SESSION-KEY:METHOD=AES-128,URI=\"key.bin\"\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",LANGUAGE=\"en\",DEFAULT=YES,AUTOSELECT=YES,URI=\"audio.m3u8\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=2500000,CODECS=\"avc1.640028,mp4a.40.2\",RESOLUTION=1920x1080,FRAME-RATE=29.970,VIDEO-RANGE=SDR,AUDIO=\"aud\"\n\
video_1080p.m3u8\n\
#EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=500000,URI=\"iframes.m3u8\"\n";

        let pl = parse(m3u8.as_bytes(), "https://example.com/master.m3u8").unwrap();
        let Playlist::Multivariant(mv) = pl else {
            panic!("expected multivariant");
        };
        assert_eq!(mv.variants.len(), 1);
        assert_eq!(mv.variants[0].bandwidth, 2_500_000);
        assert_eq!(mv.variants[0].resolution, Some((1920, 1080)));
        assert_eq!(mv.variants[0].uri, "https://example.com/video_1080p.m3u8");
        assert_eq!(mv.media.len(), 1);
        assert_eq!(mv.media[0].group_id, "aud");
        assert!(mv.media[0].default);
        assert_eq!(mv.session_keys.len(), 1);
        assert!(mv.session_keys[0].is_encrypted());
    }

    #[test]
    fn unknown_tags_ignored_and_malformed_emits_diagnostic() {
        let m3u8 = "#EXTM3U\n\
#EXT-X-FUTURE-TAG:FOO=BAR\n\
# a comment\n\
#EXT-X-VERSION:notanumber\n\
#EXT-X-TARGETDURATION:2\n\
#EXTINF:2.0,\n\
seg0.ts\n\
#EXT-X-ENDLIST\n";

        let out = parse_with_options(
            m3u8.as_bytes(),
            "https://example.com/index.m3u8",
            None,
            &Limits::default(),
        )
        .unwrap();
        assert!(!out.diagnostics.is_empty());
        assert_eq!(out.diagnostics[0].rule, "HLS-D02");
        let Playlist::Media(m) = out.playlist else {
            panic!("expected media");
        };
        assert_eq!(m.segments.len(), 1);
    }
}

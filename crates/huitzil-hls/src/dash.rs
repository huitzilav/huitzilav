// SPDX-License-Identifier: MPL-2.0
//! Static single-Period `SegmentBase` MPEG-DASH manifest parser and representation selector.
//!
//! Covers on-demand MPDs where each representation is a single ISOBMFF file addressed by
//! `SegmentBase` (`indexRange` pointing at a `sidx`, plus an `Initialization` byte range).
//! Refuses dynamic/live manifests, multi-Period manifests, `SegmentTemplate`/`SegmentList`,
//! and encrypted (`ContentProtection` / `encv` / `enca`) representations with typed errors.
use crate::uri::resolve_uri;
use std::borrow::Cow;
use std::ops::RangeInclusive;

/// Maximum accepted MPD manifest size (8 MiB).
pub const MAX_MANIFEST_BYTES: usize = 8 << 20;
/// Maximum accepted `Initialization` or `indexRange` span (64 MiB).
pub const MAX_HEAD_RANGE_BYTES: u64 = 64 << 20;
/// Maximum number of audio adaptation sets carried from one MPD.
pub const MAX_AUDIO_TRACKS: usize = 16;

/// Errors returned when parsing or validating a static `SegmentBase` MPEG-DASH MPD.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DashError {
    TooLarge,
    NotMpd,
    DynamicNotSupported,
    MultiplePeriodsNotSupported,
    EncryptionNotSupported,
    SegmentAddressingNotSupported,
    InvalidRange,
    HeadRangeTooLarge,
    InvalidBaseUrl,
    NoPlayableVideo,
}

impl std::fmt::Display for DashError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge => write!(f, "MPD manifest exceeds 8 MiB limit"),
            Self::NotMpd => write!(f, "input is not an MPEG-DASH MPD document"),
            Self::DynamicNotSupported => {
                write!(f, "dynamic (live) MPD manifests are not supported")
            }
            Self::MultiplePeriodsNotSupported => write!(f, "multi-Period MPDs are not supported"),
            Self::EncryptionNotSupported => write!(f, "encrypted DASH streams are not supported"),
            Self::SegmentAddressingNotSupported => {
                write!(f, "only single-file SegmentBase addressing is supported")
            }
            Self::InvalidRange => write!(f, "invalid byte range in SegmentBase/Initialization"),
            Self::HeadRangeTooLarge => write!(f, "Initialization or indexRange exceeds 64 MiB"),
            Self::InvalidBaseUrl => write!(f, "BaseURL does not resolve to an http(s) URL"),
            Self::NoPlayableVideo => write!(f, "MPD contains no playable video representation"),
        }
    }
}

impl std::error::Error for DashError {}

/// A selected `SegmentBase` representation ready to be fetched by range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DashTrack {
    pub id: String,
    pub url: String,
    /// Canonical ISO 639-2/T language code if declared on the adaptation set.
    pub language: Option<String>,
    pub mime_type: String,
    pub codecs: Option<String>,
    pub bandwidth: u64,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// Inclusive byte range of the initialization segment (`ftyp` + `moov`).
    pub init_range: RangeInclusive<u64>,
    /// Inclusive byte range of the segment index (`sidx`).
    pub index_range: RangeInclusive<u64>,
    /// Whether this representation's URL shares the manifest's trusted origin (scheme/host/port)
    /// and may receive credential headers.
    pub same_origin_credentials: bool,
}

/// Selected tracks from a static single-Period `SegmentBase` MPD.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DashPlan {
    pub video: DashTrack,
    /// Up to [`MAX_AUDIO_TRACKS`] highest-bandwidth audio representations (one per adaptation set).
    pub audio: Vec<DashTrack>,
}

/// Returns true if `bytes` begins with an MPEG-DASH `<MPD` root element (after optional UTF-8 BOM,
/// XML declaration, whitespace, and comments).
#[must_use]
pub fn looks_like_mpd(bytes: &[u8]) -> bool {
    let Ok(s) = std::str::from_utf8(bytes) else {
        return false;
    };
    let rest = skip_xml_prolog(s.strip_prefix('\u{feff}').unwrap_or(s));
    rest.starts_with("<MPD")
        && rest
            .as_bytes()
            .get(4)
            .is_some_and(|&b| b.is_ascii_whitespace() || b == b'>')
}

/// Parses a static single-Period `SegmentBase` MPD and selects the highest-bandwidth video
/// representation plus the highest-bandwidth audio representation per adaptation set (up to 16).
///
/// `manifest_url` is the http(s) URL of the manifest (or `None` for a local `.mpd` file, in which
/// case the MPD-level `<BaseURL>` must be an absolute `http(s)` URL and stands in as the credential
/// origin).
pub fn parse_static_mpd(
    manifest_bytes: &[u8],
    manifest_url: Option<&str>,
) -> Result<DashPlan, DashError> {
    if manifest_bytes.len() > MAX_MANIFEST_BYTES {
        return Err(DashError::TooLarge);
    }
    let text = std::str::from_utf8(manifest_bytes).map_err(|_| DashError::NotMpd)?;
    let body = skip_xml_prolog(text.strip_prefix('\u{feff}').unwrap_or(text));
    if !body.starts_with("<MPD") {
        return Err(DashError::NotMpd);
    }

    let mpd_open_end = body.find('>').ok_or(DashError::NotMpd)?;
    let mpd_attrs = &body[4..mpd_open_end];
    if attr(mpd_attrs, "type").is_some_and(|t| t.eq_ignore_ascii_case("dynamic")) {
        return Err(DashError::DynamicNotSupported);
    }
    if body.contains("<ContentProtection") {
        return Err(DashError::EncryptionNotSupported);
    }
    if body.contains("<SegmentTemplate") || body.contains("<SegmentList") {
        return Err(DashError::SegmentAddressingNotSupported);
    }

    // Count <Period elements (must be exactly 1).
    let periods = extract_elements(body, "Period");
    if periods.is_empty() {
        return Err(DashError::NotMpd);
    }
    if periods.len() > 1 {
        return Err(DashError::MultiplePeriodsNotSupported);
    }

    // Resolve MPD-level BaseURL and determine credential origin.
    let before_period = &body[mpd_open_end + 1..body.find("<Period").unwrap_or(body.len())];
    let mpd_base_tag = first_text_element(before_period, "BaseURL");
    let mpd_base = match (manifest_url, mpd_base_tag) {
        (Some(murl), Some(b)) => resolve_http_url(Some(murl), &b)?,
        (Some(murl), None) => resolve_http_url(None, murl)?,
        (None, Some(b)) => resolve_http_url(None, &b)?,
        (None, None) => return Err(DashError::InvalidBaseUrl),
    };
    let cred_origin = manifest_url.unwrap_or(&mpd_base);

    let period_inner = periods[0].1;
    let period_base = if let Some(b) = first_direct_base_url(period_inner, "AdaptationSet") {
        resolve_http_url(Some(&mpd_base), &b)?
    } else {
        mpd_base.clone()
    };

    let mut best_video: Option<DashTrack> = None;
    let mut audio_tracks: Vec<DashTrack> = Vec::new();

    for (aset_attrs, aset_inner) in extract_elements(period_inner, "AdaptationSet") {
        let aset_mime = attr(aset_attrs, "mimeType").unwrap_or_default();
        let aset_ctype = attr(aset_attrs, "contentType").unwrap_or_default();
        let aset_lang = attr(aset_attrs, "lang")
            .and_then(|l| huitzil_core::lang::parse_language(&l))
            .map(|t| t.base);
        let aset_base = if let Some(b) = first_direct_base_url(aset_inner, "Representation") {
            resolve_http_url(Some(&period_base), &b)?
        } else {
            period_base.clone()
        };

        let mut best_aset_audio: Option<DashTrack> = None;

        for (rep_attrs, rep_inner) in extract_elements(aset_inner, "Representation") {
            let mime = attr(rep_attrs, "mimeType").unwrap_or_else(|| aset_mime.clone());
            let is_video = aset_ctype.eq_ignore_ascii_case("video") || mime.starts_with("video/");
            let is_audio = aset_ctype.eq_ignore_ascii_case("audio") || mime.starts_with("audio/");
            if !is_video && !is_audio {
                continue;
            }
            let codecs = attr(rep_attrs, "codecs")
                .or_else(|| attr(aset_attrs, "codecs"))
                .map(Cow::into_owned);
            if codecs
                .as_deref()
                .is_some_and(|c| c.contains("encv") || c.contains("enca"))
            {
                return Err(DashError::EncryptionNotSupported);
            }
            let rep_base = if let Some(b) = first_text_element(rep_inner, "BaseURL") {
                resolve_http_url(Some(&aset_base), &b)?
            } else {
                aset_base.clone()
            };
            let Some((init_range, index_range)) = parse_segment_base(rep_inner)? else {
                continue;
            };
            let bandwidth = attr(rep_attrs, "bandwidth")
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(0);
            let track = DashTrack {
                id: attr(rep_attrs, "id").unwrap_or_default().into_owned(),
                same_origin_credentials: same_origin(cred_origin, &rep_base),
                url: rep_base,
                language: aset_lang.clone(),
                mime_type: mime.into_owned(),
                codecs,
                bandwidth,
                width: attr(rep_attrs, "width").and_then(|v| v.parse().ok()),
                height: attr(rep_attrs, "height").and_then(|v| v.parse().ok()),
                init_range,
                index_range,
            };

            if is_video {
                if best_video
                    .as_ref()
                    .is_none_or(|cur| track.bandwidth > cur.bandwidth)
                {
                    best_video = Some(track);
                }
            } else if is_audio
                && best_aset_audio
                    .as_ref()
                    .is_none_or(|cur| track.bandwidth > cur.bandwidth)
            {
                best_aset_audio = Some(track);
            }
        }

        if let Some(a) = best_aset_audio
            && audio_tracks.len() < MAX_AUDIO_TRACKS
        {
            audio_tracks.push(a);
        }
    }

    let video = best_video.ok_or(DashError::NoPlayableVideo)?;
    Ok(DashPlan {
        video,
        audio: audio_tracks,
    })
}

type SegmentBaseRanges = (RangeInclusive<u64>, RangeInclusive<u64>);

fn parse_segment_base(rep_inner: &str) -> Result<Option<SegmentBaseRanges>, DashError> {
    let seg_bases = extract_elements(rep_inner, "SegmentBase");
    let Some((sb_attrs, sb_inner)) = seg_bases.first() else {
        return Ok(None);
    };
    let Some(idx_str) = attr(sb_attrs, "indexRange") else {
        return Ok(None);
    };
    let index_range = parse_byte_range(&idx_str)?;
    let init_tag = find_tag_attrs(sb_inner, "Initialization").ok_or(DashError::InvalidRange)?;
    if attr(init_tag, "sourceURL").is_some() {
        return Err(DashError::SegmentAddressingNotSupported);
    }
    let init_str = attr(init_tag, "range").ok_or(DashError::InvalidRange)?;
    let init_range = parse_byte_range(&init_str)?;
    Ok(Some((init_range, index_range)))
}

fn parse_byte_range(s: &str) -> Result<RangeInclusive<u64>, DashError> {
    let (a, b) = s.trim().split_once('-').ok_or(DashError::InvalidRange)?;
    let start = a.parse::<u64>().map_err(|_| DashError::InvalidRange)?;
    let end = b.parse::<u64>().map_err(|_| DashError::InvalidRange)?;
    if end < start {
        return Err(DashError::InvalidRange);
    }
    let len = end - start + 1;
    if len > MAX_HEAD_RANGE_BYTES {
        return Err(DashError::HeadRangeTooLarge);
    }
    Ok(start..=end)
}

fn resolve_http_url(base: Option<&str>, reference: &str) -> Result<String, DashError> {
    let r = reference.trim();
    let resolved = match base {
        Some(b) => resolve_uri(b, r),
        None => r.to_owned(),
    };
    if resolved.starts_with("http://") || resolved.starts_with("https://") {
        Ok(resolved)
    } else {
        Err(DashError::InvalidBaseUrl)
    }
}

fn same_origin(origin_url: &str, target_url: &str) -> bool {
    fn parse(u: &str) -> Option<(&str, &str, u16)> {
        let (scheme, rest) = u.split_once("://")?;
        let default_port = match scheme {
            "http" => 80,
            "https" => 443,
            _ => return None,
        };
        let auth = rest.split('/').next()?;
        let (host, port) = match auth.rsplit_once(':') {
            Some((h, p)) if p.bytes().all(|b| b.is_ascii_digit()) => (h, p.parse::<u16>().ok()?),
            _ => (auth, default_port),
        };
        Some((scheme, host, port))
    }
    let (Some((s1, h1, p1)), Some((s2, h2, p2))) = (parse(origin_url), parse(target_url)) else {
        return false;
    };
    h1.eq_ignore_ascii_case(h2)
        && ((s1 == s2 && p1 == p2) || (s1 == "http" && s2 == "https" && p1 == 80 && p2 == 443))
}

fn skip_xml_prolog(mut s: &str) -> &str {
    loop {
        s = s.trim_start();
        if let Some(rest) = s.strip_prefix("<?")
            && let Some(end) = rest.find("?>")
        {
            s = &rest[end + 2..];
            continue;
        }
        if let Some(rest) = s.strip_prefix("<!--")
            && let Some(end) = rest.find("-->")
        {
            s = &rest[end + 3..];
            continue;
        }
        return s;
    }
}

fn first_direct_base_url<'a>(xml: &'a str, stop_before_tag: &str) -> Option<Cow<'a, str>> {
    let stop_needle = format!("<{stop_before_tag}");
    let prefix = match xml.find(&stop_needle) {
        Some(i) => &xml[..i],
        None => xml,
    };
    first_text_element(prefix, "BaseURL")
}

fn first_text_element<'a>(xml: &'a str, tag: &str) -> Option<Cow<'a, str>> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let start = xml.find(&open)?;
    let after = &xml[start + open.len()..];
    let gt = after.find('>')?;
    let body = &after[gt + 1..];
    let end = body.find(&close)?;
    Some(decode_references(body[..end].trim()))
}

fn find_tag_attrs<'a>(xml: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}");
    let start = xml.find(&open)?;
    let after = &xml[start + open.len()..];
    let gt = after.find('>')?;
    Some(after[..gt].trim_end_matches('/'))
}

fn extract_elements<'a>(xml: &'a str, tag: &str) -> Vec<(&'a str, &'a str)> {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut out = Vec::new();
    let mut pos = 0usize;
    while let Some(rel) = xml[pos..].find(&open) {
        let start = pos + rel;
        let after_name = start + open.len();
        if !xml
            .as_bytes()
            .get(after_name)
            .is_some_and(|&b| b.is_ascii_whitespace() || b == b'>' || b == b'/')
        {
            pos = after_name;
            continue;
        }
        let Some(gt_rel) = xml[after_name..].find('>') else {
            break;
        };
        let gt = after_name + gt_rel;
        let attrs = &xml[after_name..gt];
        if attrs.trim_end().ends_with('/') {
            out.push((attrs.trim_end_matches('/'), ""));
            pos = gt + 1;
            continue;
        }
        let Some(end_rel) = xml[gt + 1..].find(&close) else {
            break;
        };
        let body_end = gt + 1 + end_rel;
        out.push((attrs, &xml[gt + 1..body_end]));
        pos = body_end + close.len();
    }
    out
}

fn attr<'a>(attrs: &'a str, name: &str) -> Option<Cow<'a, str>> {
    let needle = format!("{name}=");
    let mut pos = 0usize;
    while let Some(rel) = attrs[pos..].find(&needle) {
        let idx = pos + rel;
        let boundary_ok = idx == 0 || attrs.as_bytes()[idx - 1].is_ascii_whitespace();
        if !boundary_ok {
            pos = idx + needle.len();
            continue;
        }
        let rest = &attrs[idx + needle.len()..];
        let quote = *rest.as_bytes().first()?;
        if quote != b'"' && quote != b'\'' {
            return None;
        }
        let val_rest = &rest[1..];
        let end = val_rest.find(quote as char)?;
        return Some(decode_references(&val_rest[..end]));
    }
    None
}

/// HLS-D49: replaces character references and the five names that XML 1.0 (4.6) defines. What isn't
/// one of them stays as it is.
fn decode_references(text: &str) -> Cow<'_, str> {
    if !text.contains('&') {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        // Another `&` before the `;` means that this one stands for itself.
        let end = rest[1..].find([';', '&']).map_or(rest.len(), |i| 1 + i);
        let known = rest[end..]
            .starts_with(';')
            .then(|| referenced_char(&rest[1..end]));
        match known.flatten() {
            Some(c) => {
                out.push(c);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    Cow::Owned(out)
}

/// The character that `&name;` stands for.
fn referenced_char(name: &str) -> Option<char> {
    let Some(number) = name.strip_prefix('#') else {
        return Some(match name {
            "amp" => '&',
            "lt" => '<',
            "gt" => '>',
            "quot" => '"',
            "apos" => '\'',
            _ => return None,
        });
    };
    let (digits, radix) = match number.strip_prefix('x') {
        Some(hex) => (hex, 16),
        None => (number, 10),
    };
    // `from_str_radix` alone would accept a sign.
    if !digits.chars().all(|c| c.is_digit(radix)) {
        return None;
    }
    let c = char::from_u32(u32::from_str_radix(digits, radix).ok()?)?;
    // XML 1.0 (2.2) allows only these of the first 32.
    (c >= ' ' || matches!(c, '\t' | '\n' | '\r')).then_some(c)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_MPD: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!-- comment -->
<MPD type="static" mediaPresentationDuration="PT10M">
  <BaseURL>https://cdn.example.com/media/</BaseURL>
  <Period>
    <AdaptationSet mimeType="video/mp4" contentType="video">
      <Representation id="v1" bandwidth="1000000" codecs="avc1.640028" width="1280" height="720">
        <BaseURL>video_720.mp4</BaseURL>
        <SegmentBase indexRange="800-1599"><Initialization range="0-799"/></SegmentBase>
      </Representation>
      <Representation id="v2" bandwidth="4000000" codecs="avc1.640028" width="1920" height="1080">
        <BaseURL>video_1080.mp4</BaseURL>
        <SegmentBase indexRange="800-1999"><Initialization range="0-799"/></SegmentBase>
      </Representation>
    </AdaptationSet>
    <AdaptationSet mimeType="audio/mp4" lang="en-US">
      <Representation id="a1" bandwidth="128000" codecs="mp4a.40.2">
        <BaseURL>audio_en.mp4</BaseURL>
        <SegmentBase indexRange="600-999"><Initialization range="0-599"/></SegmentBase>
      </Representation>
    </AdaptationSet>
    <AdaptationSet mimeType="audio/mp4" lang="de-DE">
      <Representation id="a2" bandwidth="192000" codecs="mp4a.40.2">
        <BaseURL>https://other.example.net/audio_de.mp4</BaseURL>
        <SegmentBase indexRange="600-999"><Initialization range="0-599"/></SegmentBase>
      </Representation>
    </AdaptationSet>
  </Period>
</MPD>"#;

    #[test]
    fn parses_static_segment_base_mpd_and_scopes_credentials() {
        assert!(looks_like_mpd(SAMPLE_MPD.as_bytes()));
        let plan = parse_static_mpd(
            SAMPLE_MPD.as_bytes(),
            Some("https://cdn.example.com/app.mpd"),
        )
        .unwrap();
        assert_eq!(plan.video.id, "v2");
        assert_eq!(
            plan.video.url,
            "https://cdn.example.com/media/video_1080.mp4"
        );
        assert_eq!(plan.video.init_range, 0..=799);
        assert_eq!(plan.video.index_range, 800..=1999);
        assert!(plan.video.same_origin_credentials);

        assert_eq!(plan.audio.len(), 2);
        assert_eq!(plan.audio[0].language.as_deref(), Some("eng"));
        assert!(plan.audio[0].same_origin_credentials);
        assert_eq!(plan.audio[1].language.as_deref(), Some("deu"));
        assert!(!plan.audio[1].same_origin_credentials);
    }

    /// HLS-D49: addresses and attributes are written with character references.
    #[test]
    fn character_references_are_decoded() {
        let mpd = SAMPLE_MPD
            .replace("media/</BaseURL>", "media/</BaseURL><!-- a &amp; b -->")
            .replace(
                "video_1080.mp4",
                "video_1080.mp4?a=1&amp;b=&#50;&#x26;c=&unknown;&amp;lt;&",
            )
            .replace(
                "id=\"v2\"",
                "id=\"&lt;v&#x32;&gt;&quot;&apos;&#0;&#xD800;\"",
            );
        let url = Some("https://cdn.example.com/app.mpd");
        let plan = parse_static_mpd(mpd.as_bytes(), url).unwrap();
        assert_eq!(
            plan.video.url,
            "https://cdn.example.com/media/video_1080.mp4?a=1&b=2&c=&unknown;&lt;&"
        );
        assert_eq!(plan.video.id, "<v2>\"'&#0;&#xD800;");
    }

    #[test]
    fn refuses_dynamic_encrypted_and_template_mpds() {
        let dyn_mpd = SAMPLE_MPD.replace("type=\"static\"", "type=\"dynamic\"");
        assert_eq!(
            parse_static_mpd(dyn_mpd.as_bytes(), None),
            Err(DashError::DynamicNotSupported)
        );
        let enc_mpd = SAMPLE_MPD.replace("<Period>", "<Period><ContentProtection/>");
        assert_eq!(
            parse_static_mpd(enc_mpd.as_bytes(), None),
            Err(DashError::EncryptionNotSupported)
        );
        let tpl_mpd = SAMPLE_MPD.replace("<SegmentBase", "<SegmentTemplate");
        assert_eq!(
            parse_static_mpd(tpl_mpd.as_bytes(), None),
            Err(DashError::SegmentAddressingNotSupported)
        );
    }
}

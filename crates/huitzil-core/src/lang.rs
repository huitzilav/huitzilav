// SPDX-License-Identifier: MPL-2.0
//! ISO 639 / BCP-47 language matching and audio/subtitle track ranking.
use crate::{AudioProfile, CodecId, Track, TrackKind};

/// Parsed BCP-47 language tag normalized to canonical ISO 639-2/T.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanguageTag {
    /// Canonical lowercase ISO 639-2/T (or 639-3) code, e.g. `"eng"`, `"deu"`, `"zho"`.
    pub base: String,
    /// Optional 4-letter ISO 15924 script (lowercased), e.g. `"hans"`, `"hant"`.
    pub script: Option<String>,
    /// Optional 2-letter or 3-digit region (lowercased), e.g. `"gb"`, `"us"`, `"tw"`.
    pub region: Option<String>,
}

/// Parses a language label (BCP-47, ISO 639-1/2B/2T/3, or common English name).
/// Returns `None` for empty labels, `"und"`, `"mul"`, `"zxx"`, or unrecognized noise.
#[must_use]
pub fn parse_language(label: &str) -> Option<LanguageTag> {
    let trimmed = label.trim();
    if trimmed.is_empty() {
        return None;
    }
    let mut parts = trimmed.split(['-', '_']).filter(|s| !s.is_empty());
    let first = parts.next()?.to_ascii_lowercase();
    if matches!(first.as_str(), "und" | "mul" | "zxx" | "none") {
        return None;
    }
    let base = canonical_base(&first)?;
    let mut script: Option<String> = None;
    let mut region: Option<String> = None;

    for part in parts {
        let lower = part.to_ascii_lowercase();
        if script.is_none() && lower.len() == 4 && lower.bytes().all(|b| b.is_ascii_alphabetic()) {
            script = Some(lower);
        } else if region.is_none()
            && ((lower.len() == 2 && lower.bytes().all(|b| b.is_ascii_alphabetic()))
                || (lower.len() == 3 && lower.bytes().all(|b| b.is_ascii_digit())))
        {
            region = Some(lower);
        }
    }

    // Infer Chinese script from region when script wasn't explicitly stated.
    if base == "zho"
        && script.is_none()
        && let Some(r) = region.as_deref()
    {
        match r {
            "cn" | "sg" => script = Some("hans".into()),
            "tw" | "hk" | "mo" => script = Some("hant".into()),
            _ => {}
        }
    }

    Some(LanguageTag {
        base: base.into(),
        script,
        region,
    })
}

/// Scores how well `track_lang` matches `preference`.
///
/// Higher `(script_score, region_score)` is better.
/// When `strict_script` is true (recommended for subtitles), an explicit script mismatch
/// (e.g. `zh-Hant` vs `zh-CN`) returns `None`.
#[must_use]
pub fn match_language(
    preference: &LanguageTag,
    track_lang: &LanguageTag,
    strict_script: bool,
) -> Option<(u8, u8)> {
    if preference.base != track_lang.base {
        return None;
    }
    let script_score = match (&preference.script, &track_lang.script) {
        (Some(a), Some(b)) if a == b => 2,
        (None, None) => 2,
        (Some(_), Some(_)) => {
            if strict_script {
                return None;
            }
            0
        }
        _ => 1,
    };
    let region_score = match (&preference.region, &track_lang.region) {
        (Some(a), Some(b)) if a == b => 2,
        (None, None) => 2,
        (Some(_), Some(_)) => 0,
        _ => 1,
    };
    Some((script_score, region_score))
}

/// Picks the best audio track ID given ordered language preferences.
///
/// - Skips tracks with `CodecId::Unknown(_)`.
/// - Within the first matching preference, ranks programme mix ahead of audio description
///   (`visual_impaired`) and `commentary`, then optional lossless preference (without overriding
///   E-AC-3 or higher channel counts), then container `default`, then channel count.
/// - If no preference matches, falls back to the container `default` audio track, or the first
///   playable audio track.
#[must_use]
pub fn select_audio_track(
    tracks: &[Track],
    preferred_languages: &[&str],
    prefer_lossless: bool,
) -> Option<u32> {
    let playable: Vec<&Track> = tracks
        .iter()
        .filter(|t| t.kind == TrackKind::Audio && !matches!(t.codec.codec, CodecId::Unknown(_)))
        .collect();
    if playable.is_empty() {
        return None;
    }

    for pref_str in preferred_languages {
        let Some(pref) = parse_language(pref_str) else {
            continue;
        };
        let mut candidates: Vec<(&Track, (u8, u8))> = playable
            .iter()
            .filter_map(|&t| {
                let tag = parse_language(t.language.as_deref()?)?;
                let score = match_language(&pref, &tag, false)?;
                Some((t, score))
            })
            .collect();
        if candidates.is_empty() {
            continue;
        }
        let max_channels = candidates
            .iter()
            .map(|(t, _)| t.codec.audio.map_or(0, |a| a.channels))
            .max()
            .unwrap_or(0);
        candidates.sort_by(|(ta, sa), (tb, sb)| {
            let key = |t: &Track, lang_score: (u8, u8)| {
                let programme = !t.visual_impaired && !t.commentary;
                let channels = t.codec.audio.map_or(0, |a| a.channels);
                let lossless_bonus = prefer_lossless
                    && channels >= max_channels
                    && (is_lossless_audio(t) || t.codec.codec == CodecId::Eac3);
                (programme, lossless_bonus, lang_score, t.default, channels)
            };
            key(tb, *sb).cmp(&key(ta, *sa))
        });
        return Some(candidates[0].0.id);
    }

    playable
        .iter()
        .find(|t| t.default && !t.visual_impaired && !t.commentary)
        .or_else(|| playable.iter().find(|t| t.default))
        .or_else(|| playable.first())
        .map(|t| t.id)
}

/// Picks the best subtitle track ID given ordered language preferences.
///
/// Uses strict script matching (`zh-Hant` never matches `zh-CN`), ranks full subtitles over
/// SDH (`hearing_impaired`), `forced`, and `commentary`, and ranks text over bitmap.
/// Returns `None` when no preference matches.
#[must_use]
pub fn select_subtitle_track(tracks: &[Track], preferred_languages: &[&str]) -> Option<u32> {
    let subs: Vec<&Track> = tracks
        .iter()
        .filter(|t| t.kind == TrackKind::Subtitle)
        .collect();
    if subs.is_empty() {
        return None;
    }

    for pref_str in preferred_languages {
        let Some(pref) = parse_language(pref_str) else {
            continue;
        };
        let mut candidates: Vec<(&Track, (u8, u8))> = subs
            .iter()
            .filter_map(|&t| {
                let tag = parse_language(t.language.as_deref()?)?;
                let score = match_language(&pref, &tag, true)?;
                Some((t, score))
            })
            .collect();
        if candidates.is_empty() {
            continue;
        }
        candidates.sort_by(|(ta, sa), (tb, sb)| {
            let key = |t: &Track, lang_score: (u8, u8)| {
                let full_dialogue = !t.hearing_impaired && !t.forced && !t.commentary;
                let text = matches!(
                    t.codec.codec,
                    CodecId::SubRip | CodecId::WebVtt | CodecId::Ass
                );
                (
                    lang_score,
                    full_dialogue,
                    !t.commentary,
                    !t.forced,
                    text,
                    t.default,
                )
            };
            key(tb, *sb).cmp(&key(ta, *sa))
        });
        return Some(candidates[0].0.id);
    }

    None
}

fn is_lossless_audio(track: &Track) -> bool {
    match track.codec.codec {
        CodecId::Flac | CodecId::Alac | CodecId::TrueHd | CodecId::Pcm { .. } | CodecId::PcmS8 => {
            true
        }
        CodecId::Dts => matches!(
            track.codec.audio.and_then(|a| a.profile),
            Some(AudioProfile::DtsHdMa | AudioProfile::DtsX)
        ),
        _ => false,
    }
}

fn canonical_base(code: &str) -> Option<&str> {
    match code {
        "en" | "eng" | "english" => Some("eng"),
        "de" | "deu" | "ger" | "german" => Some("deu"),
        "fr" | "fra" | "fre" | "french" => Some("fra"),
        "es" | "spa" | "spanish" => Some("spa"),
        "it" | "ita" | "italian" => Some("ita"),
        "pt" | "por" | "portuguese" => Some("por"),
        "nl" | "nld" | "dut" | "dutch" => Some("nld"),
        "ru" | "rus" | "russian" => Some("rus"),
        "ja" | "jpn" | "japanese" => Some("jpn"),
        "ko" | "kor" | "korean" => Some("kor"),
        // CLDR aliases Mandarin (`cmn`) onto `zho`; Cantonese (`yue`) and Min Nan (`nan`) stay distinct.
        "zh" | "zho" | "chi" | "cmn" | "chinese" => Some("zho"),
        "yue" | "cantonese" => Some("yue"),
        "nan" => Some("nan"),
        "ar" | "ara" | "arabic" => Some("ara"),
        "pl" | "pol" | "polish" => Some("pol"),
        "sv" | "swe" | "swedish" => Some("swe"),
        "da" | "dan" | "danish" => Some("dan"),
        "no" | "nor" | "nb" | "nob" | "nn" | "nno" | "norwegian" => Some("nor"),
        "fi" | "fin" | "finnish" => Some("fin"),
        "tr" | "tur" | "turkish" => Some("tur"),
        "cs" | "ces" | "cze" | "czech" => Some("ces"),
        "sk" | "slk" | "slo" | "slovak" => Some("slk"),
        "hu" | "hun" | "hungarian" => Some("hun"),
        "ro" | "ron" | "rum" | "romanian" => Some("ron"),
        "el" | "ell" | "gre" | "greek" => Some("ell"),
        "he" | "heb" | "hebrew" => Some("heb"),
        "th" | "tha" | "thai" => Some("tha"),
        "vi" | "vie" | "vietnamese" => Some("vie"),
        "uk" | "ukr" | "ukrainian" => Some("ukr"),
        "bg" | "bul" | "bulgarian" => Some("bul"),
        "hr" | "hrv" | "croatian" => Some("hrv"),
        "sr" | "srp" | "serbian" => Some("srp"),
        "sl" | "slv" | "slovenian" => Some("slv"),
        "et" | "est" | "estonian" => Some("est"),
        "lv" | "lav" | "latvian" => Some("lav"),
        "lt" | "lit" | "lithuanian" => Some("lit"),
        "is" | "isl" | "ice" | "icelandic" => Some("isl"),
        "id" | "ind" | "indonesian" => Some("ind"),
        "ms" | "msa" | "may" | "malay" => Some("msa"),
        "hi" | "hin" | "hindi" => Some("hin"),
        "fa" | "fas" | "per" | "persian" => Some("fas"),
        "ca" | "cat" | "catalan" => Some("cat"),
        "eu" | "eus" | "baq" | "basque" => Some("eus"),
        "gl" | "glg" | "galician" => Some("glg"),
        "sq" | "sqi" | "alb" | "albanian" => Some("sqi"),
        "mk" | "mkd" | "mac" | "macedonian" => Some("mkd"),
        "bs" | "bos" | "bosnian" => Some("bos"),
        "az" | "aze" | "azerbaijani" => Some("aze"),
        "ur" | "urd" | "urdu" => Some("urd"),
        other
            if (2..=3).contains(&other.len()) && other.bytes().all(|b| b.is_ascii_alphabetic()) =>
        {
            Some(other)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AudioParams, CodecConfig, Rational};

    fn audio_track(id: u32, lang: Option<&str>, codec: CodecId, channels: u16) -> Track {
        Track {
            id,
            kind: TrackKind::Audio,
            time_base: Rational::new(1, 48_000),
            codec: CodecConfig {
                codec,
                extradata: vec![],
                video: None,
                audio: Some(AudioParams {
                    profile: None,
                    sample_rate: 48_000,
                    channels,
                    bits_per_sample: None,
                }),
                nal_format: None,
            },
            language: lang.map(Into::into),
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
            block_addition_mappings: vec![],
        }
    }

    fn sub_track(id: u32, lang: Option<&str>, codec: CodecId) -> Track {
        Track {
            id,
            kind: TrackKind::Subtitle,
            time_base: Rational::new(1, 1_000),
            codec: CodecConfig {
                codec,
                extradata: vec![],
                video: None,
                audio: None,
                nal_format: None,
            },
            language: lang.map(Into::into),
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
            block_addition_mappings: vec![],
        }
    }

    #[test]
    fn folds_iso_codes_and_respects_chinese_scripts() {
        let en_gb = parse_language("en-GB").unwrap();
        let eng = parse_language("eng").unwrap();
        let en_us = parse_language("en-US").unwrap();
        assert!(match_language(&en_gb, &en_gb, true) > match_language(&en_gb, &eng, true));
        assert!(match_language(&en_gb, &eng, true) > match_language(&en_gb, &en_us, true));

        let hant = parse_language("zh-Hant").unwrap();
        let tw = parse_language("zh-TW").unwrap();
        let cn = parse_language("zh-CN").unwrap();
        let bare = parse_language("zho").unwrap();
        let yue = parse_language("yue").unwrap();
        assert!(match_language(&hant, &tw, true).is_some());
        assert!(match_language(&hant, &bare, true).is_some());
        assert!(match_language(&hant, &cn, true).is_none());
        assert!(match_language(&hant, &yue, true).is_none());
        assert!(parse_language("und").is_none());
    }

    #[test]
    fn audio_prefers_programme_mix_and_lossless() {
        let mut ad = audio_track(1, Some("eng"), CodecId::Aac, 6);
        ad.visual_impaired = true;
        let aac = audio_track(2, Some("en"), CodecId::Aac, 6);
        let truehd = audio_track(3, Some("english"), CodecId::TrueHd, 6);
        let tracks = [ad, aac, truehd];

        assert_eq!(select_audio_track(&tracks, &["en"], false), Some(2));
        assert_eq!(select_audio_track(&tracks, &["en"], true), Some(3));
    }

    #[test]
    fn subtitles_reject_opposite_script_and_prefer_full_text() {
        let cn = sub_track(1, Some("zh-CN"), CodecId::SubRip);
        let mut sdh = sub_track(2, Some("en"), CodecId::SubRip);
        sdh.hearing_impaired = true;
        let pgs = sub_track(3, Some("eng"), CodecId::HdmvPgs);
        let srt = sub_track(4, Some("eng"), CodecId::SubRip);

        assert_eq!(
            select_subtitle_track(std::slice::from_ref(&cn), &["zh-Hant"]),
            None
        );
        assert_eq!(
            select_subtitle_track(&[cn, sdh, pgs, srt], &["en"]),
            Some(4)
        );
    }
}

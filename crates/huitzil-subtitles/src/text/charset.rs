// SPDX-License-Identifier: MPL-2.0
//! Legacy Windows code-page recovery for non-UTF-8 SubRip and ASS subtitle packets.
//!
//! Valid UTF-8 is returned unchanged with zero allocation, and damaged UTF-8 stays UTF-8. CJK tracks and unlabelled streams
//! where >2/3 of alphabetic/high bytes are above 0x7F are left to lossy UTF-8.
use encoding_rs::*;
use huitzil_core::lang::parse_language;
use std::borrow::Cow;

/// Decodes up to `max` bytes as UTF-8, falling back to a language-selected Windows code page
/// when the input is not valid UTF-8.
pub(super) fn decode_text<'a>(bytes: &'a [u8], max: usize, language: Option<&str>) -> Cow<'a, str> {
    let slice = truncate_bytes(bytes, max);
    if let Ok(s) = std::str::from_utf8(slice) {
        return Cow::Borrowed(s);
    }
    if mostly_utf8(slice) {
        return String::from_utf8_lossy(slice);
    }
    let Some(page) = pick_code_page(slice, language) else {
        return String::from_utf8_lossy(slice);
    };
    let (text, _) = page.decode_without_bom_handling(slice);
    // The tables give control characters for bytes without a letter. No renderer has a use for them.
    if text.contains(|c| UNUSED.contains(&c)) {
        Cow::Owned(text.replace(|c| UNUSED.contains(&c), "\u{FFFD}"))
    } else {
        text
    }
}

const UNUSED: std::ops::RangeInclusive<char> = '\u{80}'..='\u{9F}';

/// TXT-D17: text in an old code page hardly ever has byte sequences of UTF-8.
fn mostly_utf8(bytes: &[u8]) -> bool {
    let (mut good, mut bad) = (0, 0);
    for chunk in bytes.utf8_chunks() {
        good += chunk.valid().chars().filter(|c| !c.is_ascii()).count();
        bad += usize::from(!chunk.invalid().is_empty());
    }
    good > bad
}

fn truncate_bytes(bytes: &[u8], max: usize) -> &[u8] {
    if bytes.len() <= max {
        return bytes;
    }
    let mut end = max;
    let floor = max.saturating_sub(3);
    while end > floor && (bytes[end] & 0xC0) == 0x80 {
        end -= 1;
    }
    &bytes[..end]
}

fn pick_code_page(bytes: &[u8], language: Option<&str>) -> Option<&'static Encoding> {
    let lang = language.and_then(parse_language);
    if let Some(tag) = &lang {
        return match tag.base.as_str() {
            // Multi-byte CJK encodings: leave alone.
            "jpn" | "zho" | "kor" | "yue" | "nan" => None,
            "tur" | "aze" => Some(WINDOWS_1254),
            "ces" | "slk" | "pol" | "hun" | "hrv" | "slv" | "ron" | "bos" | "srp" | "sqi" => {
                Some(WINDOWS_1250)
            }
            "rus" | "ukr" | "bel" | "bul" | "mkd" => Some(WINDOWS_1251),
            "ell" => Some(WINDOWS_1253),
            "heb" => Some(WINDOWS_1255),
            "ara" | "fas" | "urd" => Some(WINDOWS_1256),
            "est" | "lav" | "lit" => Some(WINDOWS_1257),
            "vie" => Some(WINDOWS_1258),
            "tha" => Some(WINDOWS_874),
            "isl" | "fao" => Some(WINDOWS_1252),
            _ => Some(latin_or_turkish(bytes)),
        };
    }

    // Without a language tag: if >2/3 of letter-like bytes are high bytes (>0x7F),
    // it's likely Cyrillic/Greek/Arabic and a Latin page would produce mojibake.
    let mut high = 0usize;
    let mut letters = 0usize;
    for &b in bytes {
        if b >= 0x80 {
            high += 1;
            letters += 1;
        } else if b.is_ascii_alphabetic() {
            letters += 1;
        }
    }
    if letters > 0 && high * 3 > letters * 2 {
        return None;
    }
    Some(latin_or_turkish(bytes))
}

fn latin_or_turkish(bytes: &[u8]) -> &'static Encoding {
    // Bytes unique to Turkish in CP1254 (Ğ=0xD0, İ=0xDD, Ş=0xDE, ğ=0xF0, ı=0xFD, ş=0xFE).
    if bytes
        .iter()
        .any(|&b| matches!(b, 0xD0 | 0xDD | 0xDE | 0xF0 | 0xFD | 0xFE))
    {
        WINDOWS_1254
    } else {
        WINDOWS_1252
    }
}

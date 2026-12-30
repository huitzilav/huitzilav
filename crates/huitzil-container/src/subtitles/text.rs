// SPDX-License-Identifier: MPL-2.0
use super::*;
use huitzil_core::{HintPriority, TransportHint};

pub(super) fn load(source: &mut impl ByteSource, limit: u64) -> Result<Vec<u8>, Error> {
    let too_large = || Error::Limit("text subtitle bytes".into());
    let mut bytes = Vec::new();
    let size = source.size();
    if let Some(len) = size {
        if len > limit {
            return Err(too_large());
        }
        source.hint(TransportHint::WillRead {
            offset: 0,
            len,
            priority: HintPriority::Now,
        });
        bytes
            .try_reserve_exact(usize::try_from(len).map_err(|_| too_large())?)
            .map_err(oom)?;
    }
    let mut buf = [0; 16384];
    loop {
        let offset = bytes.len() as u64;
        if size == Some(offset) {
            break;
        }
        let len = size
            .unwrap_or(limit.saturating_add(1))
            .saturating_sub(offset)
            .min(buf.len() as u64) as usize;
        let n = source.read_at(offset, &mut buf[..len]).map_err(Error::Io)?;
        if n == 0 {
            break;
        }
        if n > len {
            return Err(Error::Data("invalid read count".into()));
        }
        if offset + n as u64 > limit {
            return Err(too_large());
        }
        bytes.try_reserve(n).map_err(oom)?;
        bytes.extend_from_slice(&buf[..n]);
    }
    Ok(bytes)
}

#[cfg(any(feature = "ass", feature = "srt"))]
fn fallback(cp: u32) -> Result<(&'static encoding_rs::Encoding, &'static str), Error> {
    use encoding_rs::*;
    Ok(match cp {
        1252 => (WINDOWS_1252, "SUB-D06 windows-1252"),
        1251 => (WINDOWS_1251, "SUB-D06 windows-1251"),
        932 => (SHIFT_JIS, "SUB-D06 Shift_JIS"),
        936 => (GBK, "SUB-D06 GBK"),
        949 => (EUC_KR, "SUB-D06 EUC-KR"),
        950 => (BIG5, "SUB-D06 Big5"),
        65001 => (UTF_8, "SUB-D06 UTF-8"),
        _ => return Err(Error::Unsupported("unknown subtitle code page".into())),
    })
}

pub(super) struct Text<'a> {
    pub content: String,
    raw: &'a [u8],
    bom: usize,
    wide: Option<fn([u8; 2]) -> u16>,
    same_offsets: bool,
    pub fallback: Option<&'static str>,
}

impl<'a> Text<'a> {
    pub fn decode(raw: &'a [u8], vtt: bool, _page: Option<u32>) -> Result<Self, Error> {
        #[cfg(any(feature = "ass", feature = "srt"))]
        let legacy = if vtt {
            None
        } else {
            Some(fallback(_page.unwrap_or(1252))?)
        };
        let mut text = Self {
            content: String::new(),
            raw,
            bom: 0,
            wide: None,
            same_offsets: false,
            fallback: None,
        };
        let wide: Option<fn([u8; 2]) -> u16> = match raw {
            [255, 254, ..] => Some(u16::from_le_bytes),
            [254, 255, ..] => Some(u16::from_be_bytes),
            _ => None,
        };
        if let Some(word) = wide {
            text.wide = wide;
            text.bom = 2;
            let (units, remainder) = raw[2..].as_chunks::<2>();
            text.content
                .try_reserve(units.len().saturating_mul(3).saturating_add(3))
                .map_err(oom)?;
            text.content.extend(
                char::decode_utf16(units.iter().copied().map(word))
                    .map(|c| c.unwrap_or(char::REPLACEMENT_CHARACTER)),
            );
            if !remainder.is_empty() {
                text.content.push(char::REPLACEMENT_CHARACTER)
            }
        } else {
            if raw.starts_with(b"\xef\xbb\xbf") {
                text.bom = 3
            }
            let bytes = &raw[text.bom..];
            match str::from_utf8(bytes) {
                Ok(valid) => {
                    text.content.try_reserve_exact(valid.len()).map_err(oom)?;
                    text.content.push_str(valid);
                    text.same_offsets = true;
                }
                Err(_) => {
                    #[cfg(any(feature = "ass", feature = "srt"))]
                    if let Some((enc, rule)) = legacy
                        && text.bom == 0
                    {
                        text.fallback = Some(rule);
                        let mut decoder = enc.new_decoder_without_bom_handling();
                        let cap = decoder
                            .max_utf8_buffer_length(bytes.len())
                            .ok_or_else(|| Error::Limit("decoded size".into()))?;
                        let mut out = Vec::new();
                        out.try_reserve_exact(cap).map_err(oom)?;
                        out.resize(cap, 0);
                        let (status, _, written, _) = decoder.decode_to_utf8(bytes, &mut out, true);
                        if status != encoding_rs::CoderResult::InputEmpty {
                            return Err(Error::Data("incomplete conversion".into()));
                        }
                        out.truncate(written);
                        text.content = String::from_utf8(out)
                            .map_err(|_| Error::Data("invalid conversion".into()))?;
                        return Ok(text);
                    }
                    for chunk in bytes.utf8_chunks() {
                        text.content
                            .try_reserve(chunk.valid().len().saturating_add(3))
                            .map_err(oom)?;
                        text.content.push_str(chunk.valid());
                        if !chunk.invalid().is_empty() {
                            text.content.push(char::REPLACEMENT_CHARACTER)
                        }
                    }
                }
            }
        }
        if vtt && text.content.contains('\0') {
            text.same_offsets = false;
            let mut clean = String::new();
            clean
                .try_reserve(text.content.len().saturating_mul(3))
                .map_err(oom)?;
            clean.extend(text.content.chars().map(|c| {
                if c == '\0' {
                    char::REPLACEMENT_CHARACTER
                } else {
                    c
                }
            }));
            text.content = clean;
        }
        Ok(text)
    }

    // Track source offsets separately so transcoding never changes packet positions.
    pub fn lines(&self) -> impl Iterator<Item = (u64, &str)> + Clone {
        let mut rest = self.content.as_str();
        let mut pos = self.bom;
        let same = self.same_offsets;
        let step = if self.wide.is_some() { 2 } else { 1 };
        let unit = |i: usize| match self.wide {
            Some(word) => self.raw.get(i..i + 2).map(|b| word([b[0], b[1]])),
            None => self.raw.get(i).copied().map(u16::from),
        };
        std::iter::from_fn(move || {
            if rest.is_empty() {
                return None;
            }
            let start = pos;
            let n = rest.find(['\r', '\n']).unwrap_or(rest.len());
            let (line, end) = rest.split_at(n);
            let next = end
                .strip_prefix("\r\n")
                .or_else(|| end.get(1..))
                .unwrap_or_default();
            if same {
                pos += rest.len() - next.len();
            } else {
                while let Some(c) = unit(pos) {
                    pos += step;
                    if c == 13 && unit(pos) == Some(10) {
                        pos += step
                    }
                    if matches!(c, 10 | 13) {
                        break;
                    }
                }
            }
            rest = next;
            Some((start as u64, line))
        })
    }
}
